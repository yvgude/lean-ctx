// SPDX-License-Identifier: Apache-2.0
//! Cloud `security.allowed_models` at the proxy's exits.
//!
//! The rule itself is read by
//! [`lean_ctx::core::policy::cloud_agents::model_refusal`]; this module only
//! says which models a request asks for: the body's `model` (and `models`, a
//! provider's list of fallbacks, and each request of an Anthropic batch), the
//! URL path (Gemini, Bedrock, Azure deployments) and the model override
//! header. All of them must be allowed.
//! It is the name the request sends: what an upstream serves under that name
//! is not visible here.

use axum::http::{Method, request::Parts};
use lean_ctx::core::policy::cloud_agents;
use serde_json::Value;

use super::provider_policy_refusal;
use crate::admitted::GatewayRefusal;
use crate::outbound_model_policy::MODEL_NOT_ALLOWED;

/// `path` as the upstream reads it; `None` for a malformed escape.
fn percent_decoded(path: &str) -> Option<String> {
    let mut bytes = path.bytes();
    let mut out = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// A relayed request header that names the model to serve.
const MODEL_OVERRIDE_HEADER: &str = "x-grok-model-override";

/// The model a call names in its path: Bedrock `/model/{model}/{operation}`,
/// Gemini `…/models/{model}:{action}` (also `tunedModels/{model}:{action}`). A path that cannot be decoded, or
/// that the HTTP client would rewrite (`..`), names the empty model, which
/// only an entry `*` admits.
fn path_model(path: &str) -> Option<String> {
    let Some(path) = percent_decoded(path)
        .filter(|path| !path.split(['/', '\\']).any(|s| s == "." || s == ".."))
    else {
        return Some(String::new());
    };
    if let Some((model, _operation)) = path
        .split_once("/model/")
        .and_then(|(_, rest)| rest.rsplit_once('/'))
    {
        return Some(model.to_owned());
    }
    let call = path
        .split_once("/models/")
        .map_or_else(|| path.rsplit('/').next().unwrap_or_default(), |(_, c)| c);
    call.rsplit_once(':')
        .map(|(model, _action)| model.to_owned())
}

/// The deployments a path selects (`…/deployments/{name}/…`, Azure). Azure
/// reads its paths without regard to case.
fn path_deployments(path: &str) -> Vec<String> {
    let path = percent_decoded(path).unwrap_or_default();
    let segments: Vec<&str> = path.split('/').collect();
    segments
        .windows(3)
        .filter(|w| w[0].eq_ignore_ascii_case("deployments"))
        .map(|w| w[1].to_owned())
        .collect()
}

/// Every model a request body names: at its top level and in the `params` of
/// each batched request. An entry that is no text counts as the empty model,
/// so it is never skipped silently.
fn body_models(body: &Value) -> Vec<&str> {
    let fallbacks = body.get("models").and_then(Value::as_array);
    let batch = body.get("requests").and_then(Value::as_array);
    body.get("model")
        .into_iter()
        .chain(fallbacks.into_iter().flatten())
        .chain(
            batch
                .into_iter()
                .flatten()
                .filter_map(|request| request.get("params"))
                .map(|params| params.get("model").unwrap_or(&Value::Null)),
        )
        .map(|model| model.as_str().unwrap_or_default())
        .collect()
}

/// No model at all is an unreadable model. A rule that admits even the empty
/// model (every group allows `*`) restricts nothing, so it passes that too.
fn refusal_of(models: &[&str]) -> Option<(GatewayRefusal, String)> {
    let mut verdict = cloud_agents::model_refusal(models);
    if models.is_empty()
        && matches!(verdict, Ok(Some(_)))
        && matches!(cloud_agents::model_refusal(&[""]), Ok(None))
    {
        verdict = Ok(None);
    }
    match verdict {
        Ok(None) => None,
        Ok(Some(reason)) => Some((GatewayRefusal::withheld(MODEL_NOT_ALLOWED), reason)),
        // The same untrusted policy the provider rule refuses on.
        Err(reason) => provider_policy_refusal(Err(reason)),
    }
}

/// The refusal of a request on the shared forward path, on the body that is
/// about to leave (after routing and every revert). A call whose model cannot
/// be read is refused while the rule is set. Requests that carry nothing for
/// a model (reading or deleting a stored response, cancelling one) pass.
pub(super) fn refusal(
    parts: &Parts,
    parsed: Option<&Value>,
    body: &[u8],
) -> Option<(GatewayRefusal, String)> {
    let path = parts.uri.path();
    let mut from_path = path_deployments(path);
    from_path.extend(path_model(path));
    let mut models: Vec<&str> = from_path.iter().map(String::as_str).collect();
    models.extend(parsed.map(body_models).unwrap_or_default());
    let reads = matches!(
        parts.method,
        Method::GET | Method::HEAD | Method::DELETE | Method::OPTIONS
    );
    if body.is_empty() && (reads || models.is_empty()) {
        return None;
    }
    let overrides: Vec<&str> = parts
        .headers
        .get_all(MODEL_OVERRIDE_HEADER)
        .iter()
        .map(|value| value.to_str().unwrap_or_default())
        .collect();
    refusal_of(&models)
        // The path does not vouch for a body that cannot be read.
        .or_else(|| (!body.is_empty() && parsed.is_none()).then(|| refusal_of(&[]))?)
        .or_else(|| (!overrides.is_empty()).then(|| refusal_of(&overrides))?)
}

/// The provider and model rules for a turn that does not take the shared
/// forward path (the Responses WebSocket).
pub(crate) fn turn_refusal(upstream_base: &str, turn: &Value) -> Option<GatewayRefusal> {
    let (refusal, reason) = provider_policy_refusal(cloud_agents::provider_refusal(upstream_base))
        .or_else(|| refusal_of(&body_models(turn)))?;
    tracing::warn!("lean-ctx proxy: {} ({reason})", refusal.message());
    Some(refusal)
}

/// [`turn_refusal`] for ChatGPT backend traffic, which is mostly not model
/// traffic: only a JSON message that names a model is held to the rules.
pub(crate) fn passthrough_refusal(upstream_base: &str, message: &[u8]) -> Option<GatewayRefusal> {
    let message: Value = serde_json::from_slice(message).ok()?;
    message.get("model")?.as_str()?;
    turn_refusal(upstream_base, &message)
}

/// The model rule for a ChatGPT backend body that cannot be decoded: nobody can
/// say whether it names a model, so it is refused while the rule is set.
pub(crate) fn undecodable_refusal() -> Option<GatewayRefusal> {
    let (refusal, reason) = refusal_of(&[])?;
    tracing::warn!("lean-ctx proxy: {} ({reason})", refusal.message());
    Some(refusal)
}

/// A Cloud floor with these `security` members in the isolated data dir.
#[cfg(test)]
pub(crate) fn install_cloud_floor(data: &std::path::Path, security: &serde_json::Value) {
    use lean_ctx::core::policy::cloud_floor;
    let floor_dir = data.join("cloud").join("policy").join("effective");
    std::fs::create_dir_all(&floor_dir).unwrap();
    let floor = serde_json::json!({
        "schema": cloud_floor::FLOOR_SCHEMA, "version": 3,
        "digest": format!("sha256:{}", "a".repeat(64)),
        "not_after": "2099-01-01T00:00:00Z",
        "policy": {"effective": {
            "schema": "leanctx.cloud.policy/v1",
            "security": security, "context": {}, "sharing": {}
        }, "vaults": []}
    });
    std::fs::write(floor_dir.join(cloud_floor::FLOOR_FILE), floor.to_string()).unwrap();
    std::fs::write(
        floor_dir.join(cloud_floor::REQUIRED_FILE),
        r#"{"version":3}"#,
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_names_the_model_of_gemini_and_bedrock_calls() {
        for (path, model) in [
            (
                "/v1beta/models/gemini-3-pro:generateContent",
                Some("gemini-3-pro"),
            ),
            // An escaped separator must not hide the model from the rule.
            (
                "/v1beta/models/gemini-3-pro%3AgenerateContent",
                Some("gemini-3-pro"),
            ),
            ("/v1beta/tunedModels/mine:generateContent", Some("mine")),
            (
                "/model/anthropic.claude-v2%3A1/invoke",
                Some("anthropic.claude-v2:1"),
            ),
            (
                "/model/arn:aws:bedrock:eu:1:x/y/invoke",
                Some("arn:aws:bedrock:eu:1:x/y"),
            ),
            ("/v1beta/models/gemini%zz:generateContent", Some("")),
            (
                "/v1beta/models/gemini:x/%2e%2e/other:generateContent",
                Some(""),
            ),
            ("/v1/messages", None),
            ("/v1/models/gpt-5", None),
        ] {
            assert_eq!(path_model(path).as_deref(), model, "{path}");
        }
        for (path, deployments) in [
            ("/openai/deployments/gpt-5/chat/completions", vec!["gpt-5"]),
            ("/openai/Deployments/gpt%2D5/embeddings", vec!["gpt-5"]),
            ("/openai/deployments/gpt-5", vec![]),
        ] {
            assert_eq!(path_deployments(path), deployments, "{path}");
        }
    }
}
