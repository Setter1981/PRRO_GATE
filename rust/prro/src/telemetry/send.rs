//! One POST to the collector: hard timeouts, no redirects, a capped answer, the gateway's
//! User-Agent, `Authorization: Bearer <install secret>`, the enrollment key in its header, and
//! the header that says this gateway understands an answer about admission.
//! Run on a blocking thread; the caller never waits past `timeout`.

use std::io::Read;
use std::time::Duration;

use prro_telemetry_contract::{
    Admission, AdmissionAnswer, Advice, ADMISSION_CARD, ADMISSION_HEADER, ADMISSION_ORDINARY,
    ENROLLMENT_HEADER,
};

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
    /// 2xx with a body that is not a collector's: delivered as far as a status can tell, but
    /// it does not count as the collector's first answer.
    Unread,
    /// The answer is about admission (2xx, or 403 `refused`): NOT a delivery, whatever the
    /// status — the collector stored nothing of the body.
    Admission(Admission),
    /// Another status.
    Refused(u16),
    /// No answer (connection, time, read).
    Failed(String),
}

/// The answer's body, up to `cap` bytes.
fn read_answer(resp: ureq::Response, cap: u64) -> Vec<u8> {
    let mut answer = Vec::new();
    let _ = resp.into_reader().take(cap).read_to_end(&mut answer);
    answer
}

/// What an answer says about admission; `None` — an ordinary answer (or no JSON at all).
fn admission_in(answer: &[u8]) -> Option<Admission> {
    serde_json::from_slice::<AdmissionAnswer>(answer)
        .ok()
        .map(|a| a.admission)
}

/// POST `body` (gzipped when `gzip`) as JSON.
pub async fn post(target: &Target, body: Vec<u8>, gzip: bool) -> Sent {
    post_as(target, body, gzip, ADMISSION_ORDINARY).await
}

/// Send our admission card (`body`: a `prro_telemetry_contract::AdmissionCard`, never a report)
/// while we wait: the collector answers whether we are admitted.
pub async fn post_card(target: &Target, body: Vec<u8>) -> Sent {
    post_as(target, body, true, ADMISSION_CARD).await
}

async fn post_as(target: &Target, body: Vec<u8>, gzip: bool, admission: &'static str) -> Sent {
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
            .set(ADMISSION_HEADER, admission)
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
                let answer = read_answer(resp, target.max_response_bytes);
                // First: whatever else stands beside it is not looked at.
                if let Some(admission) = admission_in(&answer) {
                    return Sent::Admission(admission);
                }
                match serde_json::from_slice::<Advice>(&answer) {
                    Ok(a) => Sent::Delivered(Some(a).filter(|a| *a != Advice::default())),
                    Err(_) => Sent::Unread,
                }
            }
            Err(ureq::Error::Status(status, resp)) => {
                if status == 403
                    && admission_in(&read_answer(resp, target.max_response_bytes))
                        == Some(Admission::Refused)
                {
                    return Sent::Admission(Admission::Refused);
                }
                Sent::Refused(status)
            }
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
