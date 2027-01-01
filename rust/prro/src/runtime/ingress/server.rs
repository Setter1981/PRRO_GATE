//! RS-2 piece-5b-ii — per-listener axum HTTP ingress server.
//!
//! Wraps the axum-free [`handle_command`](super::handler::handle_command)
//! (piece-5a) in a thin axum server per `RestHttp` listener: a
//! `POST /v1/ingress/:source` ingress route + a read-only
//! `GET /v1/status/:fn` route (piece-6) + the read-only reprint route
//! `GET /v1/print/:fn` (receipt printing, slice A) + the read-only
//! `GET /v1/request/:fn?key=…` (what happened to a request, [`request_get`]) — four
//! routes —, a [`DefaultBodyLimit`], and graceful
//! shutdown driven by the supervisor's shutdown `watch` (RS-2 piece-5b-i task
//! set).
//!
//! **Print block (slice A).** `POST /v1/ingress/:source?print=1[&width=N]` adds `print`
//! (and, only when it could not be built, `print_error`) to a success answer — first answer
//! and replay alike — and to the X-report answer. It is built in [`ingress_post`] AFTER
//! [`handle_command`] has returned: the write path has committed and released the register's
//! lease by then (the lease is held inside `fiscalize`), so the block is a pure pool read of
//! committed rows (`services::printable`), outside every transaction, with no network and no
//! crypto. It never changes the status, `ok` or a fiscal field. A request without `print=1`
//! is answered by exactly the code path it always was.
//!
//! **Router A** (`/v1/ingress/:source`): the front-end POSTs the
//! [`CanonicalCommand`] JSON; `:source` (one of the configured names, by default
//! `webcheck`; `maria304` not listed until its consumer mirror is
//! `Option<fiscal_id>` — see [`router_accepting`]) is a LABEL only, stored nowhere
//! — it does NOT participate in routing or identity.
//! The `(driver_id, fiscal_number)` are stamped EXCLUSIVELY from the listener's
//! [`IngressState`] (via `handle_command`), never the wire — so a `:source`
//! value cannot override which FN a receipt fiscalizes.  An unknown `:source`
//! is `404` and the handler is never invoked.
//!
//! **Who may call** is decided by one layer in front of all four routes, before the
//! body is looked at ([`super::callers`]): a listener's own address is a loopback one
//! (`config::validate_rs2_loopback_binds`; a non-loopback `RestHttp` listener refuses
//! to boot), a register's setting widens it to the network
//! (`runtime::page_listeners`), and then — or where the register asks for it on this
//! computer too — every request needs a caller's key. The channel is plain HTTP:
//! encryption is a separate layer in front of the gateway. The web pages that may
//! call are listed per register, on every listener.
//!
//! This module is the axum SHELL only: it deserialises the wire DTO, calls the
//! piece-5a core, and renders [`IngressResponse`] as an HTTP response.  All
//! fiscal logic lives behind the `handle_command` seam.
//!
//! **Limits** ([`super::accept::Limits`]): the time a request's headers and its body
//! may take and the connections of a listener are bounded; the handler is NOT — a
//! document's answer may take as long as the tax service does, and an answer cut
//! short is a lost answer for the cash-register program.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, FromRequest, Path, Query, Request, State};
use axum::http::{StatusCode, Uri};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use prro_print::Width;
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::IngressCfg;
use crate::db::models::enums::Protocol;
use crate::db::models::ids::{DriverId, RequestId};
use crate::db::repositories::{
    fiscal_documents, fiscal_number_config, ingress_inbox, node_state, offline_sessions,
};
use crate::runtime::bindings::RegistryHandle;
use crate::services::print_view::{NotPrintable, PrintViewError, Selector};
use crate::services::printable::{self, PrintBlock, PrintBlockError, PrintSource, ZReportFigures};

use super::accept::{self, Connection, Limits};
use super::callers::{self, Callers};
use super::dto::{
    request_id_to_string, CanonicalCommand, CanonicalErrorResponse, OfflineSessionInfo,
    PrintResponse, RequestNotFound, StatusResponse, WithPrint, SCHEMA_VERSION,
};
use super::fronts::StatusNotes;
use super::handler::{
    blank_key_refusal, handle_command, replay_answer, reserved_key_refusal, IngressBody,
    IngressResponse,
};
use super::seam::WritePathEntry;

/// Max accepted request body.  A fiscal receipt JSON is at most a few KB even
/// with many line items; 1 MiB is far above any real receipt and bounds an
/// abusive/buggy client.  Exceeding it → `413 Payload Too Large` (axum's
/// `DefaultBodyLimit`), the handler is never invoked.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Per-listener axum state — the listener identity + the pools + the
/// inline write-path seam.  `Clone` (cheap: pools are `Arc`-backed, the seam
/// is an `Arc`) so axum can hand each request its own copy.
#[derive(Clone)]
pub struct IngressState {
    pub main_pool: SqlitePool,
    pub secure_pool: SqlitePool,
    /// The listener's configured FN — stamped onto every command (NOT the wire).
    pub listener_fn: String,
    /// The listener's configured driver id — stamped onto every command.
    pub driver_id: DriverId,
    /// The listener's protocol (`RestHttp` → [`Protocol::Rest`]).
    pub protocol: Protocol,
    /// The inline write-path seam — [`UnimplementedWritePath`] pre-RS-3.
    ///
    /// [`UnimplementedWritePath`]: super::seam::UnimplementedWritePath
    pub write_path: Arc<dyn WritePathEntry>,
    /// Pilot P0 — when the FN's signing key expires, read once when the key was loaded;
    /// `None` when no key is loaded for the FN. Surfaced by `GET /v1/status/:fn` when
    /// [`registry`](Self::registry) is `None`.
    pub key_valid_to: Option<chrono::DateTime<chrono::Utc>>,
    /// The registry in force, when the listener has one: the status route then reads the
    /// key's validity from it at every request (the registry can be replaced while the
    /// service runs) instead of from [`key_valid_to`](Self::key_valid_to).
    pub registry: Option<RegistryHandle>,
}

/// Build the per-listener router: `POST /v1/ingress/:source` + body limit +
/// state, accepting the default sources.  Exposed (not just `serve`) so it can
/// be unit-tested via `tower::ServiceExt::oneshot` without a real socket.
pub fn router(state: IngressState) -> Router {
    router_accepting(state, Arc::new(IngressCfg::default()))
}

/// [`router`] with the configured `:source` names (`[ingress] sources`).
///
/// A source is NOT identity/routing — purely a label; the FN + driver_id come
/// ONLY from [`IngressState`], and every listed source speaks the same canonical
/// payload.  The names are data: the core knows none but the default.
///
/// By default `webcheck` only (the pilot front-end).  `maria304` is deliberately
/// not in the default list: its `maria304_driver` response mirror declares
/// `fiscal_id: String` (required), so an `OFFLINE_LOCAL_ACK` success with
/// `fiscal_id: null` would FAIL-decode on that consumer.  Rejecting the source
/// (→ 404 `UNKNOWN_SOURCE`) turns that latent decode break on the critical path
/// into an explicit boundary error.  List it only once the `maria304_driver`
/// mirror is made `Option<fiscal_id>` (see the `dto.rs` maria304-parity note) —
/// the same holds for any other consumer ([`IngressCfg::sources`]).
///
/// Every request — an unknown path's too — passes [`callers::check`] first.
pub fn router_accepting(state: IngressState, accepted: Arc<IngressCfg>) -> Router {
    let callers = Callers::of(state.main_pool.clone(), &state.listener_fn);
    Router::new()
        .route("/v1/ingress/:source", post(ingress_post))
        .route("/v1/status/:fn", get(status_get))
        .route("/v1/print/:fn", get(print_get))
        .route("/v1/request/:fn", get(request_get))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(Extension(accepted))
        .layer(from_fn_with_state(callers, callers::check))
        .with_state(state)
}

/// Resolves when the watch is flipped true (or its sender drops).
async fn flipped(mut shutdown_rx: watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

/// Serve the ingress router on an ALREADY-BOUND listener until the shutdown
/// watch flips.  The bind is done by the caller (supervisor, piece-5b-ii) so a
/// bind failure is a BOOT failure, not a runtime loop-death.  Returns the
/// server result so the F1 seam audits a genuine `serve()` error (the handle is
/// a `GracefulOkAfterShutdown` task — see [`SupervisedTask::graceful`]).
///
/// [`SupervisedTask::graceful`]: crate::runtime::supervisor::SupervisedTask::graceful
pub async fn serve(
    listener: TcpListener,
    state: IngressState,
    shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let stop = flipped(shutdown_rx);
    accept::serve(listener, router(state), Limits::DEFAULT, stop).await;
    Ok(())
}

/// Machine code every route of a not-provisioned listener answers with.
pub const FN_NOT_PROVISIONED: &str = "FN_NOT_PROVISIONED";

/// The router of a listener whose fiscal number is NOT registered in
/// `fiscal_number_config`: every path and method answers `503 FN_NOT_PROVISIONED`.
///
/// It carries NO [`IngressState`] — no pools, no write path — so nothing a client sends to
/// an unregistered FN can reach the inbox or the ledger. That is the property the old
/// "refuse to boot" rule protected; the gateway now stays up and SAYS what is missing
/// instead of exiting.
pub fn unprovisioned_router(fiscal_number: String) -> Router {
    Router::new().fallback(move || {
        let fiscal_number = fiscal_number.clone();
        async move { not_provisioned(&fiscal_number) }
    })
}

/// The answer of a listener whose fiscal number is not provisioned (every route).
pub(super) fn not_provisioned(fiscal_number: &str) -> Response {
    adapter_error(
        StatusCode::SERVICE_UNAVAILABLE,
        FN_NOT_PROVISIONED,
        format!(
            "fiscal number {fiscal_number} is not registered on this gateway — run \
             `prro admin add-fn` and `prro admin add-operator`: the running service then \
             picks it up by itself; if it does not, restart the service"
        ),
    )
}

/// The side of a listener front ([`front`]) that brings it up: puts the real ingress
/// router in the front's slot.
pub struct FrontActivator {
    slot: Arc<watch::Sender<Option<Router>>>,
    /// The `:source` names the activated router accepts; the default until [`Self::accepting`].
    accepted: Arc<IngressCfg>,
}

impl FrontActivator {
    /// The activator of the front whose slot is `slot` (`fronts::FrontPort::activator`).
    pub(super) fn of(slot: Arc<watch::Sender<Option<Router>>>) -> Self {
        Self {
            slot,
            accepted: Arc::new(IngressCfg::default()),
        }
    }

    /// The router it activates accepts the sources of `cfg` (`[ingress] sources`).
    pub fn accepting(self, cfg: &IngressCfg) -> Self {
        Self {
            accepted: Arc::new(cfg.clone()),
            ..self
        }
    }

    /// From the next request on, the front serves [`router_accepting`]`(state, …)`. A request
    /// already being answered finishes with what it started with.
    pub fn activate(&self, state: IngressState) {
        self.slot
            .send_replace(Some(router_accepting(state, Arc::clone(&self.accepted))));
    }

    /// Whether the front serves the real ingress router.
    pub fn is_active(&self) -> bool {
        self.slot.borrow().is_some()
    }
}

/// A listener front for `fiscal_number`: the activator and the router the listener serves.
///
/// The front starts EMPTY: every path and method answers exactly what
/// [`unprovisioned_router`] answers (`503 FN_NOT_PROVISIONED`). An empty front holds no
/// [`IngressState`] at all — its slot is `None`, and all it captures is the fiscal number
/// — so, as with [`unprovisioned_router`], nothing a client sends to it can reach the
/// inbox or the ledger. Once [`FrontActivator::activate`] has put a router in the slot,
/// every request is handed to that router and its response returned unchanged.
///
/// Dropping the activator leaves the front as it is (empty or active) for good.
pub fn front(fiscal_number: String) -> (FrontActivator, Router) {
    let (slot, current) = watch::channel(None::<Router>);
    let listener_router = Router::new().fallback(move |request: axum::extract::Request| {
        // The router in force for this request; the borrow ends here, before any await.
        let inner = current.borrow().clone();
        let fiscal_number = fiscal_number.clone();
        async move {
            match inner {
                Some(inner) => forward(inner, request).await,
                None => not_provisioned(&fiscal_number),
            }
        }
    });
    (FrontActivator::of(Arc::new(slot)), listener_router)
}

/// Hand `request` to `inner` through its `tower::Service` side and return its response.
pub(super) async fn forward(mut inner: Router, request: axum::extract::Request) -> Response {
    use tower::Service;
    // axum's `Router` is always ready; polling it keeps the `Service` contract anyway.
    match std::future::poll_fn(|cx| Service::<axum::extract::Request>::poll_ready(&mut inner, cx))
        .await
    {
        Ok(()) => {}
        Err(never) => match never {},
    }
    match Service::<axum::extract::Request>::call(&mut inner, request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// Serve a [`front`]'s router on an already-bound listener until the shutdown watch
/// flips. Same lifecycle contract as [`serve`].
pub async fn serve_front(
    listener: TcpListener,
    front_router: Router,
    shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let stop = flipped(shutdown_rx);
    accept::serve(listener, front_router, Limits::DEFAULT, stop).await;
    Ok(())
}

/// Serve [`unprovisioned_router`] on an already-bound listener until the shutdown watch
/// flips. Same lifecycle contract as [`serve`].
pub async fn serve_unprovisioned(
    listener: TcpListener,
    fiscal_number: String,
    shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let router = unprovisioned_router(fiscal_number);
    accept::serve(listener, router, Limits::DEFAULT, flipped(shutdown_rx)).await;
    Ok(())
}

/// `POST /v1/ingress/:source` — deserialise the wire DTO, run the piece-5a
/// core, render the response.  Adapter-level rejections (unknown source,
/// malformed JSON) mint a fresh `request_id` for correlation and render the
/// same [`CanonicalErrorResponse`] envelope the core uses — never a bare axum
/// error.
async fn ingress_post(
    State(state): State<IngressState>,
    Extension(accepted): Extension<Arc<IngressCfg>>,
    Path(source): Path<String>,
    uri: Uri,
    request: Request,
) -> Response {
    let body = match body_in_time(request, &state).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };
    if !accepted.accepts(&source) {
        // review L-2: shell-level rejections are pre-fiscal (no ledger
        // effect) so they are NOT audited, but a burst (a misconfigured
        // front-end / a probe) must be operator-visible — trace it.
        tracing::info!(
            target: "prro::runtime::ingress",
            fiscal_number = %state.listener_fn,
            source = %source,
            "ingress: rejected unknown source"
        );
        return adapter_error(
            StatusCode::NOT_FOUND,
            "UNKNOWN_SOURCE",
            format!(
                "unknown ingress source {source:?} (expected {})",
                accepted.sources.join(", ")
            ),
        );
    }

    let cmd: CanonicalCommand = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => {
            // review L-1/L-2: log the parse detail SERVER-SIDE; return a
            // GENERIC message to the wire (do NOT forward a third-party
            // error's Display to the client).
            tracing::info!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                source = %source,
                error = %e,
                "ingress: rejected malformed CanonicalCommand JSON"
            );
            return adapter_error(
                StatusCode::BAD_REQUEST,
                "MALFORMED_JSON",
                "request body is not a valid CanonicalCommand".to_string(),
            );
        }
    };

    let resp = handle_command(
        &cmd,
        &state.listener_fn,
        state.driver_id.clone(),
        state.protocol,
        &state.main_pool,
        &state.secure_pool,
        state.write_path.as_ref(),
    )
    .await;

    // Slice A: the print block only when `print=1` was asked — and only now, after the
    // command has been answered (committed, the register's lease released).
    rendered(&state, resp, &uri).await
}

/// The request's body, read whole within [`Limits::body`]; otherwise the answer: axum's own for a body
/// that is too long or broken off, `408 REQUEST_BODY_TIMEOUT` for one that did not come in time.
/// Nothing of the request was taken in either case.
async fn body_in_time(request: Request, state: &IngressState) -> Result<Bytes, Response> {
    let limits = request
        .extensions()
        .get::<Connection>()
        .map_or(Limits::DEFAULT, |c| c.limits);
    match tokio::time::timeout(limits.body, Bytes::from_request(request, state)).await {
        Ok(read) => read.map_err(IntoResponse::into_response),
        Err(_) => {
            tracing::warn!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                "ingress: a request's body did not come in time"
            );
            Err(adapter_error(
                StatusCode::REQUEST_TIMEOUT,
                "REQUEST_BODY_TIMEOUT",
                "the request's body did not come in time; nothing was done".to_string(),
            ))
        }
    }
}

/// The HTTP answer: with the print block when the query asks for it ([`print_asked`]).
async fn rendered(state: &IngressState, resp: IngressResponse, uri: &Uri) -> Response {
    match print_asked(uri) {
        None => into_axum_response(resp),
        Some(width) => with_print(state, resp, width).await,
    }
}

/// What the query of `POST /v1/ingress/:source` asks of the print block. `None`: no block —
/// the answer is exactly what it is without a query (no `print` pair, a `print` value other
/// than `1`, `print` given twice, or a query that cannot be decoded: every parameter is
/// ignored, as before slice A). `Some(Ok(width))`: a block, at `width` (`None` → the
/// register's setting). `Some(Err(()))`: a block was asked at a width that is not one.
fn print_asked(uri: &Uri) -> Option<Result<Option<Width>, ()>> {
    let pairs = Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map(|q| q.0)
        .unwrap_or_default();
    if query_values(&pairs, "print") != ["1"] {
        return None;
    }
    Some(match query_values(&pairs, "width").as_slice() {
        [] => Ok(None),
        [one] => printable::parse_width(one).map(Some).ok_or(()),
        _ => Err(()),
    })
}

/// Every value of `key` in a decoded query, in order.
fn query_values<'a>(pairs: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// The print block's three outcomes on an answer.
enum Attached {
    /// Nothing printable: no `print` field at all.
    Absent,
    Block(PrintBlock),
    /// `"print": null` + `"print_error": <code>`.
    Failed(&'static str),
}

impl Attached {
    fn fields(self) -> (Option<Option<PrintBlock>>, Option<String>) {
        match self {
            Attached::Absent => (None, None),
            Attached::Block(b) => (Some(Some(b)), None),
            Attached::Failed(code) => (Some(None), Some(code.to_string())),
        }
    }
}

/// The block of `source` for an answer. Never fails the answer: a refusal is `Failed` with
/// one line in the log; a document kind with no printed form is `Absent`.
async fn block_for_answer(
    state: &IngressState,
    source: &PrintSource,
    width: Result<Option<Width>, ()>,
) -> Attached {
    let built = match width {
        Ok(width) => {
            printable::build(
                &state.main_pool,
                &state.secure_pool,
                &state.listener_fn,
                source,
                width,
                chrono::Utc::now(),
            )
            .await
        }
        Err(()) => {
            tracing::info!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                "print block: the width parameter is not a width; the answer goes without it"
            );
            return Attached::Failed("bad_width");
        }
    };
    match built {
        Ok(block) => Attached::Block(block),
        Err(PrintBlockError::View(PrintViewError::NotPrintable(NotPrintable::Kind { .. }))) => {
            Attached::Absent
        }
        Err(e) => {
            tracing::warn!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                error = %e,
                "print block could not be built; the answer goes without it"
            );
            Attached::Failed(e.code())
        }
    }
}

/// An answer with the print block asked for. The status and the answer's own fields are
/// exactly those of [`into_axum_response`]; only `print` / `print_error` (and, for a Z,
/// `report_xml`) are added. An error answer gets nothing.
async fn with_print(
    state: &IngressState,
    resp: IngressResponse,
    width: Result<Option<Width>, ()>,
) -> Response {
    let IngressResponse { http_status, body } = resp;
    let status = StatusCode::from_u16(http_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match body {
        IngressBody::Success(mut answer) => {
            let mut attached = match printable::document_id_from_hex(&answer.document_id) {
                Some(id) => {
                    block_for_answer(state, &PrintSource::Stored(Selector::Id(id)), width).await
                }
                None => Attached::Failed("document_not_found"),
            };
            if let Attached::Block(block) = &attached {
                // One identity: the number on the paper is the one the answer states
                // (`dto::receipt_identity`), or there is no block.
                if block.fiscal_id != answer.fiscal_id
                    || block.issued_offline != answer.issued_offline
                {
                    tracing::warn!(
                        target: "prro::runtime::ingress",
                        fiscal_number = %state.listener_fn,
                        document_id = %answer.document_id,
                        "print block: its number differs from the answer's; the answer goes \
                         without it"
                    );
                    attached = Attached::Failed("identity_mismatch");
                } else if block.kind == "Z_REPORT" && answer.report_xml.is_none() {
                    answer.report_xml = z_xml(state, &answer.document_id).await;
                }
            }
            let (print, print_error) = attached.fields();
            let wrapped = WithPrint {
                answer: &answer,
                print,
                print_error,
            };
            (status, Json(wrapped)).into_response()
        }
        IngressBody::XReport(x) => {
            let (print, print_error) = block_for_answer(state, &PrintSource::XReport, width)
                .await
                .fields();
            let wrapped = WithPrint {
                answer: &x,
                print,
                print_error,
            };
            (status, Json(wrapped)).into_response()
        }
        body @ IngressBody::Error(_) => into_axum_response(IngressResponse { http_status, body }),
    }
}

/// A Z's stored XML for `report_xml`; `None` (with a warning) when it cannot be read.
async fn z_xml(state: &IngressState, document_id_hex: &str) -> Option<String> {
    let id = printable::document_id_from_hex(document_id_hex)?;
    match printable::z_report_xml(&state.main_pool, id).await {
        Ok(xml) => xml,
        Err(e) => {
            tracing::warn!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                error = %e,
                "print block: the Z's XML could not be read; report_xml stays empty"
            );
            None
        }
    }
}

/// `GET /v1/status/:fn` (RS-2 piece-6) — read-only status for the WebCheck
/// shim's Initialization / GetCurrentStatus.  A pure projection of
/// `node_state` + the last server `ACK` + the active offline session: NO
/// write-path side effects, all reads pool-bound outside any tx.
///
/// **CF1 FN-enforce:** this listener serves ONE `(driver_id, fn)`; reading a
/// DIFFERENT `:fn` through it is cross-FN data access → `403`.  A configured FN
/// with no `node_state` row yet → `404` (no runtime state).
async fn status_get(
    State(state): State<IngressState>,
    Path(requested_fn): Path<String>,
    notes: Option<Extension<StatusNotes>>,
) -> Response {
    // CF1 — only the listener's own FN is readable here.
    //
    // The 403 names the listener's own register, and the answer below carries internal
    // ids: told only to a caller that `callers::check` let in — a program of this
    // computer, or one with a key of this very register.
    if requested_fn != state.listener_fn {
        return fn_forbidden(&state.listener_fn, &requested_fn);
    }

    // The key's validity from the registry in force when the listener has one (it can be
    // replaced while the service runs); otherwise the date taken when the listener was set up.
    let key_valid_to = match &state.registry {
        Some(live) => key_valid_to_in(live, &state.listener_fn),
        None => state.key_valid_to,
    };
    match build_status(&state.main_pool, &state.listener_fn, key_valid_to).await {
        Ok(mut body) => {
            // What the serving process publishes through the listener's front (a restart that
            // waits for its moment); a listener served without a front has nothing to add.
            body.pending_restart = notes.and_then(|Extension(n)| n.pending_restart());
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(StatusBuildError::NoNodeState) => adapter_error(
            StatusCode::NOT_FOUND,
            "NO_NODE_STATE",
            format!("fn {:?} has no runtime state yet", state.listener_fn),
        ),
        Err(StatusBuildError::Read { what, err }) => {
            status_read_error(&state.listener_fn, what, &err)
        }
    }
}

/// `GET /v1/request/:fn?key=<idempotency key>[&print=1[&width=N]]` — what happened to the request
/// sent under this key, asked WITHOUT issuing anything (a repeated POST whose first copy never
/// arrived issues a receipt).
///
/// - A request recorded under the key: exactly what a repeat of it would be answered now —
///   status and body byte for byte, `print=1` honoured alike ([`replay_answer`], the one answer
///   both share). No payload is compared (there is none), so never a conflict.
/// - `404 REQUEST_NOT_FOUND`, with the key as the gateway read it in `key`: at this moment the
///   register holds no request under the key — it never arrived, or it was refused before it was
///   accepted (a validation refusal records nothing; a refusal that created nothing frees the
///   key; an X report is never recorded). No receipt was issued under it. A request still on its
///   way can arrive later: ask once its own connection is closed, and a moment later once more
///   before giving the sale up.
/// - `400 BAD_REQUEST_KEY`: `key` missing, empty or white space only (as on the POST), given
///   twice, or not percent-encoded UTF-8; `422 IDEMPOTENCY_KEY_RESERVED` as on the POST;
///   `403 FN_FORBIDDEN`: another register's number.
///
/// **The key is percent-decoded only** ([`request_key`]): a space is `%20`, a plus may be sent as
/// it is or as `%2B`. Other query parameters are ignored, as on the other routes.
///
/// Pool-bound reads only: no transaction, no lease, no inbox row, no audit row, no document,
/// nothing sent anywhere; a refusal it repeats is NOT counted for the problem journal
/// (`problems::tally` — the POST's answers are).
///
/// Trust: whoever may call the register at all ([`callers`]) and knows a request's key reads that
/// request's answer — the same program could repeat the POST.
async fn request_get(
    State(state): State<IngressState>,
    Path(requested_fn): Path<String>,
    uri: Uri,
) -> Response {
    if requested_fn != state.listener_fn {
        return fn_forbidden(&state.listener_fn, &requested_fn);
    }
    let key = match request_key(uri.query().unwrap_or_default()) {
        Ok(key) => key,
        Err(what) => {
            return adapter_error(StatusCode::BAD_REQUEST, "BAD_REQUEST_KEY", what.to_string())
        }
    };
    let asked_as = request_id_to_string(RequestId::new().as_bytes());
    if let Some(refusal) =
        blank_key_refusal(&key, &asked_as).or_else(|| reserved_key_refusal(&key, &asked_as))
    {
        return into_axum_response(refusal);
    }
    match ingress_inbox::find_by_key(&state.main_pool, &state.listener_fn, &key).await {
        Ok(Some(row)) => {
            let answer = replay_answer(&row, &state.main_pool, &asked_as).await;
            rendered(&state, answer, &uri).await
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(RequestNotFound {
                answer: CanonicalErrorResponse {
                    ok: false,
                    request_id: asked_as,
                    schema_version: SCHEMA_VERSION.to_string(),
                    error_code: "REQUEST_NOT_FOUND".to_string(),
                    error_message: "Запиту з таким ключем немає, чек за ним не видано.".to_string(),
                    config_drift: false,
                    other_fiscal_number: None,
                    document_id: None,
                    server_fiscal_no: None,
                },
                key,
            }),
        )
            .into_response(),
        // Not known is not "not found": the caller must not take it for "no receipt".
        Err(e) => {
            tracing::error!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                error = %e,
                "request lookup by its idempotency key failed"
            );
            adapter_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                "request lookup failed".to_string(),
            )
        }
    }
}

/// The `key` of a raw query. Percent-decoding ONLY, and strict: form decoding would turn a plus
/// of a hand-built address (a base64 key) into a space and bad bytes into a replacement
/// character — a key nobody sent, and a false "no such request".
fn request_key(query: &str) -> Result<String, &'static str> {
    let mut given = query.split('&').filter_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (name == "key").then_some(value)
    });
    let key = match (given.next(), given.next()) {
        (Some(raw), None) => {
            percent_decoded(raw).ok_or("`key` is not percent-encoded UTF-8 text")?
        }
        (None, _) => return Err("`key` is missing"),
        (Some(_), Some(_)) => return Err("`key` is given more than once"),
    };
    Ok(key)
}

/// `%XX` → the byte, everything else as it is; `None` — a `%` without two hex digits, or bytes
/// that are not UTF-8.
fn percent_decoded(raw: &str) -> Option<String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let (high, low) = (digit()?, digit()?);
        out.push((high * 16 + low) as u8);
    }
    String::from_utf8(out).ok()
}

/// CF1 — the answer of a read-only route (`status`, `print`, `request`) asked for another register's
/// number than the listener's own: `403 FN_FORBIDDEN`.
fn fn_forbidden(listener_fn: &str, requested_fn: &str) -> Response {
    adapter_error(
        StatusCode::FORBIDDEN,
        "FN_FORBIDDEN",
        format!("this listener serves fn {listener_fn:?}, not {requested_fn:?}"),
    )
}

/// `GET /v1/print/:fn?<one selector>[&width=N]` (receipt printing, slice A) — the read-only
/// reprint of a stored document, the X report of the open shift or a period report.
///
/// Selectors, exactly one group: `number=` (the printed fiscal or offline number), `doc=`
/// (document id, 32 hex), `lnd=` (local number), `last=1` (latest printable sale / return),
/// `last_z=1`, `x=1`, `period_from=YYYY-MM-DD&period_to=YYYY-MM-DD`. Other parameters are
/// ignored. `200 {ok, schema_version, print}` — plus `z_report` when the block is a Z report
/// (its figures in machine-readable form, [`z_figures`]); `400 BAD_SELECTOR` / `BAD_WIDTH`;
/// `404 DOCUMENT_NOT_FOUND`; `409 DOCUMENT_NOT_ISSUED` (the builder's code in `print_error`).
///
/// The access posture of [`status_get`]: only the listener's own register (CF1: another
/// number → `403 FN_FORBIDDEN`), pool-bound reads, no transaction, no lease, no write — no
/// inbox row, no audit row.
async fn print_get(
    State(state): State<IngressState>,
    Path(requested_fn): Path<String>,
    uri: Uri,
) -> Response {
    if requested_fn != state.listener_fn {
        return fn_forbidden(&state.listener_fn, &requested_fn);
    }
    let (source, width) = match reprint_request(&uri) {
        Ok(r) => r,
        Err((code, message)) => return adapter_error(StatusCode::BAD_REQUEST, code, message),
    };
    match printable::build(
        &state.main_pool,
        &state.secure_pool,
        &state.listener_fn,
        &source,
        width,
        chrono::Utc::now(),
    )
    .await
    {
        Ok(print) => {
            let z_report = z_figures(&state, &print).await;
            (
                StatusCode::OK,
                Json(PrintResponse {
                    ok: true,
                    schema_version: SCHEMA_VERSION.to_string(),
                    print,
                    z_report,
                }),
            )
                .into_response()
        }
        Err(e) => reprint_refused(&state.listener_fn, &e),
    }
}

/// The reprint answer's `z_report`: the figures of the Z report the block prints, found by the
/// block's own number; `None` for any other block, and (with a warning) when they cannot be
/// read — the block is answered all the same.
async fn z_figures(state: &IngressState, print: &PrintBlock) -> Option<ZReportFigures> {
    let number = print
        .fiscal_id
        .as_deref()
        .filter(|_| print.kind == "Z_REPORT")?;
    match printable::z_report_figures(&state.main_pool, &state.listener_fn, number).await {
        Ok(figures) => figures,
        Err(e) => {
            tracing::warn!(
                target: "prro::runtime::ingress",
                fiscal_number = %state.listener_fn,
                error = %e,
                "reprint: the Z's figures could not be read; z_report omitted"
            );
            None
        }
    }
}

/// A reprint the builder refused, by kind of refusal; `print_error` = the builder's code.
fn reprint_refused(fiscal_number: &str, e: &PrintBlockError) -> Response {
    let (status, error_code) = match e {
        PrintBlockError::View(PrintViewError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "DOCUMENT_NOT_FOUND")
        }
        PrintBlockError::View(PrintViewError::NotPrintable(_)) => {
            (StatusCode::CONFLICT, "DOCUMENT_NOT_ISSUED")
        }
        PrintBlockError::View(PrintViewError::InvertedPeriod) => {
            (StatusCode::BAD_REQUEST, "BAD_SELECTOR")
        }
        PrintBlockError::View(PrintViewError::Unreadable(_)) | PrintBlockError::Layout(_) => {
            tracing::error!(
                target: "prro::runtime::ingress",
                fiscal_number = %fiscal_number,
                error = %e,
                "reprint: the document cannot be printed"
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL")
        }
    };
    let body = CanonicalErrorResponse {
        ok: false,
        request_id: request_id_to_string(RequestId::new().as_bytes()),
        schema_version: SCHEMA_VERSION.to_string(),
        error_code: error_code.to_string(),
        error_message: format!("nothing printed: {}", e.code()),
        config_drift: false,
        other_fiscal_number: None,
        document_id: None,
        server_fiscal_no: None,
    };
    let wrapped = WithPrint {
        answer: &body,
        print: None,
        print_error: Some(e.code().to_string()),
    };
    (status, Json(wrapped)).into_response()
}

/// The selector and width of a reprint request; `Err((code, message))` → `400`.
fn reprint_request(uri: &Uri) -> Result<(PrintSource, Option<Width>), (&'static str, String)> {
    const BAD: &str = "BAD_SELECTOR";
    let pairs = Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map_err(|_| (BAD, "the query cannot be decoded".to_string()))?
        .0;
    let one = |key: &'static str| match query_values(&pairs, key).as_slice() {
        [] => Ok(None),
        [v] => Ok(Some(v.to_string())),
        _ => Err((BAD, format!("`{key}` is given more than once"))),
    };
    let flag = |key: &'static str| -> Result<bool, (&'static str, String)> {
        match one(key)?.as_deref() {
            None => Ok(false),
            Some("1") => Ok(true),
            Some(_) => Err((BAD, format!("`{key}` takes the value 1"))),
        }
    };
    let date = |key: &'static str, raw: &str| -> Result<NaiveDate, (&'static str, String)> {
        (raw.len() == 10)
            .then(|| NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok())
            .flatten()
            .ok_or_else(|| (BAD, format!("`{key}` is not a date YYYY-MM-DD")))
    };

    let mut found: Vec<PrintSource> = Vec::new();
    if let Some(n) = one("number")? {
        let n = n.trim();
        if n.is_empty() {
            return Err((BAD, "`number` is empty".to_string()));
        }
        found.push(PrintSource::Stored(Selector::Number(n.to_string())));
    }
    if let Some(d) = one("doc")? {
        let id = printable::document_id_from_hex(&d).ok_or_else(|| {
            (
                BAD,
                "`doc` is not a document id (32 hex digits)".to_string(),
            )
        })?;
        found.push(PrintSource::Stored(Selector::Id(id)));
    }
    if let Some(l) = one("lnd")? {
        // Digits only (`i64::from_str` would take a sign); empty / too long → no parse.
        let lnd = l
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| l.parse::<i64>().ok())
            .flatten()
            .ok_or_else(|| (BAD, "`lnd` is not a local number".to_string()))?;
        found.push(PrintSource::Stored(Selector::LocalNumber(lnd)));
    }
    if flag("last")? {
        found.push(PrintSource::Stored(Selector::LastReceipt));
    }
    if flag("last_z")? {
        found.push(PrintSource::Stored(Selector::LastZ));
    }
    if flag("x")? {
        found.push(PrintSource::XReport);
    }
    match (one("period_from")?, one("period_to")?) {
        (None, None) => {}
        (Some(from), Some(to)) => found.push(PrintSource::Period {
            from: date("period_from", &from)?,
            to: date("period_to", &to)?,
        }),
        _ => {
            return Err((
                BAD,
                "a period takes both `period_from` and `period_to`".to_string(),
            ))
        }
    }
    let source = match <[PrintSource; 1]>::try_from(found) {
        Ok([source]) => source,
        Err(_) => {
            return Err((
                BAD,
                "give exactly one of number, doc, lnd, last, last_z, x, period_from+period_to"
                    .to_string(),
            ))
        }
    };
    let width = match one("width")? {
        None => None,
        Some(raw) => Some(printable::parse_width(&raw).ok_or_else(|| {
            (
                "BAD_WIDTH",
                format!(
                    "`width` is a number of characters from {} to {}",
                    Width::MIN,
                    Width::MAX
                ),
            )
        })?),
    };
    Ok((source, width))
}

/// When the signing key of `fiscal_number`'s primary operator expires, as the registry in
/// force says; `None` when the register has no loaded key.
pub fn key_valid_to_in(
    live: &RegistryHandle,
    fiscal_number: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    live.current()
        .get(fiscal_number)
        .and_then(|b| b.sign_ctx.session.cert_valid_to())
}

/// Why [`build_status`] produced no status.
#[derive(Debug)]
pub enum StatusBuildError {
    /// The register has no `node_state` row yet (no runtime state).
    NoNodeState,
    /// A read failed; `what` names which one.
    Read {
        what: &'static str,
        err: sqlx::Error,
    },
}

/// The register's status — THE one projection of `node_state` + the last server `ACK` +
/// the active offline session + the health counters and attention flags. Served as JSON by
/// `GET /v1/status/:fn` and rendered by the admin UI (`crate::admin_ui`), so the two never
/// disagree. `key_valid_to` is the primary key's expiry the caller resolved
/// ([`key_valid_to_in`]). Pool-bound reads only: no transaction, no write, no network.
pub async fn build_status(
    main_pool: &SqlitePool,
    fiscal_number: &str,
    key_valid_to: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<StatusResponse, StatusBuildError> {
    build_status_at(
        main_pool,
        fiscal_number,
        key_valid_to,
        &crate::services::time_budget::SystemClock,
    )
    .await
}

/// [`build_status`] against an injected clock. The admin UI (`crate::admin_ui`) passes its own
/// clock, so the diagnostics report and the register page are a pure function of that clock —
/// two renders of the same request can never disagree on a time-derived line. The live
/// `GET /v1/status/:fn` wire path keeps the real [`SystemClock`]. The only clock-dependent
/// status fields are the monthly offline budget (`offline_month_seconds_used`) and the
/// key-expiry warning; everything else is pool-bound reads.
///
/// [`SystemClock`]: crate::services::time_budget::SystemClock
pub async fn build_status_at(
    main_pool: &SqlitePool,
    fiscal_number: &str,
    key_valid_to: Option<chrono::DateTime<chrono::Utc>>,
    clock: &dyn crate::services::time_budget::Clock,
) -> Result<StatusResponse, StatusBuildError> {
    let read = |what: &'static str| move |err: sqlx::Error| StatusBuildError::Read { what, err };
    let ns = node_state::get(main_pool, fiscal_number)
        .await
        .map_err(read("node_state"))?
        .ok_or(StatusBuildError::NoNodeState)?;

    // The register's configured fiscal mode (test / prod) — read-only, so a client that must
    // never touch a production register can refuse one before its first command.
    let config = fiscal_number_config::get(main_pool, fiscal_number)
        .await
        .map_err(read("fiscal_number_config"))?;
    let fiscal_mode = config
        .as_ref()
        .map(|config| config.fiscal_mode.as_str().to_string());

    let last_server_fiscal_no = fiscal_documents::last_server_fiscal_no(main_pool, fiscal_number)
        .await
        .map_err(read("last_server_fiscal_no"))?;

    let end_refused =
        crate::services::register_health::offline_session_end_refused(main_pool, fiscal_number)
            .await
            .map_err(read("offline_session_end_refused"))?;
    let offline_session =
        offline_sessions::current_open_or_draining_session(main_pool, fiscal_number)
            .await
            .map_err(read("offline_session"))?
            .map(|(id, st)| OfflineSessionInfo {
                id: request_id_to_string(id.as_bytes()),
                state: st.as_str().to_string(),
                end_refused_code: end_refused.as_ref().and_then(|refused| refused.code),
            });

    let counters = crate::services::register_health::counters(main_pool, clock, fiscal_number)
        .await
        .map_err(read("register_health"))?;
    let key_expiry_warning = crate::services::write_path::key_validity::expiry_warning(
        key_valid_to,
        crate::services::time_budget::Clock::now_utc(clock),
    );
    let detached = crate::services::register_health::detached_shifts(main_pool, fiscal_number)
        .await
        .map_err(read("detached_shifts"))?;
    let held_selling_offline =
        crate::services::register_health::delivery_held_selling_offline(main_pool, fiscal_number)
            .await
            .map_err(read("delivery_held_selling_offline"))?;
    let codes_request_pending_check =
        crate::services::register_health::codes_request_pending_check(main_pool, fiscal_number)
            .await
            .map_err(read("codes_request_pending_check"))?;
    let tax_answer_behind =
        crate::services::register_health::tax_answer_behind(main_pool, fiscal_number)
            .await
            .map_err(read("tax_answer_behind"))?;
    let document_not_confirmed =
        crate::services::register_health::document_not_confirmed(main_pool, fiscal_number)
            .await
            .map_err(read("document_not_confirmed"))?;
    let waits_tax_service =
        crate::services::register_health::waits_tax_service(main_pool, fiscal_number)
            .await
            .map_err(read("waits_tax_service"))?;
    let attention = crate::services::register_health::attention_with_document_not_confirmed(
        ns.mode,
        ns.shift_state,
        key_valid_to.is_some(),
        key_expiry_warning,
        &counters,
        detached,
        held_selling_offline,
        codes_request_pending_check,
        tax_answer_behind,
        document_not_confirmed,
    );
    let attention =
        crate::services::register_health::attention_naming_the_stop(attention, waits_tax_service);
    let suspicion_stands =
        crate::services::registration_check::suspicion_stands(main_pool, fiscal_number)
            .await
            .map_err(read("suspicion_stands"))?;
    let mut attention = crate::services::register_health::attention_naming_the_suspicion(
        attention,
        suspicion_stands,
    );
    attention = crate::services::register_health::attention_naming_the_refused_end(
        attention,
        end_refused.is_some(),
    );
    let finalize_refused = crate::services::register_health::offline_session_finalize_refused(
        main_pool,
        fiscal_number,
    )
    .await
    .map_err(read("offline_session_finalize_refused"))?;
    attention = crate::services::register_health::attention_naming_the_refused_finalize(
        attention,
        finalize_refused,
    );
    let over_https = crate::db::repositories::ingress_callers::settings(main_pool, fiscal_number)
        .await
        .map_err(read("ingress_caller_settings"))?
        .tls;
    // A certificate that cannot be read is no reason here: with it the listener is not served.
    let certificate_ends = over_https
        && super::tls::Files::of(main_pool, fiscal_number)
            .about()
            .is_ok_and(|about| about.ends_soon(clock.now_utc()));
    attention = crate::services::register_health::attention_naming_the_certificate(
        attention,
        certificate_ends,
    );
    if config
        .as_ref()
        .is_some_and(crate::services::register_health::header_incomplete)
    {
        attention.push(crate::services::register_health::HEADER_INCOMPLETE);
    }
    // The mode is final: nothing else of the register can be put right, so nothing else is named.
    if ns.mode == crate::db::models::enums::NodeMode::Deregistered {
        attention.retain(|reason| *reason == crate::services::deregistered::REGISTER_DEREGISTERED);
    }

    Ok(StatusResponse {
        schema_version: SCHEMA_VERSION.to_string(),
        fiscal_number: fiscal_number.to_string(),
        fiscal_mode,
        node_mode: ns.mode.as_str().to_string(),
        shift_state: ns.shift_state.as_str().to_string(),
        current_shift_id: ns
            .current_shift_id
            .map(|s| request_id_to_string(s.as_bytes())),
        next_local_number: ns.next_lnd,
        next_z_report_number: ns.next_z_report_number,
        last_server_fiscal_no,
        offline_session,
        key_valid_to: key_valid_to.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        key_expiry_warning,
        offline_backlog: counters.offline_backlog,
        manual_reconciliation: counters.manual_reconciliation,
        ruled_out_documents: counters.ruled_out,
        offline_codes_free: counters.offline_codes_free,
        offline_month_seconds_used: counters.offline_month_seconds_used,
        offline_month_seconds_limit: crate::services::time_budget::OFFLINE_MONTH_MAX_SECONDS,
        attention: attention.into_iter().map(str::to_string).collect(),
        pending_restart: None,
        detached_shifts: detached.total,
    })
}

/// A status-read DB error → traced (server-side) + a generic `500` (no
/// internal detail to the wire).
fn status_read_error(fiscal_number: &str, what: &str, err: &sqlx::Error) -> Response {
    tracing::error!(
        target: "prro::runtime::ingress",
        fiscal_number = %fiscal_number,
        read = what,
        error = %err,
        "status: read failed"
    );
    adapter_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL",
        "status read failed".to_string(),
    )
}

/// Render the core's [`IngressResponse`] as an axum response (status + JSON
/// body).  An out-of-range `http_status` falls back to `500` — never a panic.
fn into_axum_response(resp: IngressResponse) -> Response {
    let status =
        StatusCode::from_u16(resp.http_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match resp.body {
        IngressBody::Success(r) => (status, Json(r)).into_response(),
        IngressBody::Error(e) => (status, Json(e)).into_response(),
        // L6 — X-report snapshot (read-only 200 body).
        IngressBody::XReport(x) => (status, Json(x)).into_response(),
    }
}

/// Build an adapter-level error envelope (mints a fresh `request_id`).
pub(super) fn adapter_error(
    status: StatusCode,
    error_code: &str,
    error_message: String,
) -> Response {
    let request_id = request_id_to_string(RequestId::new().as_bytes());
    let body = CanonicalErrorResponse {
        ok: false,
        request_id,
        schema_version: SCHEMA_VERSION.to_string(),
        error_code: error_code.to_string(),
        error_message,
        config_drift: false,
        other_fiscal_number: None,
        document_id: None,
        server_fiscal_no: None,
    };
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::enums::FiscalMode;
    use crate::db::repositories::fiscal_number_config::{insert as fn_insert, NewFnConfig};
    use crate::db::{open_pool, open_secure_pool};
    use crate::runtime::ingress::seam::UnimplementedWritePath;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt; // oneshot

    const FN: &str = "4000000001";

    async fn fresh_state() -> (tempfile::TempDir, IngressState) {
        fresh_state_in(FiscalMode::Test).await
    }

    async fn fresh_state_in(fiscal_mode: FiscalMode) -> (tempfile::TempDir, IngressState) {
        let dir = tempfile::tempdir().unwrap();
        let main = open_pool(&dir.path().join("main.db")).await.unwrap();
        let secure = open_secure_pool(&dir.path().join("secure.db"))
            .await
            .unwrap();
        fn_insert(
            &main,
            &NewFnConfig {
                fiscal_number: FN.to_string(),
                tax_number: "12345678".to_string(),
                vat_payer_inn: None,
                fiscal_mode,
                org_name: None,
                point_name: None,
                org_address: None,
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
        )
        .await
        .unwrap();
        let state = IngressState {
            main_pool: main,
            secure_pool: secure,
            listener_fn: FN.to_string(),
            driver_id: DriverId::new("drv-1").unwrap(),
            protocol: Protocol::Rest,
            write_path: Arc::new(UnimplementedWritePath),
            key_valid_to: None,
            registry: None,
        };
        (dir, state)
    }

    fn shift_open_json() -> String {
        format!(
            r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN",
                "idempotency_key":"k-1","cashier_id":null,"department":null,
                "return_check_number":null,
                "payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
        )
    }

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn post(uri: &str, json: String) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(json))
            .unwrap()
    }

    /// A well-formed receipt on an allowed source flows router → handler →
    /// seam → response: pre-RS-3 the seam is NotImplemented → 501.
    #[tokio::test]
    async fn allowed_source_valid_command_reaches_handler() {
        let (_d, state) = fresh_state().await;
        let resp = router(state)
            .oneshot(post("/v1/ingress/webcheck", shift_open_json()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        let body = body_json(resp).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error_code"], "NOT_IMPLEMENTED");
    }

    /// `maria304` is GATED OFF until its consumer mirror is `Option<fiscal_id>`
    /// (else a post-RS-3 `OFFLINE_LOCAL_ACK` null fiscal_id would fail-decode on
    /// that driver) — so the source is rejected 404 `UNKNOWN_SOURCE`, never
    /// reaching the handler.  Re-enable the whitelist entry + flip this test
    /// when the maria304 mirror is fixed.
    #[tokio::test]
    async fn maria304_source_is_gated_off() {
        let (_d, state) = fresh_state().await;
        let resp = router(state)
            .oneshot(post("/v1/ingress/maria304", shift_open_json()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["error_code"], "UNKNOWN_SOURCE");
    }

    /// An unknown `:source` is 404 with the typed envelope; the handler is
    /// never invoked.
    #[tokio::test]
    async fn unknown_source_is_404() {
        let (_d, state) = fresh_state().await;
        let resp = router(state)
            .oneshot(post("/v1/ingress/evil", shift_open_json()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["error_code"], "UNKNOWN_SOURCE");
    }

    /// The accepted names are the configured list (`[ingress] sources`): a listed one reaches the
    /// handler with the same payload, one the list leaves out — the default's included — does not.
    #[tokio::test]
    async fn the_accepted_sources_are_the_configured_list() {
        let (_d, state) = fresh_state().await;
        let app = router_accepting(
            state,
            Arc::new(IngressCfg {
                sources: vec!["pos-a".to_string(), "pos_b".to_string()],
            }),
        );
        for source in ["pos-a", "pos_b"] {
            let resp = app
                .clone()
                .oneshot(post(
                    &format!("/v1/ingress/{source}"),
                    "{not json".to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{source}");
            assert_eq!(body_json(resp).await["error_code"], "MALFORMED_JSON");
        }
        let resp = app
            .oneshot(post("/v1/ingress/webcheck", shift_open_json()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["error_code"], "UNKNOWN_SOURCE");
        assert_eq!(
            body["error_message"],
            "unknown ingress source \"webcheck\" (expected pos-a, pos_b)"
        );
    }

    /// Malformed JSON is 400 with the typed envelope (no bare axum error).
    #[tokio::test]
    async fn malformed_json_is_400() {
        let (_d, state) = fresh_state().await;
        let resp = router(state)
            .oneshot(post("/v1/ingress/webcheck", "{not json".to_string()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        assert_eq!(body["error_code"], "MALFORMED_JSON");
    }

    /// An idempotency key in the gateway's own re-issue namespace (`offline-reissue-…`, a send
    /// that never left) is refused 422 `IDEMPOTENCY_KEY_RESERVED` before the inbox: no row. The
    /// prefix only counts at the start of the key.
    #[tokio::test]
    async fn a_reserved_idempotency_key_is_refused_before_the_inbox() {
        let (_d, state) = fresh_state().await;
        let pool = state.main_pool.clone();
        let app = router(state);
        let reserved = shift_open_json().replace("\"k-1\"", "\"offline-reissue-0123abcd\"");
        let resp = app
            .clone()
            .oneshot(post("/v1/ingress/webcheck", reserved))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_json(resp).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error_code"], "IDEMPOTENCY_KEY_RESERVED");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "refused before the inbox");
        // Not at the start: an ordinary key, it reaches the write path (here: not implemented).
        let ordinary = shift_open_json().replace("\"k-1\"", "\"k-offline-reissue-1\"");
        let resp = app
            .oneshot(post("/v1/ingress/webcheck", ordinary))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    }

    /// An idempotency key with nothing in it — empty, spaces, a tab — is refused
    /// `400 BAD_REQUEST_KEY` by the POST and by `GET /v1/request/:fn` alike, before anything is
    /// recorded: no inbox row, no audit row. An X report, which keeps no key, is refused too. A
    /// key that has anything in it is taken exactly as sent, its own spaces included.
    #[tokio::test]
    async fn a_blank_idempotency_key_is_refused_before_the_inbox() {
        let (_d, state) = fresh_state().await;
        let pool = state.main_pool.clone();
        let app = router(state);
        let sent_with =
            |key: &str| shift_open_json().replace("\"k-1\"", &serde_json::to_string(key).unwrap());
        let recorded = || async {
            let of = |table: &'static str| {
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                }
            };
            (of("ingress_inbox").await, of("audit_log").await)
        };
        let (rows, audits) = recorded().await;
        assert_eq!(rows, 0);
        for (key, query) in [
            ("", ""),
            (" ", "%20"),
            ("   ", "%20%20%20"),
            ("\t", "%09"),
            (" \t\r\n", "%20%09%0D%0A"),
        ] {
            let x_report = sent_with(key).replace("\"SHIFT_OPEN\"", "\"X_REPORT\"");
            let asked = [
                post("/v1/ingress/webcheck", sent_with(key)),
                post("/v1/ingress/webcheck", x_report),
                get(&format!("/v1/request/{FN}?key={query}")),
            ];
            let mut answers = Vec::new();
            for request in asked {
                let resp = app.clone().oneshot(request).await.unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{key:?}");
                let mut body = body_json(resp).await;
                assert_eq!(body["error_code"], "BAD_REQUEST_KEY", "{key:?}");
                assert_eq!(body["request_id"].as_str().unwrap().len(), 32, "{key:?}");
                // Each answer has an id of its own; everything else is one and the same body.
                body["request_id"] = serde_json::Value::Null;
                answers.push(body);
            }
            assert_eq!(answers[0], answers[1], "{key:?}");
            assert_eq!(
                answers[0], answers[2],
                "{key:?}: the POST and the GET agree"
            );
            assert_eq!(recorded().await, (0, audits), "{key:?}: nothing recorded");
        }
        // A key beside them works, and is not trimmed: `GET` finds it only as it was sent.
        let kept = ingress_inbox::NewInboxEntry {
            request_id: [7; 16],
            fiscal_number: FN.to_string(),
            protocol: Protocol::Rest,
            operation_type: "SHIFT_OPEN".to_string(),
            idempotency_key: " k 1 ".to_string(),
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0; 32],
            correlation_id: None,
            signed_by_cashier_id: None,
            driver_id: None,
            business_ts: None,
            total_sum_kop: None,
        };
        ingress_inbox::insert(&pool, &kept).await.unwrap();
        for (query, status) in [
            ("%20k%201%20", StatusCode::ACCEPTED),
            ("k%201", StatusCode::NOT_FOUND),
        ] {
            let resp = app
                .clone()
                .oneshot(get(&format!("/v1/request/{FN}?key={query}")))
                .await
                .unwrap();
            assert_eq!(resp.status(), status, "{query}");
        }
        let resp = app
            .oneshot(post("/v1/ingress/webcheck", sent_with(" k 2")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    }

    /// A body over the limit is rejected (413) by the body-limit layer before
    /// the handler runs.
    #[tokio::test]
    async fn oversized_body_is_413() {
        let (_d, state) = fresh_state().await;
        let big = "x".repeat(MAX_BODY_BYTES + 1);
        let resp = router(state)
            .oneshot(post("/v1/ingress/webcheck", big))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    // ─── piece-6 — GET /v1/status/:fn ────────────────────────────────────

    use crate::db::models::enums::{NodeMode, ShiftState};

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    /// Status projects `node_state` (mode / shift / next_lnd) + carries
    /// `schema_version`; with no acked doc + no offline session both are null.
    #[tokio::test]
    async fn status_reflects_node_state() {
        let (_d, state) = fresh_state().await;
        node_state::upsert_initial(
            &state.main_pool,
            FN,
            NodeMode::Online,
            ShiftState::Closed,
            5,
        )
        .await
        .unwrap();
        let resp = router(state)
            .oneshot(get(&format!("/v1/status/{FN}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = body_json(resp).await;
        assert_eq!(b["schema_version"], "1.0");
        assert_eq!(b["fiscal_number"], FN);
        assert_eq!(b["node_mode"], "ONLINE");
        assert_eq!(b["shift_state"], "CLOSED");
        assert_eq!(b["next_local_number"], 5);
        assert!(b["last_server_fiscal_no"].is_null());
        assert!(b["offline_session"].is_null());
    }

    /// Status names the register's configured fiscal mode, `test` or `prod`, so a client that
    /// must never touch a production register (the Maria-304 mirror) can refuse one before its
    /// first command. Only the status answer carries it: an ingress answer does not.
    #[tokio::test]
    async fn status_names_the_registers_fiscal_mode() {
        for (mode, wire) in [(FiscalMode::Test, "test"), (FiscalMode::Prod, "prod")] {
            let (_d, state) = fresh_state_in(mode).await;
            node_state::upsert_initial(
                &state.main_pool,
                FN,
                NodeMode::Online,
                ShiftState::Closed,
                1,
            )
            .await
            .unwrap();
            let app = router(state);
            let resp = app
                .clone()
                .oneshot(get(&format!("/v1/status/{FN}")))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let b = body_json(resp).await;
            assert_eq!(b["fiscal_mode"], wire, "{mode:?}");
            // The rest of the answer is what it was.
            assert_eq!(b["node_mode"], "ONLINE");
            assert_eq!(b["next_local_number"], 1);

            let resp = app
                .oneshot(post("/v1/ingress/webcheck", shift_open_json()))
                .await
                .unwrap();
            let b = body_json(resp).await;
            assert!(b.get("fiscal_mode").is_none(), "{mode:?}: {b}");
        }
    }

    /// CF1 — reading a DIFFERENT FN through this listener is forbidden (403).
    #[tokio::test]
    async fn status_cross_fn_is_403() {
        let (_d, state) = fresh_state().await;
        node_state::upsert_initial(
            &state.main_pool,
            FN,
            NodeMode::Online,
            ShiftState::Closed,
            1,
        )
        .await
        .unwrap();
        let resp = router(state)
            .oneshot(get("/v1/status/4000000999"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let b = body_json(resp).await;
        assert_eq!(b["error_code"], "FN_FORBIDDEN");
    }

    /// A configured FN with no `node_state` row yet → 404 (no runtime state).
    #[tokio::test]
    async fn status_no_node_state_is_404() {
        let (_d, state) = fresh_state().await;
        let resp = router(state)
            .oneshot(get(&format!("/v1/status/{FN}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let b = body_json(resp).await;
        assert_eq!(b["error_code"], "NO_NODE_STATE");
    }

    /// An active offline session surfaces as `offline_session: {id, state}`.
    #[tokio::test]
    async fn status_surfaces_active_offline_session() {
        let (_d, state) = fresh_state().await;
        node_state::upsert_initial(
            &state.main_pool,
            FN,
            NodeMode::Offline,
            ShiftState::Opened,
            1,
        )
        .await
        .unwrap();
        let sid = [0x55u8; 16];
        sqlx::query(
            "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
             VALUES (?, ?, 'OPEN', ?)",
        )
        .bind(sid.as_slice())
        .bind(FN)
        .bind("2026-06-07T00:00:00Z")
        .execute(&state.main_pool)
        .await
        .unwrap();
        let resp = router(state)
            .oneshot(get(&format!("/v1/status/{FN}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = body_json(resp).await;
        assert_eq!(b["offline_session"]["state"], "OPEN");
        assert_eq!(
            b["offline_session"]["id"], "55555555555555555555555555555555",
            "offline session id is lowercase-32-hex"
        );
        // review-r1 (C-Medium-1): pin the wire enum strings — a NodeMode /
        // ShiftState rename must break THIS surface's contract, not slip
        // through (status_reflects_node_state covers ONLINE/CLOSED).
        assert_eq!(b["node_mode"], "OFFLINE");
        assert_eq!(b["shift_state"], "OPENED");
    }

    /// Seed a terminal `ACK` doc with a given `server_fiscal_no` at `lnd`.
    async fn seed_ack(pool: &SqlitePool, lnd: i64, server_fiscal_no: &str) {
        use crate::db::models::enums::DocType;
        use crate::db::models::ids::{DocumentId, RequestId};
        let new = fiscal_documents::NewDocument {
            document_id: DocumentId::new(),
            request_id: RequestId::new(),
            fiscal_number: FN.to_string(),
            shift_id: None,
            offline_session_id: None,
            lnd,
            doc_type: DocType::Sell,
            backend_profile_id: "b".to_string(),
            transport_profile_id: "t".to_string(),
            fs_mode: "ONLINE",
            business_ts: "2026-06-07T00:00:00Z".to_string(),
            total_sum_kop: Some(15000),
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0u8; 32],
            source_sha256: [0u8; 32],
            unsigned_xml_sha256: None,
            previous_hash: None,
            signed_by_cashier_id: None,
            signing_config_snapshot_id: None,
        };
        fiscal_documents::insert_prepared(pool, &new).await.unwrap();
        sqlx::query(
            "UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = ? \
             WHERE fiscal_number = ? AND lnd = ?",
        )
        .bind(server_fiscal_no)
        .bind(FN)
        .bind(lnd)
        .execute(pool)
        .await
        .unwrap();
    }

    /// review-r1 (Low): the status endpoint surfaces a REAL `last_server_fiscal_no`
    /// (not just the null case) — the HTTP projection of an acked receipt.
    #[tokio::test]
    async fn status_surfaces_last_server_fiscal_no() {
        let (_d, state) = fresh_state().await;
        node_state::upsert_initial(
            &state.main_pool,
            FN,
            NodeMode::Online,
            ShiftState::Closed,
            9,
        )
        .await
        .unwrap();
        seed_ack(&state.main_pool, 8, "777042").await;
        let resp = router(state)
            .oneshot(get(&format!("/v1/status/{FN}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = body_json(resp).await;
        assert_eq!(b["last_server_fiscal_no"], "777042");
    }
}
