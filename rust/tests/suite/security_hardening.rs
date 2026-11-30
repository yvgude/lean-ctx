//! Security hardening tests — validates all Critical and High fixes from the
//! bank-readiness audit (2026-05-08).

/// Reads the full `LeanCtxServer` dispatch source across its split submodules
/// so that the security-invariant checks below stay robust to internal module
/// structure.  After D8/E1 splits, `call_tool.rs` delegates to submodules in
/// `call_tool/` and `team/mod.rs` delegates to `team/request_pipeline.rs`.
fn server_dispatch_src() -> String {
    [
        include_str!("../../crates/lean-ctx-server/src/server/mod.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/call_tool.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/call_tool/pipeline.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/call_tool/guarded.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/call_tool/outcome.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/call_tool/policy.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/server_handler.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/post_process.rs"),
        include_str!("../../crates/lean-ctx-server/src/server/post_dispatch.rs"),
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// C1 — Dashboard: API auth is never bypassed
// ---------------------------------------------------------------------------
#[test]
fn dashboard_api_auth_never_bypassed_for_loopback() {
    let src = include_str!("../../crates/lean-ctx/src/dashboard/mod.rs");
    assert!(
        !src.contains("if requires_auth && !has_header_auth && !is_loopback"),
        "C1: API auth must NOT be bypassed for loopback — only HTML token injection is allowed"
    );
    assert!(
        src.contains("if requires_auth && !has_header_auth"),
        "C1: API auth gate must remain unconditional (no loopback exception)"
    );
}

#[test]
fn dashboard_check_auth_uses_constant_time_eq() {
    let src = include_str!("../../crates/lean-ctx/src/dashboard/mod.rs");
    assert!(
        src.contains("constant_time_eq(token.trim().as_bytes(), expected_token.as_bytes())"),
        "C1: check_auth must use constant_time_eq, not plain =="
    );
}

#[test]
fn dashboard_probe_sends_bearer_token() {
    // The probe lives in dashboard/launch.rs since 3.12; `dashboard_responding`
    // hands it the saved token.
    let src = include_str!("../../crates/lean-ctx/src/dashboard/mod.rs");
    assert!(
        src.contains("launch::probe(host, port, load_saved_token().as_deref())"),
        "C1: dashboard_responding must probe with the saved token"
    );
    let probe = include_str!("../../crates/lean-ctx/src/dashboard/launch.rs");
    assert!(
        probe.contains("Authorization: Bearer {t}"),
        "C1: dashboard_responding probe must send saved Bearer token"
    );
}

#[test]
fn dashboard_metrics_requires_auth() {
    let src = include_str!("../../crates/lean-ctx/src/dashboard/mod.rs");
    assert!(
        src.contains(r#"path == "/metrics""#),
        "C1: /metrics must be in the requires_auth path"
    );
}

// ---------------------------------------------------------------------------
#[test]
fn lineage_filters_by_workspace() {
    let src = include_str!("../../src/core/context_os/context_bus.rs");

    let lineage_fn = src.find("fn lineage(").expect("lineage fn missing");
    let lineage_sig = &src[lineage_fn..lineage_fn + 200];
    assert!(
        lineage_sig.contains("workspace_id: &str"),
        "C2: lineage() must take workspace_id parameter"
    );

    let lineage_body = &src[lineage_fn..lineage_fn + 800];
    assert!(
        lineage_body.contains("AND workspace_id = ?2"),
        "C2: lineage SQL must filter by workspace_id"
    );
}

// ---------------------------------------------------------------------------
// H1 — Shell CWD jail enforcement
// ---------------------------------------------------------------------------
#[test]
fn effective_cwd_calls_jail() {
    let src = include_str!("../../src/core/session/state.rs");

    // `effective_cwd` must not bypass the jail: it delegates to the checked
    // variant, which is the single enforcement point (#629/#633 refactor).
    let ecwd_fn = src
        .find("fn effective_cwd(")
        .expect("effective_cwd missing");
    let ecwd_body = &src[ecwd_fn..ecwd_fn + 500];
    assert!(
        ecwd_body.contains("effective_cwd_checked("),
        "H1: effective_cwd must delegate to effective_cwd_checked"
    );

    // The checked variant enforces the project-root jail for an explicit cwd.
    let checked_fn = src
        .find("fn effective_cwd_checked(")
        .expect("effective_cwd_checked missing");
    let checked_body = &src[checked_fn..checked_fn + 500];
    assert!(
        checked_body.contains("jail_cwd(cwd, root)"),
        "H1: effective_cwd_checked must call jail_cwd for explicit cwd"
    );
}

/// #2262: ctx_shell must not store a directory on the shared session — not
/// the `cwd` argument and not a `cd` inside the command. Subagents share one
/// MCP connection, so a stored directory let one agent redirect another.
#[test]
fn ctx_shell_does_not_move_the_session_cwd() {
    let shell = include_str!("../../crates/lean-ctx-server/src/tools/registered/ctx_shell.rs");
    assert!(
        !shell.contains("shell_cwd ="),
        "#2262: ctx_shell must not assign session.shell_cwd"
    );
    let state = include_str!("../../src/core/session/state.rs");
    for setter in ["fn update_shell_cwd(", "fn note_explicit_cwd("] {
        assert!(
            !state.contains(setter),
            "#2262: {setter} would let one call move every agent's cwd"
        );
    }
}

/// #1811: the write-doctrine guard decides where a *relative* redirect target
/// lands, so it has to be told the directory the command really runs in. The
/// `cwd` argument is not that directory — `effective_cwd_checked` replaces a
/// jail-rejected one with the project root. Handing the raw argument to the
/// guard would let a caller name an out-of-project scratch dir, have the guard
/// approve `> probe.txt` against it, and then have the command run in the
/// project root and write there. Pin that the guard is fed the resolved value.
#[test]
fn shell_write_guard_is_given_the_resolved_cwd_not_the_raw_argument() {
    let src = include_str!("../../crates/lean-ctx-server/src/tools/registered/ctx_shell.rs");

    let call = src
        .find("validate_command_in_cwd(")
        .expect("the write-doctrine guard call is missing");
    let call_body = &src[call..call + 300];
    assert!(
        call_body.contains("resolved_cwd"),
        "H1/#1811: the guard must receive the resolved run directory, got: {call_body}"
    );
    assert!(
        !call_body.contains("get_str(args, \"cwd\")"),
        "H1/#1811: the guard must not judge the raw `cwd` argument, got: {call_body}"
    );

    // The resolution itself must go through the jail-aware session helper —
    // a second, hand-rolled placement here would drift from the one the
    // executed command uses, which is the whole defect.
    let resolve = src
        .find("let resolved_cwd = ")
        .expect("the single cwd resolution is missing");
    let resolve_body = &src[resolve..resolve + 600];
    assert!(
        resolve_body.contains("resolve_effective_cwd("),
        "H1/#1811: the run directory must come from resolve_effective_cwd"
    );
}

/// #1811: the `shell` alias delegates to `ctx_shell`, which owns the
/// write-doctrine check together with the resolved run directory. A second
/// copy here would judge the raw `cwd` argument and refuse writes the delegate
/// allows — the pre-#1811 behaviour, reintroduced one layer up.
#[test]
fn shell_alias_does_not_repeat_the_write_guard() {
    let src = include_str!("../../crates/lean-ctx-server/src/tools/registered/shell_alias.rs");
    assert!(
        !src.contains("validate_command_in_cwd(")
            && !src.contains("validate_command_with_write_allow_paths("),
        "H1/#1811: the alias must leave the write-doctrine check to its delegate"
    );
}

// ---------------------------------------------------------------------------
// H2 — MCP ctx_read path has secret check
// ---------------------------------------------------------------------------
#[test]
fn resolve_path_includes_secret_check() {
    let src = include_str!("../../crates/lean-ctx-server/src/tools/server_paths.rs");

    let resolve_fn = src.find("fn resolve_path(").expect("resolve_path missing");
    let resolve_body = &src[resolve_fn..];
    let end = resolve_body
        .find("fn resolve_path_or_passthrough")
        .unwrap_or(resolve_body.len());
    let resolve_body = &resolve_body[..end];
    assert!(
        resolve_body.contains("check_secret_path_for_tool"),
        "H2: resolve_path must call check_secret_path_for_tool"
    );
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// H4 — JSON-RPC batch scope bypass prevention
// ---------------------------------------------------------------------------
// Moved to lean-ctx-enterprise: team auth logic is proprietary (ADR-023).
// The H4 invariant is enforced by the enterprise test suite.

// ---------------------------------------------------------------------------
// H5 — npm postinstall SHA256 verification
// ---------------------------------------------------------------------------
#[test]
fn postinstall_has_sha256_verification() {
    let src = include_str!("../../../packages/lean-ctx-bin/postinstall.js");

    assert!(
        src.contains("createHash(\"sha256\")") || src.contains("createHash('sha256')"),
        "H5: postinstall.js must compute SHA256 hash"
    );
    assert!(
        src.contains("SHA256SUMS"),
        "H5: postinstall.js must download SHA256SUMS for verification"
    );
    assert!(
        src.contains("SHA256 mismatch"),
        "H5: postinstall.js must abort on hash mismatch"
    );
}

// ---------------------------------------------------------------------------
// H6 — Pipeline archive redaction
// ---------------------------------------------------------------------------
#[test]
fn pipeline_archive_uses_redacted_output() {
    let src = crate::suite::security_hardening::server_dispatch_src();

    assert!(
        src.contains("redact_text_if_enabled"),
        "H6: shell archive must use redact_text_if_enabled before storing"
    );
}

// ---------------------------------------------------------------------------
// M2 — ReDoS guard in ctx_search
// ---------------------------------------------------------------------------
#[test]
fn ctx_search_has_pattern_length_limit() {
    let src = include_str!("../../crates/lean-ctx-server/src/tools/ctx_search/implementation.rs");

    assert!(
        src.contains("MAX_PATTERN_LEN"),
        "M2: ctx_search must limit pattern length"
    );
    assert!(
        src.contains(".size_limit("),
        "M2: ctx_search must set regex size_limit"
    );
    assert!(
        src.contains("RegexBuilder::new("),
        "M2: ctx_search must use RegexBuilder (not Regex::new) for size limits"
    );
}

// ---------------------------------------------------------------------------
// M3 — MCP stdio max_length
// ---------------------------------------------------------------------------
#[test]
fn mcp_stdio_has_bounded_max_length() {
    let src = include_str!("../../crates/lean-ctx-engine-ext/src/mcp_stdio.rs");

    assert!(
        !src.contains("max_length: usize::MAX"),
        "M3: MCP stdio must NOT use usize::MAX for max_length"
    );
    assert!(
        src.contains("32 * 1024 * 1024"),
        "M3: MCP stdio max_length must be 32 MiB"
    );
}

// ---------------------------------------------------------------------------
// M5 — UDS socket permissions (now in ipc/unix.rs)
// ---------------------------------------------------------------------------
#[test]
fn uds_socket_sets_permissions() {
    let src = include_str!("../../src/ipc/unix.rs");

    assert!(
        src.contains("PermissionsExt"),
        "M5: ipc/unix.rs must import PermissionsExt"
    );
    assert!(
        src.contains("0o600"),
        "M5: ipc/unix.rs must set socket permissions to 0o600"
    );
}

// ---------------------------------------------------------------------------
// L1 — Error responses sanitized
// ---------------------------------------------------------------------------
#[test]
fn http_server_sanitizes_error_responses() {
    let src = include_str!("../../crates/lean-ctx/src/http_server/mod.rs");

    let v1_fn = src.find("v1_tool_call").expect("v1_tool_call missing");
    let v1_body = &src[v1_fn..v1_fn + 600];
    assert!(
        !v1_body.contains("e.to_string()"),
        "L1: v1_tool_call must not return internal error details"
    );
}

// ---------------------------------------------------------------------------
// CSP nonce injection for ALL inline scripts
// ---------------------------------------------------------------------------
#[test]
fn csp_nonce_covers_all_inline_scripts() {
    let src = include_str!("../../crates/lean-ctx/src/dashboard/mod.rs");
    assert!(
        src.contains("add_nonce_to_inline_scripts"),
        "dashboard must use add_nonce_to_inline_scripts for all inline scripts"
    );
    assert!(
        !src.contains(r"<script>window.__LEAN_CTX_TOKEN__")
            || src.contains("add_nonce_to_inline_scripts"),
        "token script nonce must go through add_nonce_to_inline_scripts, not ad-hoc replace"
    );
}

#[test]
fn add_nonce_skips_external_scripts() {
    let html = r#"<script src="foo.js"></script><script>inline()</script><script type="module">boot()</script>"#;
    let nonce = ["abc", "123"].concat();
    let result = lean_ctx_cli::dashboard::add_nonce_to_inline_scripts(html, &nonce);
    assert!(
        result.contains(r#"<script src="foo.js">"#),
        "external script must NOT get nonce: {result}"
    );
    assert!(
        result.contains(&format!(r#"<script nonce="{nonce}">inline()"#)),
        "inline script must get nonce: {result}"
    );
    assert!(
        result.contains(&format!(r#"<script nonce="{nonce}" type="module">boot()"#)),
        "inline module must get nonce: {result}"
    );
}

// ---------------------------------------------------------------------------
// raw=true bypasses ALL post-processing in call_tool
// ---------------------------------------------------------------------------
#[test]
fn raw_shell_skips_all_postprocessing() {
    let src = crate::suite::security_hardening::server_dispatch_src().replace("\r\n", "\n");
    assert!(
        src.contains("let is_raw_shell = explicit_verbatim_shell")
            && src.contains("name == \"ctx_shell\""),
        "call_tool must compute is_raw_shell from explicit and implicit verbatim modes"
    );
    // #1432/#1540: raw=true no longer bypasses archive/firewall — only the
    // LEAN_CTX_MINIMAL escape hatch does. The gate moved from the pipeline's
    // `minimal` parameter (which the default config set to true, silently
    // killing the safety net) to the explicit env escape hatch.
    assert!(
        src.contains(
            "let archive_hint = if lean_ctx::core::config::Config::minimal_escape_hatch() {"
        ),
        "archive_hint bypass must be gated on the LEAN_CTX_MINIMAL escape hatch only (not raw shell, not config minimal_overhead)"
    );
    assert!(
        src.contains("is_raw_shell")
            && src.contains("result_text.len() != pre_terse_len && output_tokens > 0")
            && src.contains("skip_terse"),
        "skip_terse must include is_raw_shell; post-terse stats must guard on terse delta"
    );
    // The verify_output guard may AND extra predicates after !is_raw_shell
    // (e.g. !firewalled, verify_footer()), so accept both the bare guard and
    // the extended form rather than pinning a brittle exact literal.
    assert!(
        (src.contains("if !is_raw_shell {") || src.contains("if !is_raw_shell &&"))
            && src.contains("verify_output"),
        "output verification must be skipped for raw shell"
    );
    assert!(
        src.contains("!is_raw_shell && name == \"ctx_shell\""),
        "shell_efficiency_hint must be skipped for raw shell"
    );
}
