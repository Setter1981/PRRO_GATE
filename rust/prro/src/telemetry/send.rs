//! One POST to the collector: hard timeouts, no redirects, a capped answer, the gateway's
//! User-Agent, `Authorization: Bearer <install secret>`, the enrollment key in its header.
//! Run on a blocking thread; the caller never waits past `timeout`.

use std::io::Read;
use std::time::Duration;

use prro_telemetry_contract::{Advice, ENROLLMENT_HEADER};

/// What the gateway calls itself to the collector.
pub fn user_agent() -> String {
    format!("prro-gateway/{}", crate::problems::gateway_version())
}

/// Where and how to post.
#[derive(Clone)]
pub struct Target {
    /// The full address (`{url}/v1/reports` or `{url}/v1/pulse`).
    pub url: String,
    pub secret: String,
    pub enrollment_key: Option<String>,
    pub timeout: Duration,
    pub max_response_bytes: u64,
}

/// `{base}{path}` without a doubled slash.
pub fn join(base: &str, path: &str) -> String {
    format!("{}{}", base.trim().trim_end_matches('/'), path)
}

/// The outcome of one POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    /// 2xx — with the collector's advice, when its answer carried one.
    Delivered(Option<Advice>),
    /// Another status.
    Refused(u16),
    /// No answer (connection, time, read).
    Failed(String),
}

/// POST `body` (gzipped when `gzip`) as JSON.
pub async fn post(target: &Target, body: Vec<u8>, gzip: bool) -> Sent {
    let target = target.clone();
    let task = tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .user_agent(&user_agent())
            .timeout_connect(target.timeout.min(Duration::from_secs(5)))
            .timeout(target.timeout)
            .redirects(0)
            .build();
        let mut req = agent
            .post(&target.url)
            .set("Content-Type", "application/json")
            .set("Authorization", &format!("Bearer {}", target.secret));
        if let Some(key) = target.enrollment_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.set(ENROLLMENT_HEADER, key);
        }
        let body = if gzip {
            req = req.set("Content-Encoding", "gzip");
            crate::transports::dps_cmd::http::gzip_stored(&body)
        } else {
            body
        };
        match req.send_bytes(&body) {
            Ok(resp) => {
                let status = resp.status();
                if !(200..300).contains(&status) {
                    return Sent::Refused(status);
                }
                let mut answer = Vec::new();
                let _ = resp
                    .into_reader()
                    .take(target.max_response_bytes)
                    .read_to_end(&mut answer);
                let advice = serde_json::from_slice::<Advice>(&answer)
                    .ok()
                    .filter(|a| a.latest_version.is_some() || a.notice.is_some());
                Sent::Delivered(advice)
            }
            Err(ureq::Error::Status(status, _)) => Sent::Refused(status),
            Err(ureq::Error::Transport(e)) => Sent::Failed(e.kind().to_string()),
        }
    });
    // The blocking call ends by its own timeout; this bound only guards a stuck thread.
    match tokio::time::timeout(TASK_BOUND, task).await {
        Ok(Ok(sent)) => sent,
        Ok(Err(e)) => Sent::Failed(format!("task: {e}")),
        Err(_) => Sent::Failed("timed out".to_string()),
    }
}

/// Above the longest `[telemetry] timeout_seconds` (30 s) plus the connect time.
const TASK_BOUND: Duration = Duration::from_secs(40);
