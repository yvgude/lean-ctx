// SPDX-License-Identifier: Apache-2.0
//! Shared upstream forward path for OpenAI-compatible providers.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderValue, Request, StatusCode, request::Parts},
    response::Response,
};

use super::ProxyState;
use super::admitted::{self, AdmittedBody};
use super::connector::schedule_provider_connector;
use super::intent::classify_and_store_proxy_intent;

#[cfg(feature = "shape-xlat")]
mod xlat;

mod admission;
mod driver;
pub(crate) mod enterprise_headers;
mod headers;
pub(crate) mod model_rule;
mod origin_gate;
mod prepare;
pub mod trace_id;
mod transport;

#[cfg(test)]
mod tests;

pub(crate) use admission::{Caller, principal_of, sealed_principal};
#[allow(unused_imports)] // re-exported for proxy::* and tests
pub(super) use headers::{
    ALLOWED_REQUEST_HEADERS, FORWARDED_HEADERS, is_allowed_request_header,
    is_forwarded_response_header,
};
pub(super) use transport::xlat_stream_body;

// Unit tests import these via `use super::*`.
#[cfg(test)]
#[allow(unused_imports)]
use super::codec::{
    RequestBodyEncoding, decode_gzip_bounded, encode_gzip, encode_zstd, is_retryable_status,
    request_body_encoding,
};
#[cfg(test)]
#[allow(unused_imports)]
use headers::should_forward_request_header;
#[cfg(test)]
#[allow(unused_imports)]
pub(super) use prepare::{cohort_arm, prepare_request_body, wire_context};

pub(crate) mod pipeline;
pub use lean_ctx::core::config::PipelineConfig;
pub use pipeline::{CompressionPipeline, PipelineReport, StageReport};

const HEADROOM_COMPRESSED_HEADER: &str = "x-headroom-compressed";
const OCLA_BUDGET_SCOPE_HEADER: &str = "x-ocla-budget-scope";
const ESTIMATED_CHARS_PER_TOKEN: u64 = 4;
/// The serving provider is not in the Cloud policy's `allowed_providers`.
const PROVIDER_NOT_ALLOWED: &str = "destination.provider_not_allowed";
/// The request has no valid form for the target its model alias names.
pub(crate) const ROUTE_UNAVAILABLE: &str = "destination.route_unavailable";
/// The installed Cloud policy cannot be trusted; nothing leaves.
const PROVIDER_POLICY_UNAVAILABLE: &str = "destination.provider_policy_unavailable";

/// The gateway refusal for a Cloud `allowed_providers` verdict: not allowed
/// is withheld (403), an untrusted policy is unavailable (503).
fn provider_policy_refusal(
    verdict: Result<Option<String>, String>,
) -> Option<(admitted::GatewayRefusal, String)> {
    match verdict {
        Ok(None) => None,
        Ok(Some(reason)) => Some((
            admitted::GatewayRefusal::withheld(PROVIDER_NOT_ALLOWED),
            reason,
        )),
        Err(reason) => Some((
            admitted::GatewayRefusal::unavailable(PROVIDER_POLICY_UNAVAILABLE),
            reason,
        )),
    }
}

/// Check whether an incoming request was already compressed by Headroom.
pub(super) fn is_headroom_compressed(parts: &axum::http::request::Parts) -> bool {
    parts
        .headers
        .get(HEADROOM_COMPRESSED_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// Default request-body ceiling (MiB). A large-codebase refactor with several
/// big files in context easily exceeds the old 10 MiB cap, which surfaced to the
/// agent as a hard `400` mid-task. Raised and made configurable via
/// `LEAN_CTX_PROXY_MAX_BODY_MB`.
const DEFAULT_MAX_BODY_MB: usize = 64;

#[derive(Clone)]
struct ProxyDispatchResult {
    error: Option<StatusCode>,
    response: std::sync::Arc<std::sync::Mutex<Option<Response>>>,
    economics: lean_ctx::core::execution_lifecycle::ProxyEconomicsObservation,
}

struct ProxyContextIntent {
    kernel_data: lean_ctx::core::context_kernel::proxy_bridge::ProxyRequestData,
    #[cfg(feature = "enterprise")]
    causal_session_id: String,
    #[cfg(feature = "enterprise")]
    causal_request: Option<serde_json::Value>,
    #[cfg(feature = "enterprise")]
    causal_turn_provided: u64,
}

#[derive(Clone, Copy)]
enum ProxyTerminalKind {
    CacheHit,
}

struct ProxyPrepared {
    state: ProxyState,
    extra_stream_types: Vec<String>,
    usage_provider: crate::usage::Provider,
    url_model: Option<String>,
    cohort: crate::holdout::Cohorts,
    wire: Option<Box<crate::usage::WireContext>>,
    xlat: bool,
    model: Option<String>,
    cache_prompt_hash: String,
    cache_alignment_score: u8,
    headroom_compatible: bool,
    determinism_audit: super::determinism_guard::DeterminismProof,
    determinism_proof: super::determinism_guard::DeterminismProof,
    pipeline_report: Option<PipelineReport>,
    tokens_pruned: usize,
    original_tokens: usize,
    task_class: String,
    content_dedup_tokens_saved: usize,
    original_size: usize,
    compressed_size: usize,
    compression_candidate: bool,
    tokens_saved: u64,
    route: Option<crate::routing::RouteDecision>,
    stats_label: String,
    introspect: Option<(serde_json::Value, super::introspect::Provider)>,
    prefix_replay: Option<(
        u64,
        Vec<u8>,
        Vec<serde_json::Value>,
        usize,
        super::prefix_replay::SentPrefix,
    )>,
    // A response confirms the send, independently of later response decoding.
    upstream_send_succeeded: bool,
    /// A sent attempt whose transport observation could not be saved
    /// (AP10-C5): the reply carries `transport::EGRESS_EVIDENCE_HEADER`.
    egress_unobserved: bool,
    /// Records the provider-sealed items of the response, bound to the
    /// context and authority of this request.
    sealed_recorder: Option<super::sealed_origin::Recorder>,
    upstream_started: Option<std::time::Instant>,
    context_ir: Option<ProxyContextIntent>,
    terminal: Option<ProxyTerminalKind>,
    /// Blocks this request's compression left whole under protection because
    /// no recovery copy could back a shorter form: codes and counts only.
    kept_whole: super::compress::KeptWhole,
}

struct AdmittedProxyRequest {
    parts: Parts,
    raw_body_bytes: axum::body::Bytes,
    body_limit: usize,
    #[cfg(feature = "enterprise")]
    gate_rules: Option<super::policy_gate::GateRules>,
}

struct ProxyOutbound {
    parts: Parts,
    upstream_base: String,
    /// The only body dispatch can send: admitted, receipt-bound and tied to
    /// the upstream URL it was admitted for.
    forwarded_body: AdmittedBody,
    prepared: ProxyPrepared,
}

enum PreparedProxyRequest {
    Upstream(Box<ProxyOutbound>),
    Terminal(Box<ProxyPrimitive>),
}

enum ProxyPrimitive {
    Upstream {
        response: Result<reqwest::Response, StatusCode>,
        prepared: ProxyPrepared,
    },
    Cache {
        response: Response,
        prepared: ProxyPrepared,
    },
    Policy {
        response: Response,
        original_tokens: usize,
        trace_id: String,
        /// Which gate refused; recorded as the skipped stages' reason.
        reason: &'static str,
    },
}

struct ProxyProcessed {
    result: ProxyDispatchResult,
    prepared: Option<ProxyPrepared>,
    skip_reason: Option<&'static str>,
}

struct ProxyDriver<'a, F> {
    state: Option<ProxyState>,
    request: Option<Request<Body>>,
    admitted: Option<AdmittedProxyRequest>,
    prepared_request: Option<PreparedProxyRequest>,
    upstream_base: &'a str,
    default_path: &'a str,
    compress_body: Option<F>,
    provider_label: &'a str,
    extra_stream_types: Vec<String>,
    trace_id: String,
}

fn proxy_dispatch_result(
    response: Response,
    tokens_pruned: usize,
    original_tokens: usize,
    task_class: &str,
) -> ProxyDispatchResult {
    ProxyDispatchResult {
        error: None,
        response: std::sync::Arc::new(std::sync::Mutex::new(Some(response))),
        economics: lean_ctx::core::execution_lifecycle::ProxyEconomicsObservation {
            tokens_pruned,
            original_tokens,
            task_class: task_class.to_owned(),
        },
    }
}

pub(super) fn max_body_bytes() -> usize {
    std::env::var("LEAN_CTX_PROXY_MAX_BODY_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|mb| *mb > 0)
        .unwrap_or(DEFAULT_MAX_BODY_MB)
        .saturating_mul(1024 * 1024)
}

/// Appends lean-ctx's diagnosis to an upstream `401 … insufficient permissions`
/// body (#1774), preserving the original text byte for byte.
///
/// Any other 401 — a revoked key, a genuine organization-permission problem —
/// passes through untouched: guessing at those would be worse than staying quiet.
async fn annotate_openai_scope_401(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, max_body_bytes()).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if !text.contains("api.responses.write") && !text.contains("insufficient permissions") {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let hint = "lean-ctx: this looks like a ChatGPT subscription token sent to the OpenAI \
                platform API. api.openai.com accepts API keys only, so it reports a missing \
                scope rather than the real cause. Codex with a ChatGPT login belongs on the \
                subscription rail: run `lean-ctx proxy codex-chatgpt on` with the proxy \
                running. If you meant to use an API key, set OPENAI_API_KEY.";
    let annotated = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(mut doc) => {
            if let Some(error) = doc.get_mut("error").and_then(|e| e.as_object_mut()) {
                let message = error
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                if let Some(message) = message {
                    error.insert(
                        "message".to_string(),
                        serde_json::Value::String(format!("{message}\n\n{hint}")),
                    );
                }
                error.insert(
                    "lean_ctx_hint".to_string(),
                    serde_json::Value::String(hint.to_string()),
                );
            }
            serde_json::to_vec(&doc).unwrap_or_else(|_| bytes.to_vec())
        }
        Err(_) => format!("{text}\n\n{hint}").into_bytes(),
    };
    // The body length changed. `build_response` never forwards content-length,
    // but drop it defensively so no stale value can survive.
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(annotated))
}

fn apply_ocla_budget_admission(
    parts: &axum::http::request::Parts,
    estimated_bytes: usize,
) -> Result<(), StatusCode> {
    let Some(scope) = parts
        .headers
        .get(OCLA_BUDGET_SCOPE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let estimated_tokens = (estimated_bytes as u64).saturating_add(ESTIMATED_CHARS_PER_TOKEN - 1)
        / ESTIMATED_CHARS_PER_TOKEN;
    lean_ctx::core::ocla::wire_api::admit_budgeted_request(scope, estimated_tokens, 0.0)
        .map_err(|_| StatusCode::PAYMENT_REQUIRED)
}

#[allow(clippy::if_not_else)]
pub async fn forward_request(
    State(state): State<ProxyState>,
    req: Request<Body>,
    upstream_base: &str,
    default_path: &str,
    compress_body: impl FnOnce(serde_json::Value, usize) -> (Vec<u8>, usize, usize) + Send,
    provider_label: &str,
    extra_stream_types: &[&str],
) -> Result<Response, StatusCode> {
    let trace_id = trace_id::extract_or_generate_trace_id(req.headers());
    let (mut parts, body) = req.into_parts();
    // A presenter capability the host showed: taken out of the headers here,
    // before anything else sees the request; request state from now on.
    let presenter = super::request_project::take_presenter(&mut parts.headers);
    let body_limit = super::bedrock::request_body_limit(&parts).unwrap_or_else(max_body_bytes);
    let body_bytes = axum::body::to_bytes(body, body_limit)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let request_scope = format!(
        "proxy:{provider_label}:{}:{}:{}:{trace_id}",
        parts.method,
        parts.uri,
        blake3::hash(&body_bytes).to_hex()
    );
    let req = Request::from_parts(parts, Body::from(body_bytes));
    let lifecycle = lean_ctx::core::execution_lifecycle::ExecutionLifecycle::global();
    let result = super::request_project::as_presenter(
        presenter,
        Box::pin(
            lifecycle.run(
                lean_ctx::core::execution_lifecycle::ToolRequest {
                    tool_name: "proxy_forward".to_owned(),
                    query: None,
                    session_id: trace_id.clone(),
                    agent_id: provider_label.to_owned(),
                    surface: lean_ctx::core::execution_lifecycle::ToolSurface::Proxy,
                    idempotency_key: Some(request_scope),
                },
                lean_ctx::core::execution_lifecycle::RuntimeContext {
                    client_name: Some(provider_label.to_owned()),
                    project_root: None,
                },
                lean_ctx::core::execution_lifecycle::ProductEntitlements::default(),
                ProxyDriver {
                    state: Some(state),
                    request: Some(req),
                    admitted: None,
                    prepared_request: None,
                    upstream_base,
                    default_path,
                    compress_body: Some(compress_body),
                    provider_label,
                    extra_stream_types: extra_stream_types
                        .iter()
                        .map(|value| (*value).to_owned())
                        .collect(),
                    trace_id,
                },
            ),
        ),
    )
    .await;

    let completed = match result {
        Ok(completed) => completed,
        Err(lean_ctx::core::execution_lifecycle::LifecycleRunError::Dispatch(status)) => {
            return Err(status);
        }
        Err(
            lean_ctx::core::execution_lifecycle::LifecycleRunError::Aborted(_)
            | lean_ctx::core::execution_lifecycle::LifecycleRunError::ReplayTypeMismatch,
        ) => {
            return Err(StatusCode::CONFLICT);
        }
    };
    if let Some(status) = completed.error {
        // A failure the proxy answers itself; when a sent attempt is not on
        // record its answer states that (AP10-C5).
        let stated = completed
            .response
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        return stated.ok_or(status);
    }
    let mut response = completed
        .response
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .ok_or(StatusCode::CONFLICT)?;
    let value_metrics = lean_ctx::core::proxy_value_metrics::session_metrics();
    let compression_ratio = lean_ctx::core::proxy_value_metrics::compression_ratio();
    if let Ok(value) = HeaderValue::from_str(&format!("{compression_ratio:.4}")) {
        response
            .headers_mut()
            .insert("x-leanctx-compression-ratio", value);
    }
    if let Some(session_cpao_micros) = value_metrics.session_cpao_micros
        && let Ok(value) = HeaderValue::from_str(&session_cpao_micros.to_string())
    {
        response
            .headers_mut()
            .insert("x-leanctx-cpao-micros", value);
    }
    Ok(response)
}

#[allow(clippy::if_not_else)]
async fn prepare_upstream_request(
    State(state): State<ProxyState>,
    admitted: AdmittedProxyRequest,
    upstream_base: &str,
    default_path: &str,
    compress_body: impl FnOnce(serde_json::Value, usize) -> (Vec<u8>, usize, usize),
    provider_label: &str,
    extra_stream_types: &[&str],
    trace_id: String,
) -> Result<PreparedProxyRequest, StatusCode> {
    let AdmittedProxyRequest {
        mut parts,
        raw_body_bytes,
        body_limit,
        #[cfg(feature = "enterprise")]
        gate_rules,
    } = admitted;
    // Operator aliases: may rewrite `model` in the parsed body (before
    // compression, so exactly one serialization) and re-target the upstream.
    // A model that is no alias routes nothing; an alias without a usable
    // target is refused below. An org policy may exempt specific
    // projects from alias rewrites that change the model (#25).
    let routing_rules = lean_ctx::core::config::Config::load().proxy.routing.clone();
    #[cfg(feature = "enterprise")]
    let downgrade_forbidden = gate_rules.as_ref().is_some_and(|rules| {
        let project = parts
            .extensions
            .get::<super::gateway_identity::GatewayTags>()
            .and_then(|t| t.project.clone());
        super::policy_gate::downgrade_forbidden(rules, project.as_deref())
    });
    #[cfg(not(feature = "enterprise"))]
    let downgrade_forbidden = false;
    let route_upstreams =
        (routing_rules.is_active() && !downgrade_forbidden).then(|| state.upstream_snapshot());
    // Cross-shape translation (enterprise#16) only exists for the exact
    // messages-create call — count_tokens/batches subpaths have no OpenAI
    // equivalent and must stay within-shape.
    let xlat_ok = cfg!(feature = "shape-xlat")
        && provider_label == "Anthropic"
        && parts
            .uri
            .path()
            .trim_end_matches('/')
            .ends_with("/v1/messages");

    // G01: the gateway decides on what the caller supplied before any
    // optimisation, selection, compression or derived store reads it. From
    // here on `raw_body_bytes` is the admitted body: every later stage —
    // including the cache-safety revert — sees and restores only that.
    let mut original_parsed =
        super::determinism_guard::parse_request_body(&raw_body_bytes, &parts, body_limit);
    let caller_bytes = raw_body_bytes.len();
    // The host's own tool list, read on the document as the host sent it —
    // before the gateway's decision or any pass changes the body: the only
    // thing a recovery stub of this request may name (see below).
    let mut handles = super::sticky_tools::HandleUse::for_request(
        original_parsed.as_ref(),
        provider_label != "Bedrock",
    );
    // The alias decision depends on the requested model alone; taking it on a
    // model-only probe names the expected destination without reading content.
    let expected_route = match (original_parsed.as_ref(), route_upstreams.as_ref()) {
        (Some(doc), Some(up)) => {
            super::routing::probe_document(doc, provider_label, up, &routing_rules, xlat_ok)
        }
        _ => Ok(None),
    };
    // The operator named another destination for this model and it cannot take
    // the request: nothing leaves, instead of going to the default provider.
    let Ok(expected_route) = expected_route else {
        let refusal = admitted::GatewayRefusal::withheld(ROUTE_UNAVAILABLE);
        tracing::warn!("lean-ctx proxy: {}", refusal.message());
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    };
    let leaving = admission::Leaving {
        provider: provider_label,
        upstream_base,
        route: expected_route.as_ref(),
    };
    // mz14: model origin / host country / vendor-direct CN, on the expected
    // destination before admission does any work (rechecked on the final
    // destination below).
    let registry_id = parts
        .extensions
        .get::<super::providers::RegistryProviderId>()
        .map(|r| r.id.clone());
    if let Some(refused) = origin_gate::admit(
        origin_gate::Destination {
            base: expected_route
                .as_ref()
                .and_then(|r| r.upstream_base.as_deref())
                .unwrap_or(upstream_base),
            model: expected_route
                .as_ref()
                .map(|r| r.model.as_str())
                .or_else(|| {
                    original_parsed
                        .as_ref()
                        .and_then(|doc| doc.get("model"))
                        .and_then(serde_json::Value::as_str)
                }),
            registry_id: registry_id.as_deref(),
        },
        provider_label,
        caller_bytes,
        &trace_id,
    ) {
        return Ok(refused);
    }
    // The caller's path, query and relayed headers leave with the body:
    // admitted first (AP10-C2).
    if let Err(refusal) = admission::admit_target(&parts, original_parsed.as_ref(), leaving).await {
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }
    let mut caller =
        match admission::admit_caller(&parts, original_parsed.as_ref(), caller_bytes, leaving) {
            Ok(caller) => caller,
            Err(refusal) => {
                return Ok(admission::refused(
                    &refusal,
                    provider_label,
                    caller_bytes,
                    &trace_id,
                ));
            }
        };
    if caller.is_refused() {
        let refusal = admitted::record_refusal(caller.into_admission(), caller_bytes, None).await;
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }
    let raw_body_bytes = match caller.take_rewritten() {
        Some(admitted_doc) => {
            let logical =
                serde_json::to_vec(&admitted_doc).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            original_parsed = Some(admitted_doc);
            axum::body::Bytes::from(prepare::encode_request_body(&parts, logical)?)
        }
        None => raw_body_bytes,
    };
    let original_messages = original_parsed
        .as_ref()
        .map(super::determinism_guard::cache_relevant_messages);
    // #1905: decide the input-compression holdout arm once, on the admitted
    // form of the caller's body, before any stage rewrites it. The control
    // arm skips pre-optimization here and every compression stage in
    // `prepare_request_body` and the pipeline below. "Uncompressed" is not
    // "unadmitted": the arm is read after the gateway's decision above, and
    // the control arm passes the final egress admission below like any other
    // request.
    let compression_arm = original_parsed
        .as_ref()
        .and_then(super::holdout::compression_holdout_arm);
    let compression_control = compression_arm == Some(super::holdout::Arm::Control);
    // Every pass below that may shorten a block runs observed: what it leaves
    // whole under protection for want of a recovery copy is counted by code
    // (`compress::KeptWhole`) and stated with the response and the receipt.
    // The same passes carry what the request knows about the recovery stubs
    // it hands to the model (`sticky_tools`). A stub names the Engine's
    // expand tool, and the proxy declares no tool: whether a stub may be
    // issued at all was settled above (`handles`), on the caller's document
    // as the host sent it, for every pass — only a request whose own tool list names
    // that tool and whose settings let the model call it gets one, under
    // the name the host registered. A Bedrock request — its body is the
    // provider's own format, not one whose tool list is read here — issues
    // no stub. `issued` holds each stubbed block next to its original until
    // the request has left (`compress::gate`).
    let mut kept_whole = super::compress::KeptWhole::default();
    let mut issued = super::compress::gate::Issued::default();
    let (mut body_bytes, mut pre_optimize_result) =
        observed_pass(&mut kept_whole, &mut handles, &mut issued, || {
            serde_json::from_slice::<serde_json::Value>(&raw_body_bytes)
                .ok()
                .filter(|_| !compression_control)
                .and_then(|mut parsed_body| {
                    let result = crate::pre_optimize::pre_optimize(&mut parsed_body)?;
                    let serialized = serde_json::to_vec(&parsed_body).ok()?;
                    Some((serialized.into(), Some(result)))
                })
                .unwrap_or((raw_body_bytes.clone(), None))
        });
    // Determinism telemetry: report a warning score to the caller, but keep the
    // request byte-for-byte intact. Scanning the raw body also makes this work
    // consistently for every provider shape handled by the shared forwarder.
    let cache_alignment_score = crate::cache_aligner::detect_volatile_content(
        std::str::from_utf8(&body_bytes).unwrap_or_default(),
    )
    .alignment_score;
    let mut lineage = super::lineage::from_trusted_request(&parts, &raw_body_bytes);
    if let Some(context) = lineage.as_mut() {
        context.trace_id.clone_from(&trace_id);
    }

    let route_hook = |parsed: &mut serde_json::Value| {
        route_upstreams.as_ref().and_then(|up| {
            // An unroutable alias was refused above.
            super::routing::route_request(parsed, provider_label, up, &routing_rules, xlat_ok)
                .ok()
                .flatten()
        })
    };
    let headroom_compatible = is_headroom_compressed(&parts);
    if headroom_compatible {
        super::anthropic::set_headroom_request(true);
    }
    super::anthropic::set_client_user_agent(
        parts
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok()),
    );
    let prepared = observed_pass(&mut kept_whole, &mut handles, &mut issued, || {
        prepare::prepare_request_body(
            &parts,
            &body_bytes,
            compress_body,
            route_hook,
            upstream_base,
            provider_label == "OpenAI",
            compression_arm,
        )
    });
    let mut prepared = prepared?;
    let guard = super::determinism_guard::DeterminismGuard::new(&trace_id);
    // The provider cached what this proxy forwarded on earlier turns, not
    // what the client sends: the guard protects that, and leaves content
    // forwarded for the first time (the newest tool result) to the rewrite.
    let sent_prefix = super::prefix_replay::sent_prefix(
        &[prepared.parsed.as_ref(), original_parsed.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(super::prefix_replay::request_conversation_id)
            .collect::<Vec<_>>(),
    );
    let mut determinism_proof = original_messages.as_deref().map_or_else(
        || guard.verify(&[], &[]),
        |before| {
            let after = prepared
                .parsed
                .as_ref()
                .map(super::determinism_guard::cache_relevant_messages)
                .unwrap_or_default();
            guard.verify_forwarded(before, &after, sent_prefix.as_ref())
        },
    );
    let determinism_audit = determinism_proof.clone();
    let guard_reverted = !determinism_proof.is_stable;
    if guard_reverted {
        tracing::warn!(
            request_id = %determinism_proof.request_id,
            frozen_bytes = determinism_proof.frozen_bytes,
            modification_start_byte = determinism_proof.modification_start_byte,
            "lean-ctx determinism violation: reverting request modifications"
        );
        // Safe mode is deliberately fail-closed for cache safety: resend exactly
        // the admitted form of what the caller supplied instead of allowing a
        // cache-busting rewrite. The caller's unadmitted bytes are gone.
        // The alias is the caller's destination, not a rewrite: it stays, with
        // the model name and wire shape its target needs and nothing else.
        let routed = prepared
            .route
            .as_ref()
            .and_then(|route| prepare::body_for_route(original_parsed.as_ref()?, route));
        if let Some(routed) = routed {
            let logical =
                serde_json::to_vec(&routed).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            prepared.body = prepare::encode_request_body(&parts, logical)?;
            prepared.parsed = Some(routed);
        } else {
            prepared.body = raw_body_bytes.to_vec();
            prepared.parsed = original_parsed.clone();
            prepared.route = None;
        }
        prepared.original_size = raw_body_bytes.len();
        prepared.compressed_size = raw_body_bytes.len();
        prepared.compression_candidate = false;
        prepared.content_dedup_tokens_saved = 0;
        body_bytes = raw_body_bytes.clone();
        pre_optimize_result = None;
        determinism_proof = original_messages.as_deref().map_or_else(
            || guard.verify(&[], &[]),
            |before| {
                let after = prepared
                    .parsed
                    .as_ref()
                    .map(super::determinism_guard::cache_relevant_messages)
                    .unwrap_or_default();
                guard.verify_forwarded(before, &after, sent_prefix.as_ref())
            },
        );
    }
    // An alias that resolved is a destination the operator chose: without it
    // the request would go to the default provider, so nothing leaves instead.
    if expected_route.as_ref().is_some_and(|expected| {
        prepared.route.as_ref().map(|r| &r.upstream_base) != Some(&expected.upstream_base)
    }) {
        let refusal = admitted::GatewayRefusal::withheld(ROUTE_UNAVAILABLE);
        tracing::warn!("lean-ctx proxy: {}", refusal.message());
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }
    if let Some(code) = super::outbound_model_policy::outbound_violation(prepared.parsed.as_ref()) {
        let refusal = admitted::GatewayRefusal::withheld(code);
        tracing::warn!("lean-ctx proxy: {}", refusal.message());
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }
    // Cloud `security.allowed_providers` (ent2-4) on the host the request is
    // actually sent to after routing (the same base the wire uses below),
    // never on a label or registry id from local config; a damaged Cloud
    // policy refuses (503).
    let serving_base = prepared
        .route
        .as_ref()
        .and_then(|r| r.upstream_base.as_deref())
        .unwrap_or(upstream_base);
    let provider_refusal = provider_policy_refusal(
        lean_ctx::core::policy::cloud_agents::provider_refusal(serving_base),
    )
    // `security.allowed_models`, on the model that is about to leave.
    .or_else(|| model_rule::refusal(&parts, prepared.parsed.as_ref(), &prepared.body));
    if let Some((refusal, reason)) = provider_refusal {
        tracing::warn!("lean-ctx proxy: {} ({reason})", refusal.message());
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }
    if let Some(refused) = origin_gate::admit(
        origin_gate::Destination {
            base: serving_base,
            model: prepared
                .parsed
                .as_ref()
                .and_then(|doc| doc.get("model"))
                .and_then(serde_json::Value::as_str),
            registry_id: registry_id.as_deref(),
        },
        provider_label,
        caller_bytes,
        &trace_id,
    ) {
        return Ok(refused);
    }
    apply_ocla_budget_admission(&parts, prepared.body.len())?;
    let original_size = prepared.original_size;
    let mut compressed_size = prepared.compressed_size;
    let preserve_content_encoding = prepared.preserve_content_encoding;

    let mut pipeline_report = None;
    let mut pipeline_changed = false;
    // #1912: a guard revert promised the caller's own content — no pipeline
    // stage and no effort injection may run on top of it. #1905: neither may
    // the input-compression control arm, which is forwarded uncompressed.
    if !guard_reverted
        && !compression_control
        && let Some(messages) = prepared
            .parsed
            .as_mut()
            .and_then(|body| body.get_mut("messages"))
            .and_then(serde_json::Value::as_array_mut)
    {
        let messages_before_pipeline = messages.clone();
        let active_user_before_pipeline = messages
            .iter()
            .rposition(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("user")
            })
            .map(|index| (index, messages[index].clone()));
        let pipeline_config = lean_ctx::core::config::Config::load()
            .proxy
            .pipeline
            .clone();
        // Knowledge routing is advisory: it runs after pre-triage but before
        // compression, has a hard latency budget, and any miss leaves the
        // existing pipeline untouched.
        let context_advice = if pipeline_config.enable_knowledge_routing {
            let query = messages
                .iter()
                .rev()
                .find(|message| {
                    message.get("role").and_then(serde_json::Value::as_str) == Some("user")
                })
                .and_then(|message| message.get("content"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            let routing_task_id = trace_id.clone();

            if query.is_empty() {
                None
            } else {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(5),
                    tokio::task::spawn_blocking(move || {
                        lean_ctx_ext::core::knowledge_router::KnowledgeRouter {
                            manifests: Vec::new(),
                            resolvers: vec![std::sync::Arc::new(
                                lean_ctx_ext::core::knowledge_router::PatternReferenceResolver,
                            )],
                        }
                        .context_advice(
                            &routing_task_id,
                            &query,
                            &lean_ctx::core::task_spine::TaskProfileLocal::default(),
                            &lean_ctx_ext::core::knowledge_router::builtin_manifests(),
                            None,
                        )
                    }),
                )
                .await
                {
                    Ok(Ok(advice)) if !advice.is_empty() => Some(advice),
                    Ok(Ok(_)) => None,
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "knowledge routing task failed open");
                        None
                    }
                    Err(_) => {
                        tracing::debug!(
                            "knowledge routing exceeded 5ms; continuing without advice"
                        );
                        None
                    }
                }
            }
        } else {
            None
        };
        let outcome = observed_pass(&mut kept_whole, &mut handles, &mut issued, || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                CompressionPipeline::run_with_context_advice(
                    messages,
                    &pipeline_config,
                    context_advice.as_ref(),
                )
            }))
        });
        if let Ok(report) = outcome {
            pipeline_changed = *messages != messages_before_pipeline;
            pipeline_report = Some(report);
        } else {
            *messages = messages_before_pipeline;
            tracing::warn!("compression pipeline failed; continuing with prepared request");
        }
        if let Some((index, active_user)) = active_user_before_pipeline {
            if let Some(current) = messages.get_mut(index) {
                *current = active_user;
            }
        }
    }

    if let (Some(_), Some(parsed_body)) = (pipeline_report.as_ref(), prepared.parsed.as_mut()) {
        if pipeline_changed {
            let serialized =
                serde_json::to_vec(parsed_body).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            // The upstream still receives the caller's Content-Encoding, so a
            // rewritten gzip/zstd body must be re-encoded, not sent as plain JSON.
            prepared.body = prepare::encode_request_body(&parts, serialized)?;
            prepared.compression_candidate = true;
        }
    }

    // A block that still carries a recovery stub of this request leaves only
    // in a body that still lists the tool the stub names, exactly as the
    // host registered it. Every pass decided that before it wrote a stub;
    // this checks it on the document that leaves. Where it does not hold,
    // the stubbed blocks go back to their originals, whole and counted. The
    // tool list itself is never touched.
    if let Some(parsed_body) = prepared.parsed.as_mut() {
        let followable = handles.follows(parsed_body);
        if issued.settle(parsed_body, followable, &mut kept_whole) {
            let serialized =
                serde_json::to_vec(parsed_body).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            prepared.body = prepare::encode_request_body(&parts, serialized)?;
            prepared.compression_candidate = true;
        }
    }

    // #1912: when nothing changed the request's meaning — every rewrite was a
    // no-op or reverted — forward the caller's bytes untouched. A re-serialized
    // body reorders keys and reformats numbers, which busts provider prompt
    // caches keyed on the exact prefix bytes.
    //
    // `untouched` also tells the final admission that the body is exactly the
    // one the gateway already admitted.
    let untouched = if prepared.parsed.is_some() {
        prepared.parsed == original_parsed
    } else {
        prepared.body.as_slice() == raw_body_bytes.as_ref()
    };
    if untouched && prepared.parsed.is_some() {
        prepared.body = raw_body_bytes.to_vec();
        compressed_size = original_size;
    }

    let compression_candidate = prepared.compression_candidate;
    // Agent compaction (prepare) plus the pipeline's in-request tool-output
    // dedup (#1980); a reverted pipeline reports zero for its stage.
    let content_dedup_tokens_saved = prepared.content_dedup_tokens_saved
        + pipeline_report
            .as_ref()
            .map_or(0, PipelineReport::dedup_tokens_saved);
    let route = prepared.route;
    if let Some(provider) = route.as_ref().and_then(|r| r.credential.as_ref())
        && provider.shape == lean_ctx::core::config::WireShape::Gemini
    {
        // Remove the caller's Gemini credential selector before destination
        // admission and before build_upstream_url preserves the query string.
        super::providers::strip_gemini_api_key_query(&mut parts.uri)?;
    }
    let parsed = prepared.parsed;
    let intent_classification =
        classify_and_store_proxy_intent(&mut parts, parsed.as_ref(), lineage.as_ref(), &body_bytes);
    // Apply the routing decision to the wire: re-target the upstream and — for
    // registry providers holding their own key — swap the credential headers.
    let upstream_base = route
        .as_ref()
        .and_then(|r| r.upstream_base.as_deref())
        .unwrap_or(upstream_base);
    if let Some(provider) = route.as_ref().and_then(|r| r.credential.as_ref()) {
        // The gateway-held key is only for callers holding the lean-ctx token;
        // a bare provider header must not buy it through an alias.
        if parts
            .extensions
            .get::<super::server::ProviderKeyFallback>()
            .is_some()
        {
            tracing::warn!(
                "lean-ctx proxy: alias routes to '{}' (gateway-held key) but the request \
                 carries no lean-ctx token (401)",
                provider.id
            );
            return Err(StatusCode::UNAUTHORIZED);
        }
        super::providers::inject_gateway_credential(provider, &mut parts.headers)?;
    } else if route.as_ref().is_some_and(|r| r.upstream_base.is_some())
        && parts
            .extensions
            .get::<super::providers::RegistryProviderId>()
            .is_some_and(|entry| entry.gateway_managed_credential)
    {
        // The credential on the request is the gateway's own, injected for the
        // entry the caller addressed. It never goes to another provider.
        super::providers::strip_credential_headers(&mut parts.headers);
    }
    schedule_provider_connector(&parts, lineage.as_ref(), route.as_ref(), provider_label);
    // #895 Track B: assign output savings from the pristine parsed body; #1905
    // assigns input compression before rewrites so both arms survive the pipeline.
    let cohort = super::holdout::Cohorts {
        output: parsed
            .as_ref()
            .and_then(|p| prepare::cohort_arm(p, provider_label, default_path)),
        compression: compression_arm,
    };
    // Shape label drives compression/routing; stats identity may differ —
    // Grok registry routes speak OpenAI shape but meter under "Grok".
    let registry_id = parts
        .extensions
        .get::<super::providers::RegistryProviderId>()
        .map(|r| r.id.as_str());
    let stats_label = super::providers::stats_label(registry_id, provider_label).to_owned();

    let tokens_saved = original_size.saturating_sub(compressed_size) as u64 / 4;
    #[cfg(feature = "enterprise")]
    let causal_session_id = lineage
        .as_ref()
        .map_or_else(|| trace_id.clone(), |context| context.session_id.clone());
    #[cfg(feature = "enterprise")]
    let causal_turn_provided = lean_ctx::core::proxy_value_metrics::session_metrics()
        .request_count
        .saturating_add(1);
    let context_ir = {
        let proxy_headers: Vec<(String, String)> = parts
            .headers
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_owned(), v.to_owned()))
            })
            .collect();
        let kernel_data = lean_ctx::core::context_kernel::proxy_bridge::ProxyRequestData {
            headers: proxy_headers,
            input_tokens: original_size / 4,
            output_tokens: 0,
            tokens_saved: tokens_saved as usize,
            model: parsed
                .as_ref()
                .and_then(|v| v.get("model"))
                .and_then(|m| m.as_str())
                .map(String::from),
            provider: Some(provider_label.to_owned()),
            request_count: 1,
            ..Default::default()
        };
        Some(ProxyContextIntent {
            kernel_data,
            #[cfg(feature = "enterprise")]
            causal_session_id,
            #[cfg(feature = "enterprise")]
            causal_request: parsed.clone(),
            #[cfg(feature = "enterprise")]
            causal_turn_provided,
        })
    };

    let model = parsed
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(|m| m.as_str())
        .map(str::to_owned);
    // Cache-share guard (hc25): an open model may only leave for a provider
    // with a listed cache discount when the policy says "refuse".
    if let Some(open_model) = model
        .clone()
        .or_else(|| super::usage::gemini_model_from_path(parts.uri.path()))
    {
        let (provider, is_local) =
            prepare::serving_identity(&parts, provider_label, upstream_base, route.as_ref());
        if let Some(code) = super::cache_share::open_model_refusal(&provider, &open_model, is_local)
        {
            let refusal = admitted::GatewayRefusal::withheld(code);
            tracing::warn!(
                "lean-ctx proxy: {} ({provider}/{open_model})",
                refusal.message()
            );
            return Ok(admission::refused(
                &refusal,
                provider_label,
                caller_bytes,
                &trace_id,
            ));
        }
    }
    let cache_prompt_hash = super::ocla_cache_bridge::prompt_hash(&body_bytes);
    if let (Some(cache), Some(model)) = (&state.ocla_cache, model.clone())
        && let Some(cached) = cache.try_cache_hit(&model, &cache_prompt_hash, 0.0, 0)
    {
        let response = Response::builder()
            .status(cached.status)
            .body(Body::from(cached.body))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let introspect = parsed.as_ref().map(|parsed| {
            let provider = match provider_label {
                "Anthropic" | "Bedrock" => super::introspect::Provider::Anthropic,
                "OpenAI" | "ChatGPT" => super::introspect::Provider::OpenAi,
                _ => super::introspect::Provider::Gemini,
            };
            (parsed.clone(), provider)
        });
        let prepared = ProxyPrepared {
            state,
            extra_stream_types: extra_stream_types
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            usage_provider: super::usage::Provider::from_label(provider_label),
            url_model: None,
            cohort,
            wire: None,
            xlat: route.as_ref().is_some_and(|decision| decision.xlat),
            model: Some(model),
            cache_prompt_hash,
            cache_alignment_score,
            headroom_compatible,
            determinism_audit,
            determinism_proof,
            pipeline_report,
            tokens_pruned: tokens_saved as usize,
            original_tokens: original_size / 4,
            task_class: pre_optimize_result.as_ref().map_or_else(
                || {
                    intent_classification.as_ref().map_or_else(
                        || "unknown".to_owned(),
                        |classification| classification._decision.intent.clone(),
                    )
                },
                |result| result.task_class.clone(),
            ),
            content_dedup_tokens_saved,
            original_size,
            compressed_size,
            compression_candidate,
            tokens_saved,
            route,
            stats_label,
            introspect,
            prefix_replay: None,
            upstream_send_succeeded: false,
            egress_unobserved: false,
            sealed_recorder: None,
            upstream_started: None,
            context_ir,
            terminal: Some(ProxyTerminalKind::CacheHit),
            kept_whole,
        };
        return Ok(PreparedProxyRequest::Terminal(Box::new(
            ProxyPrimitive::Cache { response, prepared },
        )));
    }

    // Cross-shape route (enterprise#16): the body now speaks OpenAI Chat
    // Completions — address the matching endpoint instead of the caller's
    // `/v1/messages` path, and scan the response with the OpenAI parser.
    let xlat = route.as_ref().is_some_and(|r| r.xlat);
    let upstream_url = if xlat {
        format!("{upstream_base}/v1/chat/completions")
    } else {
        crate::codec::build_upstream_url(&parts, upstream_base, default_path)
    };

    // G5/G6: final egress control, on exactly the body that leaves — after
    // compression, in-band recovery, prefix replay, routing, translation and
    // every cache-safety revert — and for the upstream it actually leaves for.
    let egress_agent = lineage.as_ref().map(|context| context.agent_id.clone());
    let final_admission = match admission::admit_final(
        &parts,
        prepared.body,
        parsed.as_ref(),
        admission::Leaving {
            provider: provider_label,
            upstream_base,
            route: route.as_ref(),
        },
        caller,
        untouched,
        // A stub this request issued that the decision would alter or
        // withhold: the block is sent as its original instead, admitted as
        // such, and counted (`recovery.stub_not_admissible`).
        |admitted| {
            parsed
                .as_ref()
                .and_then(|sent| issued.restore_unadmitted(sent, admitted, &mut kept_whole))
        },
    ) {
        Ok(final_admission) => final_admission,
        Err(refusal) => {
            return Ok(admission::refused(
                &refusal,
                provider_label,
                caller_bytes,
                &trace_id,
            ));
        }
    };
    let admission::FinalAdmission {
        body: request_body,
        admission: egress,
    } = final_admission;
    if egress.is_refused() {
        // The request is already refused; failure to record that refusal must
        // never turn it into a forwarded request.
        let refusal = admitted::record_refusal(egress, original_size, egress_agent).await;
        return Ok(admission::refused(
            &refusal,
            provider_label,
            caller_bytes,
            &trace_id,
        ));
    }

    let request_body =
        super::bedrock::finalize_request(&mut parts, request_body, body_limit, &upstream_url)?;
    // The receipt binds these exact bytes, this URL and the head they are
    // sent with; dispatch, its retry and every observation can only use what
    // is bound here. It also states, by code and count, the blocks that
    // stayed whole under protection.
    let egress = egress.note_kept_whole(&kept_whole);
    let forwarded_body = match AdmittedBody::bind(
        egress,
        request_body,
        upstream_base,
        &upstream_url,
        transport::forwarded_head(&parts, preserve_content_encoding),
        original_size,
        egress_agent,
    )
    .await
    {
        Ok(forwarded_body) => forwarded_body,
        Err(refusal) => {
            return Ok(admission::refused(
                &refusal,
                provider_label,
                caller_bytes,
                &trace_id,
            ));
        }
    };

    // Every mode records what this request forwards, for the determinism
    // guard of the next turn; only `ProxyMode::Cache` keeps the bytes (and
    // messages) that prefix replay needs.
    let prefix_replay = parsed.as_ref().and_then(|pre| {
        let msgs = pre.get("messages").and_then(|m| m.as_array())?;
        let conv_id = super::prefix_replay::request_conversation_id(pre)?;
        let sent = super::prefix_replay::SentPrefix {
            client: original_messages
                .as_deref()
                .map(super::determinism_guard::message_hashes)
                .unwrap_or_default(),
            forwarded: super::determinism_guard::message_hashes(
                &super::determinism_guard::cache_relevant_messages(pre),
            ),
        };
        let replay = matches!(
            lean_ctx::core::config::Config::load()
                .proxy
                .resolved_proxy_mode(),
            lean_ctx::core::config::ProxyMode::Cache
        );
        Some(if replay {
            (
                conv_id,
                forwarded_body.bytes().to_vec(),
                msgs.clone(),
                msgs.len(),
                sent,
            )
        } else {
            (conv_id, Vec::new(), Vec::new(), 0, sent)
        })
    });

    // Enterprise Suite: inject x-leanctx-* metadata headers before dispatch.
    {
        let enterprise_cfg = lean_ctx::core::config::Config::load().enterprise.clone();
        if enterprise_cfg.should_inject_headers() {
            let agent_id = lineage.as_ref().map(|l| l.agent_id.clone());
            let session_id = lineage.as_ref().map(|l| l.session_id.clone());
            let task_class = intent_classification
                .as_ref()
                .map(|ic| ic._decision.intent.clone());
            let meta = enterprise_headers::RuntimeMetadata {
                original_tokens: original_size / 4,
                compressed_tokens: compressed_size / 4,
                agent_id,
                session_id,
                task_class,
            };
            enterprise_headers::inject(&mut parts, &enterprise_cfg, &meta);
        }
    }
    // Measured usage: read the real model + billed tokens from the response.
    // Gemini puts the model in the URL path, not the request/response body.
    // Translated requests get OpenAI-shape responses regardless of the label.
    let usage_provider = if xlat {
        super::usage::Provider::OpenAi
    } else {
        super::usage::Provider::from_label(provider_label)
    };
    let url_model = if usage_provider == super::usage::Provider::Gemini {
        super::usage::gemini_model_from_path(parts.uri.path())
    } else {
        None
    };

    // Gateway context (enterprise#11/#17/#18): identity tags from the auth
    // guard + wire savings + baseline inputs, stamped onto the usage record.
    // A routed request is attributed to the provider actually serving it, and
    // carries the originally requested model as routed_from (enterprise#13).
    let mut wire = prepare::wire_context(
        &parts,
        provider_label,
        upstream_base,
        tokens_saved,
        original_size,
        lineage,
    );
    // The project the agent works in, from the folder it named in the request.
    wire.project_key = parsed
        .as_ref()
        .and_then(super::project_attribution::project_key);
    if let Some(route) = &route {
        wire.routed_from = Some(route.routed_from.clone());
        if let Some(id) = &route.provider_id {
            wire.provider.clone_from(id);
        }
        // Registry route targets carry their own local-inference flag
        // (shadow-rate billing); built-in targets keep the URL heuristic.
        if let Some(local) = route.local {
            wire.is_local = local;
        }
    }
    let wire = Some(wire);
    let introspect = parsed.as_ref().map(|parsed| {
        let provider = match provider_label {
            "Anthropic" | "Bedrock" => super::introspect::Provider::Anthropic,
            "OpenAI" | "ChatGPT" => super::introspect::Provider::OpenAi,
            _ => super::introspect::Provider::Gemini,
        };
        (parsed.clone(), provider)
    });
    let (tokens_pruned, original_tokens, task_class) = pre_optimize_result.as_ref().map_or_else(
        || {
            let task_class = intent_classification
                .as_ref()
                .map_or("unknown", |classification| {
                    classification._decision.intent.as_str()
                });
            (
                tokens_saved as usize,
                original_size / 4,
                task_class.to_owned(),
            )
        },
        |result| {
            (
                result.tokens_pruned,
                result.original_token_estimate,
                result.task_class.clone(),
            )
        },
    );
    let upstream_base = upstream_base.to_owned();
    let prepared = ProxyPrepared {
        state,
        extra_stream_types: extra_stream_types
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        usage_provider,
        url_model,
        cohort,
        wire,
        xlat,
        model,
        cache_prompt_hash,
        cache_alignment_score,
        headroom_compatible,
        determinism_audit,
        determinism_proof,
        pipeline_report,
        tokens_pruned,
        original_tokens,
        task_class,
        content_dedup_tokens_saved,
        original_size,
        compressed_size,
        compression_candidate,
        tokens_saved,
        route,
        stats_label,
        introspect,
        prefix_replay,
        upstream_send_succeeded: false,
        egress_unobserved: false,
        sealed_recorder: Some(forwarded_body.sealed_recorder()),
        upstream_started: None,
        context_ir,
        terminal: None,
        kept_whole,
    };
    Ok(PreparedProxyRequest::Upstream(Box::new(ProxyOutbound {
        parts,
        upstream_base,
        forwarded_body,
        prepared,
    })))
}

/// One synchronous pass of a request that may shorten blocks, observed for
/// the two things later stages need: the blocks it left whole under
/// protection (merged into `kept`) and the recovery stubs it handed to the
/// model (`handles`, carried from one pass of the request into the next —
/// the passes are separated by awaits and may run on different threads).
fn observed_pass<T>(
    kept: &mut super::compress::KeptWhole,
    handles: &mut super::sticky_tools::HandleUse,
    issued: &mut super::compress::gate::Issued,
    pass: impl FnOnce() -> T,
) -> T {
    let so_far = std::mem::take(handles);
    let ((result, left_whole), known) = super::sticky_tools::within(so_far, || {
        super::compress::gate::collecting(issued, || {
            super::compress::observing(super::compress::Reader::Model, pass)
        })
    });
    kept.merge(left_whole);
    *handles = known;
    result
}

fn apply_response_headers(response: &mut Response, prepared: &ProxyPrepared) {
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&prepared.tokens_pruned.to_string()) {
        headers.insert("x-leanctx-tokens-pruned", value);
    }
    if let Ok(value) = HeaderValue::from_str(&prepared.content_dedup_tokens_saved.to_string()) {
        headers.insert("x-leanctx-dedup-savings", value);
    }
    if let Ok(value) = HeaderValue::from_str(&prepared.task_class) {
        headers.insert("x-leanctx-task-class", value);
    }
    if let Ok(value) = HeaderValue::from_str(&prepared.cache_alignment_score.to_string()) {
        headers.insert("x-leanctx-cache-alignment", value);
    }
    if let Some(report) = prepared.pipeline_report.as_ref() {
        report.apply_response_headers(headers);
    }
    // On a request that WAS forwarded: the distinct codes of why blocks
    // stayed whole under protection (`recovery.*`). Without the refusal
    // header beside it, this header is a statement, not a refusal.
    if let Some(codes) = prepared.kept_whole.codes()
        && let Ok(value) = HeaderValue::from_str(&codes)
    {
        headers.insert(admitted::REASON_CODES_HEADER, value);
    }
    if prepared.egress_unobserved {
        headers.insert(
            transport::EGRESS_EVIDENCE_HEADER,
            HeaderValue::from_static(transport::OBSERVATION_UNAVAILABLE),
        );
    }
    super::determinism_guard::apply_response_headers(response, &prepared.determinism_proof);
    trace_id::inject_trace_id(response, &prepared.determinism_proof.request_id);
}
