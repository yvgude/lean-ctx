// SPDX-License-Identifier: Apache-2.0

pub(super) fn record_shell_error_category(
    outcome: Option<&crate::server::tool_trait::ShellOutcome>,
    output: &str,
) {
    if let Some(category) = shell_error_category(outcome, output) {
        if let Some(crate::server::tool_trait::ShellOutcome::Background(background)) = outcome {
            if let Err(error) = crate::server::background_shell::record_error_telemetry_once(
                &background.job_id,
                category,
            ) {
                tracing::debug!(%error, "error telemetry aggregation failed");
            }
        } else {
            record_error_category(category);
        }
    }
}

pub(super) fn shell_error_category(
    outcome: Option<&crate::server::tool_trait::ShellOutcome>,
    output: &str,
) -> Option<lean_ctx::core::telemetry_v2::ErrorCategory> {
    use crate::server::tool_trait::ShellOutcome;
    use lean_ctx::core::telemetry_v2::ErrorCategory;

    let outcome =
        outcome.filter(|outcome| super::super::outcome::is_shell_error(outcome, output))?;
    match outcome {
        ShellOutcome::Blocked => Some(ErrorCategory::Authorization),
        ShellOutcome::Exit(124) => Some(ErrorCategory::Timeout),
        ShellOutcome::Background(background) if background.exit_code == Some(124) => {
            Some(ErrorCategory::Timeout)
        }
        ShellOutcome::Exit(_) | ShellOutcome::Background(_) => Some(ErrorCategory::Command),
        ShellOutcome::BackgroundLookupError(_) => None,
    }
}

pub(super) fn record_error_category(category: lean_ctx::core::telemetry_v2::ErrorCategory) {
    if let Err(error) = lean_ctx::core::telemetry_aggregate::record_error_category(category) {
        tracing::debug!(%error, "error telemetry aggregation failed");
    }
}

/// Failure of a finished result, or `None` when it succeeded. The class sees
/// the reason and the text; the template comes from the text the tool wrote.
pub(in crate::server) fn result_failure(
    result: &rmcp::model::CallToolResult,
    reason: &str,
) -> Option<lean_ctx::core::telemetry_failure::Failure> {
    (result.is_error == Some(true)).then(|| {
        let text: Vec<&str> = result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
            .collect();
        let text = text.join("\n");
        lean_ctx::core::telemetry_failure::Failure {
            kind: lean_ctx::core::telemetry_failure::classify(&format!("{reason} {text}")),
            template: lean_ctx::core::failure_template::message_template(
                if text.trim().is_empty() {
                    reason
                } else {
                    &text
                },
            ),
        }
    })
}

/// Failure of a protocol error that ended the call. A failure the tool
/// reported as outside LeanCTX keeps that class (`unavailable`, `timeout`)
/// instead of reading as the caller's bad input.
pub(in crate::server) fn error_failure(
    error: &rmcp::model::ErrorData,
) -> lean_ctx::core::telemetry_failure::Failure {
    use crate::server::tool_trait::UpstreamFailure;
    use lean_ctx::core::telemetry_failure::FailureKind;

    let mut failure = lean_ctx::core::telemetry_failure::Failure::from_message(&error.message);
    match UpstreamFailure::of(error) {
        Some(UpstreamFailure::Network) => failure.kind = FailureKind::Unavailable,
        Some(UpstreamFailure::Timeout) => failure.kind = FailureKind::Timeout,
        None if error.code == rmcp::model::ErrorCode::INVALID_PARAMS => {
            failure.kind = FailureKind::InvalidInput;
        }
        None => {}
    }
    failure
}

/// Category of an operation a tool ran and refused (`TOOL_EXECUTION_ERROR`),
/// from the failure class of its message. A refusal of the request (stale
/// edit, bad argument, missing file, size limit, jail or policy) is the
/// caller's input being rejected, not a LeanCTX fault; a timeout keeps its
/// own category; only an unexplained failure or a missing dependency stays
/// `Internal`.
pub(super) fn tool_execution_error_category(
    kind: lean_ctx::core::telemetry_failure::FailureKind,
) -> lean_ctx::core::telemetry_v2::ErrorCategory {
    use lean_ctx::core::telemetry_failure::FailureKind;
    use lean_ctx::core::telemetry_v2::ErrorCategory;

    match kind {
        FailureKind::Conflict
        | FailureKind::InvalidInput
        | FailureKind::NotFound
        | FailureKind::Permission
        | FailureKind::PolicyBlocked
        | FailureKind::TooLarge => ErrorCategory::Validation,
        FailureKind::Timeout => ErrorCategory::Timeout,
        FailureKind::Unavailable | FailureKind::Other => ErrorCategory::Internal,
    }
}

/// Category of a protocol error. A failure the tool reported as outside
/// LeanCTX (a remote server's status, a dropped connection, a timeout) is
/// `Network` or `Timeout`, so Ops does not read it as a rejected request
/// (`Validation`) or a LeanCTX fault (`Internal`).
pub(super) fn mcp_error_category(
    error: &rmcp::model::ErrorData,
) -> lean_ctx::core::telemetry_v2::ErrorCategory {
    use crate::server::tool_trait::UpstreamFailure;
    use lean_ctx::core::telemetry_v2::ErrorCategory;

    match UpstreamFailure::of(error) {
        Some(UpstreamFailure::Network) => ErrorCategory::Network,
        Some(UpstreamFailure::Timeout) => ErrorCategory::Timeout,
        None if error.code == rmcp::model::ErrorCode::INVALID_PARAMS => ErrorCategory::Validation,
        None => ErrorCategory::Internal,
    }
}
