//! What the gateway and the mirror report, as the collector keeps and shows it: a problem's
//! class from the newest gateway that raised it.

mod common;

use axum::http::StatusCode;
use common::*;
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";
const ID2: &str = "fedcba9876543210fedcba9876543210";
const FP: &str = "00c0ffee00c0ffee";

async fn class_of(h: &H, fp: &str) -> String {
    sqlx::query_scalar("SELECT class FROM problems WHERE fingerprint = ?")
        .bind(fp)
        .fetch_one(&h.st.pool)
        .await
        .unwrap()
}

/// A newer gateway may class the same fingerprint otherwise (a warning found to be the
/// surroundings', not ours): its class is taken; a report of an older gateway on another PC
/// does not take it back, not even twice in a row.
#[tokio::test]
async fn a_problem_takes_the_class_of_the_newest_gateway_that_raised_it() {
    let h = harness("").await;
    let send = |id: &'static str, seq: u64, version: &'static str, class: &'static str| {
        let mut r = report(id, seq, version);
        r.problems = vec![c::Problem {
            class: class.into(),
            ..problem(FP, version, seq)
        }];
        r
    };
    for (r, want) in [
        (send(ID, 1, "0.2.1", "OUR_DEFECT"), "OUR_DEFECT"),
        (send(ID2, 1, "0.2.2", "ENVIRONMENT"), "ENVIRONMENT"),
        (send(ID, 2, "0.2.1", "OUR_DEFECT"), "ENVIRONMENT"),
        (send(ID, 3, "0.2.1", "OUR_DEFECT"), "ENVIRONMENT"),
        (send(ID2, 2, "0.2.3", "TAX_SERVICE"), "TAX_SERVICE"),
    ] {
        assert_eq!(h.report(&r).await.status, StatusCode::OK);
        assert_eq!(
            class_of(&h, FP).await,
            want,
            "after {} {}",
            r.gateway.version,
            r.seq
        );
    }
}
