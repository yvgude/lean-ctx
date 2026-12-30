// SPDX-License-Identifier: Apache-2.0
//! Command-rewrite decision logic for the `hook rewrite` entry point.
//!
//! Extracted from `hook_handlers::mod` (#660/#966 LOC gate). Search/dir-list
//! rewriting lives in the sibling `search_rewrite` module; this one owns the
//! file-read (cat/head/tail/Get-Content) rewrites, compound-command wrapping,
//! and the `rewrite_candidate` dispatch every rewrite entry point (Cursor,
//! Codex, Copilot, the inline CLI) funnels through.

use super::powershell_rewrite::{self, PowerShellDecision, is_powershell_tool};
use super::search_rewrite::{rewrite_dir_list_command, rewrite_search_command};
use super::{
    HOOK_STDIN_TIMEOUT, RewriteSafety, build_deny_output, build_passthrough_output, dedup,
    deliver_rewrite, is_claude_pretooluse_payload, is_disabled, is_gemini_beforetool_payload,
    is_shell_tool, payload, read_stdin_with_timeout, resolve_binary, safe_commands, shell_quote,
    shell_tokenize,
};
use lean_ctx::core::debug_log::{self, Route};
use lean_ctx_ext::compound_lexer;
use lean_ctx_ext::rewrite_registry;

/// Decide the rewrite hook's stdout (a rewrite, a deny or a neutral pass-through) without
/// printing, so `handle_rewrite` can run it under the fail-open timeout (#1035).
pub(super) fn compute_rewrite() -> String {
    if is_disabled() {
        return build_passthrough_output();
    }
    // Shadow-only surface: native Shell passes through without rewrite
    if super::is_shadow_surface_active() {
        return build_passthrough_output();
    }
    let binary = resolve_binary();
    let Some(input) = read_stdin_with_timeout(HOOK_STDIN_TIMEOUT) else {
        return build_passthrough_output();
    };
    compute_rewrite_for(&input, &binary)
}

/// [`compute_rewrite`] for one hook payload, read from stdin by the caller.
pub(super) fn compute_rewrite_for(input: &str, binary: &str) -> String {
    let binary = binary.to_string();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(input) else {
        tracing::warn!("[hook rewrite] invalid JSON payload, allowing passthrough");
        return build_passthrough_output();
    };
    // Relative paths in the command resolve in the directory the host runs
    // it in (the payload's `cwd`), not the hook's own.
    let run_cwd = v
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.is_empty())
        .map(std::path::PathBuf::from);
    let dialect = payload::resolve_tool_name(&v)
        .map_or(lean_ctx_shell_policy::Dialect::Posix, |tool| {
            powershell_rewrite::dialect_for_tool(&tool)
        });
    lean_ctx_shell_policy::with_dialect(dialect, || {
        lean_ctx_shell_policy::with_run_cwd(run_cwd, || rewrite_for_payload(&v, &binary))
    })
}

fn rewrite_for_payload(v: &serde_json::Value, binary: &str) -> String {
    let binary = binary.to_string();

    // Resolve across host shapes: Claude/Cursor send snake_case `tool_name` +
    // `tool_input`; Copilot CLI sends camelCase `toolName` + `toolArgs` (a
    // JSON-encoded string). Before #551 only the snake_case path was read.
    let Some(tool_name) = payload::resolve_tool_name(v) else {
        return build_passthrough_output();
    };

    if !is_shell_tool(&tool_name) {
        return build_passthrough_output();
    }

    let tool_args = payload::resolve_tool_args(v);
    let Some(cmd) = payload::resolve_command(v, tool_args.as_ref()) else {
        return build_passthrough_output();
    };

    // Native shell edits (`sed -i`, `>`, `tee`, `cp`/`mv`) never reach the MCP
    // server's bounce tracker: report them through the edit beacon so a
    // provisional correction of the file is cancelled as read-before-edit.
    lean_ctx::core::bounce_tracker::note_host_shell_edits(
        &cmd,
        v.get("cwd")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(""),
    );

    // #1032: Cursor fires preToolUse twice. Dedup on a PID-independent key (tool +
    // command) so the second fire replays the decision instead of re-logging.
    // The output dialect is part of the key: a replayed Cursor-shaped deny is
    // invalid for Claude Code.
    let claude = is_claude_pretooluse_payload(v);
    let gemini = is_gemini_beforetool_payload(v);
    // The exclusion verdict is part of the key, so a config change within the
    // dedup window is never answered with the decision made before it.
    let excluded = super::exclusions::user_excluded_reason(&cmd);
    let call_timeout = call_timeout_ms(tool_args.as_ref(), claude);
    let key_material = format!(
        "{tool_name}\u{0}{cmd}\u{0}{claude}\u{0}{gemini}\u{0}{}\u{0}{}",
        excluded.unwrap_or(""),
        call_timeout.unwrap_or(0)
    );
    CALL_TIMEOUT_MS.with(|t| t.set(call_timeout));
    let output = dedup::deduped("rewrite", &key_material, || {
        if let Some(reason) = excluded {
            return excluded_output(&cmd, &binary, &tool_name, reason, v);
        }
        if is_powershell_tool(&tool_name) {
            return powershell_output(&cmd, &binary, &tool_name, tool_args.as_ref(), v);
        }
        if let Some(msg) = unwrappable_allowlist_denial(&cmd, &binary) {
            debug_log::log_hook_decision(
                "rewrite",
                &tool_name,
                Route::Native,
                &cmd,
                "denied by the shell allowlist (cannot be wrapped)",
            );
            return build_deny_output(&msg, v);
        }
        // #1408: Commands that bypass compression-routing but violate the shell
        // allowlist must still be wrapped for enforcement. Without this,
        // compound commands (`true && docker --version`) and
        // unconditionally-blocked builtins (`eval ...`) skip the allowlist when
        // the hook passes them through to the native shell.
        let rewrite = classify_rewrite(&cmd, &binary).map(|r| (r, "rewritable command"));
        let rewrite = rewrite.or_else(|| {
            needs_enforcement_wrap(&cmd, &binary).then(|| {
                (
                    Rewrite::arbitrary(wrap_single_command(&cmd, &binary)),
                    "enforcement wrap (allowlist violation)",
                )
            })
        });
        if let Some((rewrite, reason)) = rewrite {
            // "Mirror, don't grant": each host gets the rewrite only where it
            // neither grants nor adds a prompt (see `deliver_rewrite`).
            if let Some(out) = deliver_rewrite(&tool_name, &cmd, tool_args.as_ref(), &rewrite, v) {
                debug_log::log_hook_decision("rewrite", &tool_name, Route::LeanCtx, &cmd, reason);
                return out;
            }
            // Not delivered: the original runs natively under the host's own
            // approval. The allowlist the wrap would have enforced at run time
            // is enforced here instead, as the PowerShell path does.
            if let Err(msg) = lean_ctx_shell_policy::check_shell_allowlist(&cmd) {
                debug_log::log_hook_decision(
                    "rewrite",
                    &tool_name,
                    Route::Native,
                    &cmd,
                    "denied by the shell allowlist (rewrite left to the host)",
                );
                return build_deny_output(&msg.to_string(), v);
            }
            debug_log::log_hook_decision(
                "rewrite",
                &tool_name,
                Route::Native,
                &cmd,
                "left to the host's own approval (not provably prompt-free)",
            );
            record_native_passthrough();
            build_passthrough_output()
        } else {
            debug_log::log_hook_decision(
                "rewrite",
                &tool_name,
                Route::Native,
                &cmd,
                rewrite_skip_reason(&cmd, &binary),
            );
            // #1285: native passthrough was structurally invisible — only
            // ctx_* calls reach metering.jsonl, so a session leaking reads
            // through raw Bash showed a clean savings rate. Count every
            // passthrough (token volumes are unknown pre-exec, so zeros) so
            // the dashboard's per-tool table shows the leak as a call count.
            record_native_passthrough();
            build_passthrough_output()
        }
    });
    CALL_TIMEOUT_MS.with(|t| t.set(None));
    output
}

/// The hook output for a command the user excluded from lean-ctx (#2194): it
/// runs natively and unchanged — no compression rewrite and no enforcement
/// wrap. The shell allowlist the wrap would have enforced is checked here
/// instead (`warn` reports, `off` passes), so an exclusion never loosens it.
fn excluded_output(
    cmd: &str,
    binary: &str,
    tool_name: &str,
    reason: &str,
    payload: &serde_json::Value,
) -> String {
    let denial = if is_powershell_tool(tool_name) {
        powershell_rewrite::allowlist_denial(cmd, binary)
    } else {
        native_allowlist_denial(cmd, binary)
    };
    if let Some(msg) = denial {
        debug_log::log_hook_decision(
            "rewrite",
            tool_name,
            Route::Native,
            cmd,
            "denied by the shell allowlist (excluded from rewrite)",
        );
        return build_deny_output(&msg, payload);
    }
    debug_log::log_hook_decision("rewrite", tool_name, Route::Native, cmd, reason);
    record_native_passthrough();
    build_passthrough_output()
}

/// The hook output for a host's PowerShell tool (#1848) — see
/// [`super::powershell_rewrite`] for why it never takes the Bash path.
fn powershell_output(
    cmd: &str,
    binary: &str,
    tool_name: &str,
    tool_args: Option<&serde_json::Value>,
    payload: &serde_json::Value,
) -> String {
    match powershell_rewrite::decide(cmd, binary) {
        PowerShellDecision::Rewrite(rewritten) => {
            let rewrite = Rewrite::for_original(cmd, rewritten);
            if let Some(out) = deliver_rewrite(tool_name, cmd, tool_args, &rewrite, payload) {
                debug_log::log_hook_decision(
                    "rewrite",
                    tool_name,
                    Route::LeanCtx,
                    cmd,
                    "rewritable command (PowerShell)",
                );
                return out;
            }
            debug_log::log_hook_decision(
                "rewrite",
                tool_name,
                Route::Native,
                cmd,
                "left to the host's own approval (PowerShell)",
            );
            record_native_passthrough();
            build_passthrough_output()
        }
        PowerShellDecision::Deny(msg) => {
            debug_log::log_hook_decision(
                "rewrite",
                tool_name,
                Route::Native,
                cmd,
                "denied by the shell allowlist (PowerShell)",
            );
            build_deny_output(&msg, payload)
        }
        PowerShellDecision::Passthrough => {
            debug_log::log_hook_decision(
                "rewrite",
                tool_name,
                Route::Native,
                cmd,
                "not a single read/search/list command (PowerShell)",
            );
            record_native_passthrough();
            build_passthrough_output()
        }
    }
}

/// Count a native shell passthrough in metering (#1285). Synchronous append:
/// hooks are plain CLI processes without a Tokio reactor, so
/// `append_best_effort` (spawn_blocking) is unavailable here.
fn record_native_passthrough() {
    if let Ok(store) = lean_ctx_ext::core::metering::MeterStore::from_data_dir() {
        let _ = store.append(&lean_ctx_ext::core::metering::MeterEntry::new(
            lean_ctx_ext::core::metering::NATIVE_PASSTHROUGH_TOOL,
            0,
            0,
            0,
        ));
    }
}

/// Human-readable reason a shell command was left to the native tool. Mirrors
/// the `None` branches of [`rewrite_candidate`] so #520's debug log can explain
/// *why* a call fell back to native instead of routing through lean-ctx.
pub(super) fn rewrite_skip_reason(cmd: &str, binary: &str) -> &'static str {
    if is_leanctx_call(cmd, binary) {
        "already a lean-ctx command"
    } else if cmd.contains("<<") {
        "heredoc cannot be rewritten safely"
    } else if is_compound(cmd) && !lean_ctx_shell_policy::passes_enforced(cmd) {
        "compound pipes/chains into a non-allowlisted or interpreter sink — left raw for the agent shell"
    } else {
        "not a known read/search/list command"
    }
}

pub(super) fn is_rewritable(cmd: &str) -> bool {
    rewrite_registry::is_rewritable_command(cmd)
}

/// #1408: True when a command must be wrapped in `lean-ctx -c` purely for shell
/// allowlist enforcement, even though it was not selected for compression routing.
///
/// Conditions: shell security is active (not `Off`), the command would fail the
/// allowlist, and it can survive the quoting round-trip (no heredocs).
///
/// A command that already runs lean-ctx — bare or by the binary path our own
/// rewrites emit (`C:/…/lean-ctx.exe -c '…'` on Windows) — enforces the
/// allowlist itself. Wrapping it again nests one more `-c` layer every time the
/// hook sees it, and the nested POSIX quoting falls apart in the inner shell
/// (#2088).
pub(super) fn needs_enforcement_wrap(cmd: &str, binary: &str) -> bool {
    use lean_ctx_shell_policy::{ShellSecurity, passes_enforced};

    if ShellSecurity::resolve() == ShellSecurity::Off {
        return false;
    }
    if cmd.contains("<<") {
        return false;
    }
    if is_leanctx_call(cmd, binary) {
        return false;
    }
    !passes_enforced(cmd)
}

/// The allowlist verdict for a command the enforcement wrap cannot carry.
///
/// [`needs_enforcement_wrap`] never wraps three kinds of command, and the
/// hook used to let them run natively unchecked:
/// - a heredoc, which does not survive the `lean-ctx -c` quoting round-trip
///   (`python -I - <<'EOF' … EOF` ran inline code `python -c` is refused for);
/// - a command whose program is lean-ctx, since wrapping it nests `-c`
///   layers (#2088) — a compound behind a `lean-ctx …` prefix ran unchecked,
///   and so did `lean-ctx allow …`, which loosens the agent's own policy;
/// - a command beyond the gate's size or nesting limits.
///
/// Such a command is checked here instead, with the active security mode
/// (`warn` reports, `off` passes); `Some` carries the refusal for a deny. A
/// plain `lean-ctx …` call gets only the lean-ctx checks
/// ([`check_leanctx_invocation`](lean_ctx_shell_policy::check_leanctx_invocation)),
/// any other the full allowlist. Body-aware: quoted heredoc bodies are data
/// to the allowlist, so a `git commit -m "$(cat <<'EOF' … EOF)"` still passes.
pub(crate) fn unwrappable_allowlist_denial(cmd: &str, binary: &str) -> Option<String> {
    use lean_ctx_shell_policy::{self as shell_allowlist, ShellSecurity};
    if ShellSecurity::resolve() == ShellSecurity::Off {
        return None;
    }
    let verdict = match leanctx_call(cmd, binary) {
        Some(LeanCtxCall::Plain) => shell_allowlist::check_leanctx_invocation(cmd),
        Some(LeanCtxCall::Other) => shell_allowlist::check_shell_allowlist(cmd),
        None if cmd.contains("<<") || shell_allowlist::exceeds_validation_limits(cmd) => {
            shell_allowlist::check_shell_allowlist(cmd)
        }
        None => return None,
    };
    verdict.err().map(|msg| msg.to_string())
}

/// The allowlist verdict for a command that will run natively, unwrapped:
/// [`unwrappable_allowlist_denial`] for the commands the wrap cannot carry,
/// the full allowlist for every other. For the hooks of hosts that do not
/// take the enforcement wrap (Codex, Vibe, Kiro, Cline, `hook copilot`).
/// Bash runs the line whatever shell this process resolves: read as POSIX.
pub(super) fn native_allowlist_denial(cmd: &str, binary: &str) -> Option<String> {
    use lean_ctx_shell_policy::{Dialect, check_shell_allowlist, with_dialect};
    with_dialect(Dialect::Posix, || {
        if let Some(msg) = unwrappable_allowlist_denial(cmd, binary) {
            return Some(msg);
        }
        if is_leanctx_call(cmd, binary) {
            return None;
        }
        check_shell_allowlist(cmd).err().map(|msg| msg.to_string())
    })
}

/// True when `cmd` carries a top-level shell operator (`&&`, `||`, `;`, `|`),
/// i.e. it is a compound/pipeline rather than a single command. Compounds are
/// handled authoritatively by [`build_rewrite_compound`]; this guards the
/// single-command `is_rewritable` fallback in [`rewrite_candidate`] so a
/// compound the compound-handler declined is never re-wrapped whole.
pub(super) fn is_compound(cmd: &str) -> bool {
    compound_lexer::split_compound(cmd)
        .iter()
        .any(|s| matches!(s, compound_lexer::Segment::Operator(_)))
}

/// Wrap `cmd` in `lean-ctx -c '…'`, quoted for the host's Bash tool.
///
/// Always POSIX: the calling shell is the host's Bash (Git Bash on Windows),
/// not the shell lean-ctx detects for itself. cmd.exe-style double quotes let
/// Bash expand `$vars` and run `$(…)` before lean-ctx sees the command (#1862).
/// PowerShell tools never get here (#1848).
pub(super) fn wrap_single_command(cmd: &str, binary: &str) -> String {
    let mut words = vec![binary.to_owned(), "-c".to_owned()];
    if let Some(ms) = CALL_TIMEOUT_MS.with(std::cell::Cell::get) {
        words.push(format!("{}{ms}", lean_ctx::shell::CALL_TIMEOUT_FLAG));
    }
    words.push(cmd.to_owned());
    lean_ctx::shell::join_command_for(&words, "-c")
}

thread_local! {
    /// The time limit of the tool call being rewritten, when it is one the
    /// wrapped command must be allowed to reach ([`call_timeout_ms`]).
    static CALL_TIMEOUT_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The `timeout` (milliseconds) of a Claude Code Bash call, when it is longer
/// than the shortest limit lean-ctx applies by itself (#2376). Other hosts
/// name or scale theirs differently.
fn call_timeout_ms(tool_input: Option<&serde_json::Value>, claude: bool) -> Option<u64> {
    const DEFAULT_LIMIT_MS: u64 = 120_000;
    tool_input
        .filter(|_| claude)?
        .get("timeout")?
        .as_u64()
        .filter(|ms| *ms > DEFAULT_LIMIT_MS)
}

/// Quote-aware check for stdout file redirects (`>`, `>>`).
/// Returns `true` when the command contains an unquoted `>` that targets a
/// real file (not `/dev/null`, not `>&N` fd-duplication, not `2>`).
fn has_stdout_file_redirect(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_single_quote = false;
    let mut in_double_quote = false;

    while i < len {
        let c = bytes[i];
        if c == b'\\' && !in_single_quote {
            i += 2;
            continue;
        }
        if c == b'\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if c == b'"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if c == b'>' && !in_single_quote && !in_double_quote {
            // Skip stderr redirect `2>`
            if i > 0 && bytes[i - 1] == b'2' {
                i += 1;
                continue;
            }
            let target_start = if i + 1 < len && bytes[i + 1] == b'>' {
                i + 2 // >>
            } else {
                i + 1 // >
            };
            let target: String = cmd[target_start..]
                .trim_start()
                .chars()
                .take_while(|c| !c.is_whitespace())
                .collect();
            // /dev/null and fd-duplication are not file redirects.
            if target == "/dev/null" || target == "/dev/stdout" || target == "/dev/stderr" {
                i += 1;
                continue;
            }
            if let Some(fd) = target.strip_prefix('&')
                && !fd.is_empty()
                && (fd == "-" || fd.chars().all(|c| c.is_ascii_digit()))
            {
                i += 1;
                continue;
            }
            if !target.is_empty() {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// A rewritten command and whether hosts that only rewrite while approving
/// may receive it ([`RewriteSafety`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rewrite {
    pub(super) command: String,
    pub(super) safety: RewriteSafety,
}

impl Rewrite {
    /// The rewrite `command` of `original`: approvable exactly when the
    /// original is in the side-effect-free set, whatever form the rewrite
    /// takes (a direct mapping or a `lean-ctx -c` wrap of the same text).
    pub(super) fn for_original(original: &str, command: String) -> Self {
        if safe_commands::is_side_effect_free(original) {
            Self::read_only(command)
        } else {
            Self::arbitrary(command)
        }
    }

    /// A substitution that may carry an approval.
    pub(super) fn read_only(command: String) -> Self {
        Self {
            command,
            safety: RewriteSafety::ReadOnly,
        }
    }

    /// A substitution that may not carry an approval.
    pub(super) fn arbitrary(command: String) -> Self {
        Self {
            command,
            safety: RewriteSafety::Arbitrary,
        }
    }
}

pub(super) fn rewrite_candidate(cmd: &str, binary: &str) -> Option<String> {
    classify_rewrite(cmd, binary).map(|rewrite| rewrite.command)
}

/// [`rewrite_candidate`] plus the rewrite's [`RewriteSafety`], which decides
/// whether hosts that only accept a rewrite as an approval may receive it.
pub(super) fn classify_rewrite(cmd: &str, binary: &str) -> Option<Rewrite> {
    if !passes_rewrite_guards(cmd, binary) {
        return None;
    }

    // The direct rewrites splice the binary into a Bash command line as-is: a
    // path with a space (`C:/Users/First Last/…`) must arrive quoted (#1865).
    if let Some(rewritten) = direct_rewrite(cmd, &shell_quote(binary)) {
        return Some(Rewrite::for_original(cmd, rewritten));
    }

    // gh-2277: `[cd <dir> &&] cat <file> | head|tail -n N` reads like `head`.
    if let Some(rewritten) = super::pipe_rewrite::classify_cat_pipe(cmd, binary) {
        return Some(Rewrite::for_original(cmd, rewritten));
    }

    if let Some(rewritten) = build_rewrite_compound(cmd, binary) {
        return Some(Rewrite::for_original(cmd, rewritten));
    }

    // Single-command fallback only. A compound that `build_rewrite_compound`
    // declined (tricky pipe/chain sink, or no rewritable segment) must NOT be
    // re-wrapped here: wrapping the whole string in `lean-ctx -c '…'` would newly
    // subject its sink to the allowlist gate and could block a command the
    // agent's shell ran fine before (#589). Compounds are authoritative above.
    if !is_compound(cmd) && is_rewritable(cmd) {
        return Some(Rewrite::for_original(cmd, wrap_single_command(cmd, binary)));
    }

    None
}

/// Commands no rewrite may touch, whatever shell runs them. Shared with the
/// PowerShell path (#1848).
pub(super) fn passes_rewrite_guards(cmd: &str, binary: &str) -> bool {
    if is_leanctx_call(cmd, binary) {
        return false;
    }

    // #2194: what the user excluded (`excluded_commands`, `redirect_exclude`)
    // the native shell runs untouched, as `lean-ctx -c` leaves it.
    if super::exclusions::user_excluded_reason(cmd).is_some() {
        return false;
    }

    // GH #1420: package manager operations on lean-ctx itself must not be
    // rewritten — wrapping `npm install lean-ctx-bin` in `lean-ctx -c` locks
    // the binary (EBUSY on Windows) and can hang.
    if is_self_install_command(cmd) {
        return false;
    }

    // Package-manager install commands produce interactive progress output
    // and can hang when wrapped. Always pass through.
    if is_package_manager_install(cmd) {
        return false;
    }

    // Heredocs cannot survive the quoting round-trip through `lean-ctx -c '...'`.
    // Newlines get escaped, breaking the heredoc syntax entirely (GitHub #140).
    if cmd.contains("<<") {
        return false;
    }

    // If the command has a LEAN_CTX_DISABLED or LEAN_CTX_NO_HOOK env-prefix,
    // the agent explicitly wants raw execution. Wrapping it in `lean-ctx -c`
    // would bury the flag inside a string literal where is_disabled() can't
    // see it. Skip rewrite entirely. (#1320)
    {
        let stripped = lean_ctx_ext::rewrite_registry::strip_env_prefix(cmd);
        if stripped.len() != cmd.len() {
            let prefix_part = &cmd[..cmd.len() - stripped.len()];
            if prefix_part.contains("LEAN_CTX_DISABLED") || prefix_part.contains("LEAN_CTX_NO_HOOK")
            {
                return false;
            }
        }
    }

    // File redirects (`cmd > out`, `cmd >> log`) mean the output is captured
    // as data, not read by the agent. Wrapping in lean-ctx -c would either:
    // (a) compress stdout before the redirect writes it to disk, or
    // (b) add quoting overhead that can break redirect target paths.
    // Let the native shell handle the redirect directly. (#1303)
    !has_stdout_file_redirect(cmd)
}

/// `cmd` already runs lean-ctx: bare, by path, or by a quoted path as our own
/// rewrites emit it (#1865). Such a command is never wrapped again (#2088);
/// it is checked by [`unwrappable_allowlist_denial`] instead.
pub(super) fn is_leanctx_call(cmd: &str, binary: &str) -> bool {
    leanctx_call(cmd, binary).is_some()
}

/// How a command whose program is lean-ctx runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeanCtxCall {
    /// `[VAR=value …] lean-ctx …` or the resolved binary (quoted or not),
    /// and nothing the calling shell runs or expands besides it.
    Plain,
    /// Any other form: an `env` prefix, another path to a `lean-ctx`
    /// binary, or a line with operators, substitutions, redirects, heredocs
    /// or line breaks.
    Other,
}

/// `Some` when the program word of `cmd` — after `VAR=value` assignments and
/// an optional `env` with assignments only — is lean-ctx: exactly
/// `lean-ctx`/`lean-ctx.exe`, the resolved `binary`, or a path ending in
/// one of those names. `lean-ctx-evil` is not lean-ctx. Any form it does not
/// recognise is `None`, which leaves the command to the ordinary checks.
pub(super) fn leanctx_call(cmd: &str, binary: &str) -> Option<LeanCtxCall> {
    fn is_assignment(word: &str) -> bool {
        word.split_once('=').is_some_and(|(name, _)| {
            let mut bytes = name.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    }
    let words = shell_tokenize(cmd);
    let mut words = words.iter().map(String::as_str).peekable();
    while words.next_if(|w| is_assignment(w)).is_some() {}
    let via_env = words.next_if_eq(&"env").is_some();
    while words.next_if(|w| is_assignment(w)).is_some() {}
    let program = words.next()?;
    let exact = matches!(program, "lean-ctx" | "lean-ctx.exe") || program == binary;
    let by_name = matches!(
        program.rsplit(['/', '\\']).next(),
        Some("lean-ctx" | "lean-ctx.exe")
    );
    if !exact && !by_name {
        return None;
    }
    Some(if exact && !via_env && runs_nothing_else(cmd) {
        LeanCtxCall::Plain
    } else {
        LeanCtxCall::Other
    })
}

/// True when the calling shell runs nothing but the one command in `cmd`, with
/// the words as written: no operator, redirect, subshell, substitution,
/// expansion, brace expansion or glob (`lean-ctx {yolo,}` runs `lean-ctx
/// yolo`) or line break outside single quotes, and no non-ASCII character
/// (PowerShell reads the typographic quotes `‘ ’ “ ”` as quotes).
/// Conservative on purpose — anything else gets the full check.
fn runs_nothing_else(cmd: &str) -> bool {
    if !cmd.is_ascii() {
        return false;
    }
    let mut single = false;
    let mut double = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        if single {
            single = c != '\'';
            continue;
        }
        match c {
            '\'' if !double => single = true,
            '"' => double = !double,
            '\\' => {
                if matches!(chars.next(), None | Some('\n' | '\r')) {
                    return false;
                }
            }
            '$' | '`' | '\n' | '\r' => return false,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '*' | '?' | '[' | '~'
                if !double =>
            {
                return false;
            }
            _ => {}
        }
    }
    !single && !double
}

/// A single read/search/list command mapped onto the matching `lean-ctx`
/// subcommand (`read`/`grep`/`ls`) — no `-c` wrap, so no shell in between.
pub(super) fn direct_rewrite(cmd: &str, binary: &str) -> Option<String> {
    if has_shell_expansion(cmd) {
        return None;
    }
    rewrite_file_read_command(cmd, binary)
        .or_else(|| rewrite_search_command(cmd, binary))
        .or_else(|| rewrite_dir_list_command(cmd, binary))
}

/// `$` or `` ` `` anywhere in the command, or an unquoted glob/brace
/// metacharacter (`*`, `?`, `[`, `{`). The tokenizer that feeds the direct
/// rewrites drops the quotes, so it cannot tell `"$HOME"` (expand) from
/// `'$HOME'` (literal), and the rewrites re-quote every path — which turns a
/// glob the calling shell would have expanded into a literal, missing path
/// (#1918). Such commands take the `-c` wrap, which hands the original text to
/// a shell unchanged (#1862). Quoted metacharacters (`grep -n 'a.*b' f`) are
/// literal to the shell too, so they keep the direct rewrite.
fn has_shell_expansion(cmd: &str) -> bool {
    cmd.contains(['$', '`']) || has_unquoted_glob(cmd)
}

/// True when `cmd` contains `*`, `?`, `[` or `{` outside single/double quotes
/// and not backslash-escaped — i.e. a word the shell would glob or
/// brace-expand.
fn has_unquoted_glob(cmd: &str) -> bool {
    let mut single = false;
    let mut double = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !single => {
                chars.next();
            }
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '*' | '?' | '[' | '{' if !single && !double => return true,
            _ => {}
        }
    }
    false
}

/// Rewrites cat/head/tail to lean-ctx read with appropriate arguments.
/// Only rewrites simple single-file reads within the project scope.
pub(super) fn rewrite_file_read_command(cmd: &str, binary: &str) -> Option<String> {
    // Unix file-read commands come from the central registry; PowerShell-native
    // cmdlets (Get-Content/gc) are detected here so they are not added to the POSIX
    // shell-alias/registry surface (#561).
    if !rewrite_registry::is_file_read_command(cmd)
        && !is_powershell_file_read(cmd)
        && !is_sed_or_awk_line_read(cmd)
    {
        return None;
    }

    // Compound commands (pipes, chains) should not be rewritten as file reads.
    if cmd.contains('|') || cmd.contains("&&") || cmd.contains("||") || cmd.contains(';') {
        return None;
    }

    // Shell redirections indicate complex usage — don't rewrite.
    if cmd.contains(">&") || cmd.contains(">>") || cmd.contains(" >") {
        return None;
    }

    let parts = shell_tokenize(cmd);
    if parts.len() < 2 {
        return None;
    }

    match parts[0].as_str() {
        "cat" => {
            // #1279: only a single flag-free path maps faithfully onto `read`.
            // `cat a.md b.md` used to collapse into `read "a.md b.md"` (one
            // bogus path) and `cat -n f` into `read "-n f"`. Decline those —
            // the wrap/passthrough paths own them. A quoted path containing
            // spaces is one token after shell_tokenize, so it still matches.
            if parts.len() != 2 || parts[1].starts_with('-') {
                return None;
            }
            let path = parts[1].as_str();
            if is_outside_project_path(path) {
                return None;
            }
            Some(format!("{binary} read {}", shell_quote(path)))
        }
        "sed" => rewrite_sed_range_print(&parts, binary),
        "awk" => rewrite_awk_line_range(&parts, binary),
        "head" => {
            let refs: Vec<&str> = parts[1..].iter().map(String::as_str).collect();
            // #1537: `head -c N` / `--bytes=N` is a BYTE-precise read (often a
            // deliberate tiny probe of a sensitive file). A line-based rewrite
            // discards that precision and can print far more than asked — a
            // real secret-exposure incident. Byte-mode passes through untouched.
            if has_byte_count_flag(&refs) {
                return None;
            }
            let (n, path) = parse_head_tail_args(&refs);
            let path = path?;
            if is_outside_project_path(path) {
                return None;
            }
            let qp = shell_quote(path);
            match n {
                None => Some(format!("{binary} read {qp} -m lines:1-10")),
                Some(LineCount::Plain(lines)) => {
                    Some(format!("{binary} read {qp} -m lines:1-{lines}"))
                }
                // `head -n -N` (everything but the last N) and `+N` have no
                // `lines:` form; leave them to native head rather than rewrite
                // to a window that reads something else.
                Some(LineCount::Minus(_) | LineCount::Plus(_)) => None,
            }
        }
        "tail" => {
            let refs: Vec<&str> = parts[1..].iter().map(String::as_str).collect();
            // #1537: byte-precise `tail -c N` passes through untouched, same
            // as head — line-based rewrites must not widen a byte-count read.
            if has_byte_count_flag(&refs) {
                return None;
            }
            // `tail -f` / `-F` / `--follow` streams; a static window read can
            // never stand in for it.
            if has_follow_flag(&refs) {
                return None;
            }
            let (n, path) = parse_head_tail_args(&refs);
            let path = path?;
            if is_outside_project_path(path) {
                return None;
            }
            let qp = shell_quote(path);
            match n {
                // `tail -n +N` is "from line N to EOF" — a bare `lines:N`
                // (#1759). `"+N".parse::<usize>()` succeeds, so before the sign
                // was tracked this became `lines:-N`: the LAST N lines, a
                // silently wrong window once `lines:-N` started to parse.
                Some(LineCount::Plus(from)) => Some(format!("{binary} read {qp} -m lines:{from}")),
                Some(LineCount::Plain(lines) | LineCount::Minus(lines)) => {
                    Some(format!("{binary} read {qp} -m lines:-{lines}"))
                }
                None => Some(format!("{binary} read {qp} -m lines:-10")),
            }
        }
        "Get-Content" | "gc" => rewrite_get_content(&parts, binary),
        _ => None,
    }
}

/// True if the command is a PowerShell-native file-read cmdlet (`Get-Content`/`gc`).
pub(super) fn is_powershell_file_read(cmd: &str) -> bool {
    matches!(cmd.split_whitespace().next(), Some("Get-Content" | "gc"))
}

/// True if the command starts with sed/awk — candidates for the line-range
/// read rewrites (#1279). Detected here rather than in the registry so plain
/// sed/awk stay off the generic rewrite surface.
pub(super) fn is_sed_or_awk_line_read(cmd: &str) -> bool {
    matches!(cmd.split_whitespace().next(), Some("sed" | "awk"))
}

/// #1279: `sed -n 'N,Mp' file` / `sed -n 'Np' file` are line-range reads —
/// the exact form agent auto-modes recommend for reading files, and until now
/// a silent passthrough that bypassed lean-ctx entirely. Map them to
/// `read -m lines:N-M`; every other sed invocation passes through untouched.
fn rewrite_sed_range_print(parts: &[String], binary: &str) -> Option<String> {
    if parts.len() != 4 || parts[1] != "-n" {
        return None;
    }
    let (start, end) = parse_line_print_expr(&parts[2])?;
    let path = parts[3].as_str();
    if path.starts_with('-') || is_outside_project_path(path) {
        return None;
    }
    Some(format!(
        "{binary} read {} -m lines:{start}-{end}",
        shell_quote(path)
    ))
}

/// Parses a sed print expression `N,Mp` or `Np` (quotes already stripped by
/// shell_tokenize). Returns the inclusive 1-based line range.
fn parse_line_print_expr(expr: &str) -> Option<(u64, u64)> {
    let body = expr.strip_suffix('p')?;
    let (a, b) = match body.split_once(',') {
        Some((a, b)) => (a, b),
        None => (body, body),
    };
    let start: u64 = a.parse().ok()?;
    let end: u64 = b.parse().ok()?;
    (start >= 1 && end >= start).then_some((start, end))
}

/// #1279: `awk 'NR<=N' file` (plus `NR<N`, `NR==N`) are line-limited reads.
/// Anything beyond a bare NR comparison (actions, field refs, `&&`) declines.
fn rewrite_awk_line_range(parts: &[String], binary: &str) -> Option<String> {
    if parts.len() != 3 {
        return None;
    }
    let (start, end) = parse_awk_nr_expr(&parts[1])?;
    let path = parts[2].as_str();
    if path.starts_with('-') || is_outside_project_path(path) {
        return None;
    }
    Some(format!(
        "{binary} read {} -m lines:{start}-{end}",
        shell_quote(path)
    ))
}

/// Parses a bare awk NR comparison (`NR<=N` / `NR<N` / `NR==N`) into an
/// inclusive line range.
fn parse_awk_nr_expr(expr: &str) -> Option<(u64, u64)> {
    let rest = expr.strip_prefix("NR")?;
    if let Some(n) = rest.strip_prefix("<=") {
        let n: u64 = n.parse().ok()?;
        return (n >= 1).then_some((1, n));
    }
    if let Some(n) = rest.strip_prefix("==") {
        let n: u64 = n.parse().ok()?;
        return (n >= 1).then_some((n, n));
    }
    if let Some(n) = rest.strip_prefix('<') {
        let n: u64 = n.parse().ok()?;
        return (n >= 2).then_some((1, n - 1));
    }
    None
}

/// Maps `Get-Content`/`gc` to `lean-ctx read`, honoring `-Path`/`-LiteralPath`, the
/// positional path, `-TotalCount`/`-Head`/`-First` (first N lines) and `-Tail`/`-Last`
/// (last N lines). PowerShell parameter names are case-insensitive. Any other flag, a
/// missing path, multiple files, or both head+tail makes it pass through (conservative,
/// mirroring the Unix cat/head/tail handling).
fn rewrite_get_content(parts: &[String], binary: &str) -> Option<String> {
    let mut path: Option<String> = None;
    let mut head_n: Option<u64> = None;
    let mut tail_n: Option<u64> = None;
    let mut i = 1;
    while i < parts.len() {
        if let Some(flag) = parts[i].strip_prefix('-') {
            let value = parts.get(i + 1);
            match flag.to_ascii_lowercase().as_str() {
                "path" | "literalpath" => path = Some(value?.clone()),
                "totalcount" | "head" | "first" => head_n = Some(value?.parse().ok()?),
                "tail" | "last" => tail_n = Some(value?.parse().ok()?),
                _ => return None,
            }
            i += 2;
        } else if path.is_none() {
            path = Some(parts[i].clone());
            i += 1;
        } else {
            return None;
        }
    }
    let path = path?;
    if is_outside_project_path(&path) || (head_n.is_some() && tail_n.is_some()) {
        return None;
    }
    let qp = shell_quote(&path);
    match (head_n, tail_n) {
        (Some(n), None) => Some(format!("{binary} read {qp} -m lines:1-{n}")),
        (None, Some(n)) => Some(format!("{binary} read {qp} -m lines:-{n}")),
        _ => Some(format!("{binary} read {qp}")),
    }
}

/// Returns true if the path clearly points outside the current project.
/// Paths starting with `~`, `$`, well-known system/config locations, and any
/// path the jailed `lean-ctx read` would refuse should not be intercepted.
pub(super) fn is_outside_project_path(path: &str) -> bool {
    let trimmed = path.trim();

    // Home-relative paths are always outside the project
    if trimmed.starts_with('~') {
        return true;
    }

    // Environment variable expansion — too complex, pass through
    if trimmed.starts_with('$') {
        return true;
    }

    // /proc, /sys, /dev, /tmp, /var — system paths
    if trimmed.starts_with("/proc/")
        || trimmed.starts_with("/sys/")
        || trimmed.starts_with("/dev/")
        || trimmed.starts_with("/tmp/")
        || trimmed.starts_with("/var/")
    {
        return true;
    }

    // Absolute paths: only pass through if they clearly point outside.
    // We can't know the project root here (hooks are stateless), but we can
    // detect common external patterns.
    if trimmed.starts_with('/') {
        // Home directory paths (e.g. /Users/*/Library, /home/*/.config)
        if trimmed.contains("/Library/") || trimmed.contains("/.config/") {
            return true;
        }
        // lean-ctx's own data directories
        if trimmed.contains("/.lean-ctx/") || trimmed.contains("/lean-ctx/logs/") {
            return true;
        }
    }

    // #1903: `lean-ctx read` enforces the PathJail, so anything it would refuse
    // (`../../etc/hosts`, a sibling checkout, a broad-root CWD) stays native.
    lean_ctx::core::command_root::cli_read_is_refused(trimmed)
}

/// #1537: whether a head/tail invocation uses byte-count semantics (`-c N`,
/// attached/clustered `-cN`, `--bytes N`, `--bytes=N`) — those must never be
/// rewritten to a line-based read. Conservatively preserve any short-option
/// cluster containing `c`; passing an invalid invocation through is safer than
/// widening a byte read into a line read.
pub(super) fn has_byte_count_flag(args: &[&str]) -> bool {
    args.iter().any(|a| {
        *a == "-c"
            || *a == "--bytes"
            || a.starts_with("--bytes=")
            || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c'))
    })
}

/// The line count a `head`/`tail` invocation asked for, with its sign kept:
/// the same digits mean different windows depending on the sign and the
/// command (#1759).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineCount {
    /// `-N`, `-n N`, `-nN`: the first (head) / last (tail) N lines.
    Plain(usize),
    /// `-n -N`: for tail the last N lines (GNU spelling); for head
    /// "everything but the last N", which has no `lines:` equivalent.
    Minus(usize),
    /// `-n +N` / `+N` (tail): from line N to the end of the file.
    Plus(usize),
}

/// Parse one count token (`20`, `-20`, `+20`) into a signed [`LineCount`].
fn parse_line_count(raw: &str) -> Option<LineCount> {
    let raw = raw.trim();
    if let Some(from) = raw.strip_prefix('+') {
        return from.parse().ok().map(LineCount::Plus);
    }
    if let Some(last) = raw.strip_prefix('-') {
        return last.parse().ok().map(LineCount::Minus);
    }
    raw.parse().ok().map(LineCount::Plain)
}

/// True for `tail -f`, `-F`, `--follow[=…]` and a short-flag cluster carrying
/// `f`/`F` (`-nf`, `-fn 20`): the invocation streams, so it is never a
/// candidate for a static window read.
fn has_follow_flag(args: &[&str]) -> bool {
    args.iter().any(|arg| {
        if let Some(long) = arg.strip_prefix("--") {
            return long == "follow" || long.starts_with("follow=");
        }
        match arg.strip_prefix('-') {
            Some(cluster) if !cluster.is_empty() && !cluster.starts_with('-') => {
                // A numeric count (`-20`) is not a flag cluster.
                cluster.parse::<usize>().is_err() && cluster.contains(['f', 'F'])
            }
            _ => false,
        }
    })
}

pub(super) fn parse_head_tail_args<'a>(args: &[&'a str]) -> (Option<LineCount>, Option<&'a str>) {
    let mut n: Option<LineCount> = None;
    let mut path: Option<&str> = None;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "-n" && i + 1 < args.len() {
            n = parse_line_count(args[i + 1]);
            i += 2;
        } else if let Some(num) = args[i].strip_prefix("-n") {
            n = parse_line_count(num);
            i += 1;
        } else if let Some(from) = args[i].strip_prefix('+') {
            // Legacy `tail +N file` (POSIX obsolescent, still accepted by GNU).
            if let Ok(from) = from.parse::<usize>() {
                n = Some(LineCount::Plus(from));
            }
            i += 1;
        } else if args[i].starts_with('-') && args[i].len() > 1 {
            if let Ok(num) = args[i][1..].parse::<usize>() {
                n = Some(LineCount::Plain(num));
            }
            i += 1;
        } else if path.is_some() {
            // gh-2277: `head -n 5 a b` prints both files with headers; no
            // single read stands in for it (it used to read only `b`).
            return (n, None);
        } else {
            path = Some(args[i]);
            i += 1;
        }
    }

    (n, path)
}

/// Rewrites a compound/pipeline (`a | b`, `a && b`, `a; b`, …) by wrapping the
/// WHOLE string in a single `lean-ctx -c "…"` — but only when it would pass the
/// allowlist gate. Otherwise it declines (`None`) and the command is left to the
/// agent's shell unchanged.
///
/// Why wrap-whole (not per-segment, the previous behavior): `lean-ctx -c` runs
/// the command in a profile-free POSIX shell and compresses only the FINAL
/// output, so `|`, `&&`, `||`, `;` all work natively inside it. The old
/// per-segment split left the operators in the OUTER (hooked) shell, which broke
/// two real cases (#589, idea by @getappz):
///   1. Aliased builtins (`head`, `tail`, …) resolve to an undefined `_lc`
///      helper in non-interactive git-bash → `_lc: command not found` on Windows.
///   2. The LEFT side of a pipe got compressed, so the downstream command read
///      the lean-ctx digest instead of the raw bytes it expected.
///
/// Why gate-clean only (compat-first, no new block, no bypass): wrapping subjects
/// every segment — including the pipe sink — to the allowlist. For gate-clean
/// compounds (`git log | head`, `cargo test && npm run lint`) that is exactly
/// right (compressed + fully gated). For a compound whose sink is an
/// interpreter-eval (`python3 -c …`) or a non-allowlisted tool, wrapping would
/// NEWLY block a command the agent's shell ran fine before. We decline instead
/// and leave it raw, so the user's own shell-security config keeps governing it
/// — the pre-existing behavior, with no agent-reachable raw/no-gate path opened.
pub(super) fn build_rewrite_compound(cmd: &str, binary: &str) -> Option<String> {
    let segments = compound_lexer::split_compound(cmd);
    let commands: Vec<&str> = segments
        .iter()
        .filter_map(|s| match s {
            compound_lexer::Segment::Command(c) => Some(c.trim()),
            compound_lexer::Segment::Operator(_) => None,
        })
        .collect();

    // No top-level operator → single command; the caller's wrap_single_command
    // fallback owns it.
    if segments.len() == commands.len() {
        return None;
    }

    // A segment is already a lean-ctx call → don't nest `-c "… lean-ctx -c …"`.
    if commands.iter().any(|c| is_leanctx_call(c, binary)) {
        return None;
    }

    // Wrap-whole when a registry-rewritable segment exists AND the compound
    // passes the allowlist gate (compression), OR when security is active and
    // the compound violates the allowlist (#1408: enforcement). The #589 "no
    // new block" concern only applies when the user has shell_security = off —
    // in that case lean-ctx -c won't enforce anyway.
    let enforce = needs_enforcement_wrap(cmd, binary);
    if commands.iter().any(|c| is_rewritable(c))
        && (enforce || lean_ctx_shell_policy::passes_enforced(cmd))
    {
        return Some(wrap_single_command(cmd, binary));
    }

    // #1279: segment-wise fallback. `echo hi && cat f` used to escape whole —
    // wrap-whole declined (lead segment not allowlist-relevant) and the
    // rewritable tail stayed native. For `&&`/`||`/`;` chains without pipes,
    // rewrite each directly-mappable file-read segment in place and keep the
    // rest native.
    let in_place = rewrite_segments_in_place(&segments, &shell_quote(binary))?;
    // The in-place form runs its other segments natively, unwrapped: when the
    // chain violates the allowlist, the form that runs must pass it, or the
    // whole chain takes the enforcement wrap — `bash -c 'id' && cat f` would
    // otherwise run `bash -c` unchecked.
    if enforce && !lean_ctx_shell_policy::passes_enforced(&in_place) {
        return Some(wrap_single_command(cmd, binary));
    }
    Some(in_place)
}

/// Rewrites file-read segments of a `&&`/`||`/`;` chain in place (#1279).
/// Declines whole when the chain contains a pipe: a rewritten left side would
/// feed different bytes into the consumer on the right.
pub(super) fn rewrite_segments_in_place(
    segments: &[compound_lexer::Segment],
    binary: &str,
) -> Option<String> {
    use compound_lexer::Segment;
    if segments
        .iter()
        .any(|s| matches!(s, Segment::Operator(op) if op == "|"))
    {
        return None;
    }
    let mut out = String::new();
    let mut rewrote = false;
    for seg in segments {
        match seg {
            Segment::Operator(op) => {
                out.push(' ');
                out.push_str(op);
                out.push(' ');
            }
            Segment::Command(c) => {
                let c = c.trim();
                if let Some(r) = (!has_shell_expansion(c))
                    .then(|| rewrite_file_read_command(c, binary))
                    .flatten()
                {
                    out.push_str(&r);
                    rewrote = true;
                } else {
                    out.push_str(c);
                }
            }
        }
    }
    rewrote.then_some(out)
}

/// Package-manager install/add/remove commands produce interactive progress
/// output that is not useful to compress, and wrapping them in `lean-ctx -c`
/// can cause hangs when the daemon is unhealthy. Always pass through.
pub(super) fn is_package_manager_install(cmd: &str) -> bool {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let base = tokens
        .first()
        .map(|t| t.rsplit('/').next().unwrap_or(t))
        .unwrap_or("");
    let is_pm = matches!(
        base,
        "npm"
            | "npx"
            | "yarn"
            | "pnpm"
            | "bun"
            | "pip"
            | "pip3"
            | "cargo"
            | "brew"
            | "apt"
            | "apt-get"
            | "dnf"
            | "pacman"
            | "winget"
            | "choco"
            | "scoop"
    );
    if !is_pm {
        return false;
    }
    let sub = tokens.get(1).copied().unwrap_or("");
    matches!(
        sub,
        "install"
            | "i"
            | "add"
            | "remove"
            | "uninstall"
            | "rm"
            | "update"
            | "upgrade"
            | "ci"
            | "create"
    )
}

/// GH #1420: detect package-manager commands targeting the lean-ctx package.
/// Rewriting these through `lean-ctx -c` locks the binary and prevents
/// npm/cargo from replacing it (EBUSY on Windows, hang on all platforms).
fn is_self_install_command(cmd: &str) -> bool {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let has_lean_ctx_pkg = tokens.iter().any(|t| t.contains("lean-ctx"));
    if !has_lean_ctx_pkg {
        return false;
    }
    let base = tokens
        .first()
        .map(|t| t.rsplit('/').next().unwrap_or(t))
        .unwrap_or("");
    matches!(
        base,
        "npm"
            | "npx"
            | "yarn"
            | "pnpm"
            | "bun"
            | "pip"
            | "pip3"
            | "cargo"
            | "winget"
            | "choco"
            | "scoop"
            | "brew"
            | "apt"
            | "apt-get"
            | "dnf"
            | "pacman"
    )
}

#[cfg(test)]
mod tests {
    use super::rewrite_candidate;

    /// #2088: the hook's own `-c` wrap, spelled with the binary path it emits
    /// (Windows npm install, with and without a space in the path), must never
    /// be wrapped again. Each hook pass used to add one more `-c` layer, and the
    /// nested POSIX quoting then broke apart in the inner shell.
    #[test]
    fn own_wrap_by_binary_path_is_never_wrapped_again() {
        // Default allowlist and mode: no process-wide env override, which would
        // leak into parallel rewrite tests that hold no lock.
        //
        // `python parse_elf.py` is the line from #2088. On Windows the gate
        // reads `lean-ctx.exe` as the listed `lean-ctx` and judges the inner
        // line, which the default allowlist passes, so that wrap is
        // allowlisted there. `ssh` is on no default allowlist: its wrap is
        // refused on every host, so only the own-wrap recognition can keep
        // the hook from wrapping it again.
        let outcomes: Vec<_> = [
            "C:/Users/User/AppData/Roaming/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe",
            "C:/Users/First Last/AppData/Roaming/npm/node_modules/lean-ctx-bin/bin/lean-ctx.exe",
        ]
        .into_iter()
        .flat_map(|binary| {
            [
                ("python parse_elf.py", false),
                ("ssh example.com uptime", true),
            ]
            .into_iter()
            .map(move |(inner, refused_everywhere)| {
                let once = super::wrap_single_command(inner, binary);
                (
                    once.clone(),
                    refused_everywhere,
                    lean_ctx_shell_policy::passes_enforced(&once),
                    rewrite_candidate(&once, binary),
                    super::needs_enforcement_wrap(&once, binary),
                    super::rewrite_skip_reason(&once, binary),
                )
            })
        })
        .collect();

        for (once, refused_everywhere, allowlisted, rewritten, wrap_again, reason) in outcomes {
            if refused_everywhere {
                assert!(
                    !allowlisted,
                    "precondition: the path form itself is not allowlisted: {once}"
                );
            }
            assert_eq!(rewritten, None, "{once}");
            assert!(!wrap_again, "must not nest another -c layer: {once}");
            assert_eq!(reason, "already a lean-ctx command", "{once}");
        }
    }

    #[test]
    fn disabled_prefix_skips_rewrite() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("LEAN_CTX_DISABLED=1 cargo test --lib", binary).is_none(),
            "LEAN_CTX_DISABLED prefix must skip rewrite"
        );
    }

    #[test]
    fn no_hook_prefix_skips_rewrite() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("LEAN_CTX_NO_HOOK=1 cargo test --lib", binary).is_none(),
            "LEAN_CTX_NO_HOOK prefix must skip rewrite"
        );
    }

    #[test]
    fn disabled_with_multiple_env_vars_skips_rewrite() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("FOO=bar LEAN_CTX_DISABLED=1 cargo test --lib", binary).is_none(),
            "LEAN_CTX_DISABLED anywhere in env prefix must skip rewrite"
        );
    }

    #[test]
    fn normal_env_prefix_still_rewrites() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("FOO=bar cargo test --lib", binary).is_some(),
            "Non-disable env prefix must still rewrite"
        );
    }

    #[test]
    fn no_prefix_still_rewrites() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("cargo test --lib", binary).is_some(),
            "Command without env prefix must still rewrite"
        );
    }

    #[test]
    fn npm_install_lean_ctx_not_rewritten() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("npm install -g lean-ctx-bin", binary).is_none(),
            "npm install of lean-ctx-bin must skip rewrite (#1420)"
        );
    }

    #[test]
    fn npm_uninstall_lean_ctx_not_rewritten() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("npm uninstall -g lean-ctx-bin", binary).is_none(),
            "npm uninstall of lean-ctx-bin must skip rewrite (#1420)"
        );
    }

    #[test]
    fn cargo_install_lean_ctx_not_rewritten() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("cargo install lean-ctx", binary).is_none(),
            "cargo install lean-ctx must skip rewrite (#1420)"
        );
    }

    #[test]
    fn npm_install_other_package_not_rewritten() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("npm install express", binary).is_none(),
            "npm install must skip rewrite (package-manager passthrough)"
        );
    }

    /// #2376: a Claude Code call that may run longer says so to the wrapped
    /// command, in every shape the wrap takes.
    #[test]
    fn long_call_timeout_reaches_the_wrapped_command() {
        let wrapped = |timeout: serde_json::Value, claude: bool| {
            let input = serde_json::json!({ "command": "git status", "timeout": timeout });
            super::CALL_TIMEOUT_MS.with(|t| t.set(super::call_timeout_ms(Some(&input), claude)));
            let line = super::rewrite_candidate("git status", "lean-ctx");
            super::CALL_TIMEOUT_MS.with(|t| t.set(None));
            line.expect("rewritten")
        };
        let plain = "lean-ctx -c 'git status'";
        assert_eq!(
            wrapped(590_000.into(), true),
            "lean-ctx -c --timeout-ms=590000 'git status'"
        );
        assert_eq!(wrapped(60_000.into(), true), plain);
        assert_eq!(wrapped(590_000.into(), false), plain);
    }

    #[test]
    fn package_manager_install_detected() {
        assert!(super::is_package_manager_install("npm install"));
        assert!(super::is_package_manager_install("npm i express"));
        assert!(super::is_package_manager_install("yarn add lodash"));
        assert!(super::is_package_manager_install("pnpm install"));
        assert!(super::is_package_manager_install("bun install"));
        assert!(super::is_package_manager_install("pip install requests"));
        assert!(super::is_package_manager_install("cargo install serde"));
        assert!(super::is_package_manager_install("npm ci"));
        assert!(super::is_package_manager_install("npm uninstall express"));
        assert!(super::is_package_manager_install("npm create vite@latest"));
    }

    #[test]
    fn package_manager_non_install_not_detected() {
        assert!(!super::is_package_manager_install("npm run build"));
        assert!(!super::is_package_manager_install("npm test"));
        assert!(!super::is_package_manager_install("npm start"));
        assert!(!super::is_package_manager_install("yarn dev"));
        assert!(!super::is_package_manager_install("cargo build"));
        assert!(!super::is_package_manager_install("cargo test"));
        assert!(!super::is_package_manager_install("git status"));
    }

    #[test]
    fn lean_ctx_command_not_rewritten() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("lean-ctx ls src/", binary).is_none(),
            "lean-ctx commands must not be rewritten"
        );
    }

    // --- #1303: File redirect detection ---

    #[test]
    fn redirect_to_file_skips_rewrite() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("git show HEAD:README.md > /tmp/out.md", binary).is_none(),
            "stdout redirect to file must skip rewrite"
        );
    }

    #[test]
    fn append_redirect_skips_rewrite() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("echo hello >> /tmp/log.txt", binary).is_none(),
            "append redirect must skip rewrite"
        );
    }

    #[test]
    fn dev_null_redirect_still_rewrites() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("cargo test 2>/dev/null", binary).is_some(),
            "/dev/null redirect must still rewrite"
        );
    }

    #[test]
    fn stderr_redirect_still_rewrites() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("cargo test 2> /tmp/err.log", binary).is_some(),
            "stderr-only redirect must still rewrite"
        );
    }

    #[test]
    fn fd_dup_still_rewrites() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("cargo test 2>&1", binary).is_some(),
            "fd duplication (2>&1) must still rewrite"
        );
    }

    #[test]
    fn quoted_redirect_not_detected() {
        let binary = "/Users/test/.local/bin/lean-ctx";
        assert!(
            rewrite_candidate("echo 'output > file.txt' | grep output", binary).is_some(),
            "redirect inside quotes must not trigger skip"
        );
    }

    // --- has_stdout_file_redirect unit tests ---

    #[test]
    fn redirect_detection_basic() {
        use super::has_stdout_file_redirect;
        assert!(has_stdout_file_redirect("git status > files.txt"));
        assert!(has_stdout_file_redirect("git diff >> changes.log"));
        assert!(!has_stdout_file_redirect("git status"));
        assert!(!has_stdout_file_redirect("git status 2>/dev/null"));
        assert!(!has_stdout_file_redirect("git status > /dev/null"));
        assert!(!has_stdout_file_redirect("git status 2>&1"));
        assert!(!has_stdout_file_redirect("echo 'a > b'"));
        assert!(!has_stdout_file_redirect("echo \"a > b\""));
    }
}
