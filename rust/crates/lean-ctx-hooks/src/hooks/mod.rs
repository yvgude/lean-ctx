// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

pub mod agents;
pub mod governor_default;
pub mod project_pins;
pub mod setup_writer;
pub mod start_guard;
mod support;
pub(crate) use project_pins::strip_project_scoped_env_toml;

use agents::shared::{read_agent_text_config, report_unreadable_agent_config, write_agent_config};
use agents::{
    install_amp_hook, install_antigravity_cli_hook, install_antigravity_hook,
    install_claude_hook_config, install_claude_hook_scripts, install_claude_hook_with_mode,
    install_claude_permissions_allow_mcp, install_claude_permissions_deny_replace,
    install_claude_project_hooks, install_claude_statusline, install_cline_rules,
    install_codebuddy_hook_config, install_codebuddy_hook_scripts,
    install_codebuddy_hook_with_mode, install_codebuddy_permissions_deny_replace,
    install_codebuddy_project_hooks, install_codex_hook, install_codex_runtime_hook,
    install_copilot_hook, install_copilot_runtime_hook, install_crush_hook_with_mode,
    install_cursor_deny_hook, install_cursor_hook_config, install_cursor_hook_scripts,
    install_cursor_hook_with_mode, install_gemini_deny_hook, install_gemini_hook,
    install_gemini_hook_config, install_gemini_hook_scripts, install_grok_mcp,
    install_hermes_hook_with_mode, install_jetbrains_hook, install_kiro_hook,
    install_openclaw_hook, install_opencode_hook_with_mode, install_pi_hook_with_mode,
    install_qoder_hook_with_mode, install_qoder_runtime_hook_with_mode, install_vibe_hook,
    install_windsurf_hooks, install_windsurf_hooks_replace, install_windsurf_rules,
};
use lean_ctx::config_io::{
    ensure_dir_reported as ensure_state_dir, write_if_changed as write_file,
};
pub use lean_ctx::core::hook_mode::{
    HYBRID_AGENTS, HookMode, MCP_ONLY_AGENTS, REPLACE_AGENTS, claude_hides_native_search,
    is_supported_agent, recommend_hook_mode, replace_mode_chosen,
};
pub(crate) use lean_ctx::core::hook_mode::{mcp_server_env_json, mcp_server_env_pairs};
use support::{
    ensure_codex_hooks_enabled, install_codex_instruction_docs, install_named_json_server,
    upsert_lean_ctx_codex_hook_entries,
};

fn mcp_server_quiet_mode() -> bool {
    lean_ctx::core::runtime_flags::mcp_server_enabled()
        || lean_ctx::core::runtime_flags::quiet_enabled()
}

/// Agents whose global shell-hook artifacts embed the binary path / command
/// and therefore must be re-rendered after an update or on MCP server start so
/// they always point at the current binary. Each entry is gated on a detection
/// marker (see `hooks_installed_for`) so we never install hooks for an agent
/// the user never configured. The `refresh_covers_every_hybrid_agent` test
/// proves this list plus `REFRESH_EXEMPT_HYBRID_AGENTS` accounts for every
/// Hybrid agent, so a newly added agent can never silently regress.
const REFRESHABLE_HOOK_AGENTS: &[&str] = &[
    "claude", "cursor", "gemini", "codex", "windsurf", "copilot", "qoder", "qodercli",
];

/// Hybrid agents intentionally NOT auto-refreshed, with the reason each is safe
/// to skip. Refresh runs silently (including on every MCP server start), so it
/// must never spawn subprocesses or write project/cwd-relative files. Used by
/// the coverage test to prove every Hybrid agent has an explicit decision.
#[cfg(test)]
const REFRESH_EXEMPT_HYBRID_AGENTS: &[&str] = &[
    // Alias of `claude` — same global files, already refreshed via "claude".
    "claude-code",
    // Installer shells out to `pi install` (subprocess) — unsafe on every start.
    "pi",
    // OMP uses native MCP/rules files; it has no binary-embedding shell hook.
    "omp",
    // Write project/cwd-relative rules (.clinerules, .kiro/steering) — a silent
    // server-start refresh must not create files in the user's working dir.
    "cline",
    "roo",
    "kiro",
    // MCP-config / rules wiring only (no global binary-embedding shell-hook
    // script to keep current); refreshed by `setup --fix`, not on start.
    "antigravity",
    "antigravity-cli",
    "amp",
    "crush",
    "hermes",
    "opencode",
    "openclaw",
    "qwen",
    "trae",
    "amazonq",
    "verdent",
];

/// Silently refresh all hook scripts for agents that are already configured.
/// Called on MCP server start, once [`start_guard::may_refresh_at_start`]
/// allows it, to ensure hooks match the current binary version. Registry-driven: every Hybrid agent with a global
/// shell hook is covered (the rest are explicitly exempted, enforced by test).
///
/// `[setup] manage_hooks = false` turns this into a no-op (#1879): users who
/// hand-pick hook entries keep them, and only an explicit `setup`, `init` or
/// `doctor --fix` writes agent hook config.
pub fn refresh_installed_hooks() {
    if !lean_ctx::core::config::Config::load().setup.manage_hooks {
        tracing::debug!("hook refresh skipped: [setup] manage_hooks = false");
        return;
    }
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        return;
    };
    // A `cargo test` binary must never become the real account's hook (#2232).
    if refuses_transient_hook_binary(&home) {
        return;
    }
    // A newer lean-ctx wrote this setup (an update replaced the binary under a
    // still-running server or daemon): its setup stands.
    if let Some(newer) = setup_writer::newer_writer() {
        tracing::debug!("hook refresh skipped: setup written by newer lean-ctx {newer}");
        return;
    }
    setup_writer::record_if_newest();
    // An interrupted rule-mode update is finished first.
    governor_default::complete_pending(&home);
    // OpenCode is refreshed by `setup`, not here — except its native-tool
    // gates: "ask" refuses calls like a deny hook, and an update through a
    // package manager never reaches setup.
    agents::release_opencode_native_tool_gates(&home);
    for agent in REFRESHABLE_HOOK_AGENTS {
        if hooks_installed_for(agent, &home) {
            refresh_agent_hooks(agent, &home);
        }
    }
}

/// The hook mode in effect for `agent`, or `None` when no lean-ctx hook
/// artifacts are installed for it (global only). Used for coverage reporting.
pub fn installed_hook_mode(agent: &str, home: &std::path::Path) -> Option<HookMode> {
    hooks_installed_for(agent, home).then(|| recommend_hook_mode(agent))
}

/// True when LeanCTX installs tool hooks into `agent` (not only MCP, rules or
/// a plugin): the agents `hooks_installed_for` can find.
pub fn has_tool_hooks(agent: &str) -> bool {
    matches!(
        agent,
        "claude"
            | "codebuddy"
            | "cursor"
            | "gemini"
            | "codex"
            | "windsurf"
            | "copilot"
            | "qoder"
            | "qodercli"
            | "kiro"
            | "cline"
    )
}

/// True when `agent` already has lean-ctx hook artifacts on disk (global only).
fn hooks_installed_for(agent: &str, home: &std::path::Path) -> bool {
    match agent {
        "claude" => {
            let dir = lean_ctx::core::editor_registry::claude_state_dir(home);
            dir.join("hooks/lean-ctx-rewrite.sh").exists()
                || file_contains_lean_ctx(&dir.join("settings.json"))
        }
        "codebuddy" => {
            let dir = lean_ctx::core::editor_registry::codebuddy_state_dir(home);
            dir.join("hooks/lean-ctx-rewrite.sh").exists()
                || file_contains_lean_ctx(&dir.join("settings.json"))
        }
        "cursor" => {
            home.join(".cursor/hooks/lean-ctx-rewrite.sh").exists()
                || file_contains_lean_ctx(&home.join(".cursor/hooks.json"))
        }
        "gemini" => {
            home.join(".gemini/hooks/lean-ctx-rewrite-gemini.sh")
                .exists()
                || home.join(".gemini/hooks/lean-ctx-hook-gemini.sh").exists()
        }
        "codex" => {
            let dir =
                lean_ctx::core::home::resolve_codex_dir().unwrap_or_else(|| home.join(".codex"));
            dir.join("hooks/lean-ctx-rewrite-codex.sh").exists()
                || file_contains_lean_ctx(&dir.join("hooks.json"))
        }
        "windsurf" => file_contains_lean_ctx(&home.join(".codeium/windsurf/hooks.json")),
        "copilot" => {
            // User-level Copilot hooks live under ~/.copilot/hooks (#381);
            // ~/.github/hooks is the pre-#381 legacy location.
            file_contains_lean_ctx(&home.join(".copilot/hooks/hooks.json"))
                || file_contains_lean_ctx(&home.join(".github/hooks/hooks.json"))
        }
        "qoder" | "qodercli" => file_contains_lean_ctx(&home.join(".qoder/settings.json")),
        "kiro" => agents::kiro_cline_hooks::kiro_hook_installed(home),
        "cline" => agents::kiro_cline_hooks::cline_hook_installed(home),
        _ => false,
    }
}

/// Re-render the hook artifacts for an already-configured agent. Only calls
/// narrow, subprocess-free, global installers (never the full agent setup).
/// Mode-aware: preserves Replace-mode deny artifacts (permissions.deny, deny
/// hooks) so an MCP server restart never downgrades Replace → Hybrid.
fn refresh_agent_hooks(agent: &str, home: &std::path::Path) {
    if agents::governor_hosts::refresh_if_installed(agent, home) {
        return;
    }
    let mode = recommend_hook_mode(agent);
    match agent {
        "claude" => {
            install_claude_hook_scripts(home);
            install_claude_hook_config(home);
            // The value status line shipped in 3.10.3 but was only written by
            // `init --agent claude`, so every existing install missed it.
            install_claude_statusline(home);
            if claude_hides_native_search(mode) {
                install_claude_permissions_deny_replace(home);
            }
        }
        "codebuddy" => {
            install_codebuddy_hook_scripts(home);
            install_codebuddy_hook_config(home);
            if claude_hides_native_search(mode) {
                install_codebuddy_permissions_deny_replace(home, mode);
            }
        }
        "cursor" => {
            install_cursor_hook_scripts(home);
            install_cursor_hook_config(home);
            if mode == HookMode::Replace {
                install_cursor_deny_hook(true);
            }
        }
        "gemini" => {
            install_gemini_hook_scripts(home);
            install_gemini_hook_config(home);
            if mode == HookMode::Replace {
                install_gemini_deny_hook(home);
            }
        }
        "codex" => install_codex_runtime_hook(),
        "windsurf" => {
            if mode == HookMode::Replace {
                install_windsurf_hooks_replace(home);
            } else {
                install_windsurf_hooks(home);
            }
        }
        "copilot" => install_copilot_runtime_hook(true),
        "qoder" | "qodercli" => install_qoder_runtime_hook_with_mode(mode),
        _ => {}
    }
}

fn file_contains_lean_ctx(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|c| c.contains("lean-ctx"))
}

/// Resolve the lean-ctx binary to an **absolute** path for generated hook
/// commands and MCP server entries.
///
/// Agent hooks (Codex, Cursor, Claude, Gemini, Antigravity, …) are executed by
/// the host under a plain non-login shell (`sh -c …`) whose `PATH` is not
/// guaranteed to contain the install dir (e.g. `/usr/local/bin`). A bare
/// `lean-ctx` therefore fails with exit code 127 (#367). Always emitting the
/// resolved absolute path makes hook execution deterministic and matches what
/// MCP setup (`setup/mcp.rs`) and `doctor` already do. Existing configs with a
/// bare command are rewritten on the next `lean-ctx init` / `doctor` run.
///
/// Kept strictly absolute — also used for MCP server `command` fields, which
/// hosts spawn **directly** (no shell), so `$HOME/...` forms would break
/// there. Shell-executed hook commands go through
/// [`resolve_hook_command_binary`], which honors the portable override (#708).
fn resolve_binary_path() -> String {
    lean_ctx::core::portable_binary::resolve_agent_binary()
}

/// Binary token for **shell-executed** hook commands (`<binary> hook rewrite`
/// in Claude/Cursor/Gemini/… hook configs and generated `#!/bin/sh` scripts).
///
/// Portable override (#708): `LEAN_CTX_HOOK_BINARY` env, then config
/// `hook_binary`, is emitted **verbatim** — for settings files synced across
/// machines with different usernames (`$HOME/.local/bin/lean-ctx`). Hook
/// hosts run these commands through a shell, so the variable expands at
/// execution time; `doctor` accepts the override as current, so
/// `init`/`--fix`/`update` stop rewriting synced files. MCP registrations
/// and autostart units keep the absolute path (no shell there).
fn resolve_hook_command_binary() -> String {
    if let Some(portable) = lean_ctx::core::portable_binary::hook_binary_override() {
        return portable;
    }
    resolve_binary_path()
}

/// True (and logged) when the hook binary this process would write is a
/// transient cargo artifact and `home` is the real account home (#2232).
pub(crate) fn refuses_transient_hook_binary(home: &std::path::Path) -> bool {
    lean_ctx::core::portable_binary::refuses_transient_binary_for_home(
        &resolve_hook_command_binary(),
        home,
    )
}

fn resolve_binary_path_for_bash() -> String {
    if let Some(portable) = lean_ctx::core::portable_binary::hook_binary_override() {
        return portable;
    }
    to_bash_compatible_path(&resolve_binary_path())
}

/// Shell-quotes a binary token for generated `#!/bin/sh` wrappers and
/// `LEAN_CTX_BIN=` assignments (#719). Double quotes keep `$HOME`-style
/// portable overrides (#708) expanding at execution time while paths with
/// spaces survive word splitting (npm installs under
/// `C:\Users\First Last\AppData\…`). `"` and `` ` `` are escaped; `$` stays
/// active on purpose — portable forms rely on it.
pub(crate) fn shell_quoted_binary(binary: &str) -> String {
    let escaped = binary.replace('"', "\\\"").replace('`', "\\`");
    format!("\"{escaped}\"")
}

/// The binary token of a shell-executed hook command: double-quoted (as
/// `shell_quoted_binary`) when it contains whitespace or a shell
/// metacharacter, verbatim otherwise. An npm install under
/// `C:/Users/…/AppData/Local/Author Software/…` or a home like
/// `/Users/First Last` would otherwise be split at the space and the host
/// would try to run `C:/Users/…/Author`. Plain paths stay byte-identical, so
/// existing configs are not rewritten.
pub fn hook_binary_token(binary: &str) -> String {
    let already_quoted = binary.len() >= 2 && binary.starts_with('"') && binary.ends_with('"');
    let needs_quotes = binary.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '&' | '(' | ')' | ';' | '|' | '<' | '>' | '\'' | '"' | '`'
            )
    });
    if needs_quotes && !already_quoted {
        shell_quoted_binary(binary)
    } else {
        binary.to_string()
    }
}

/// `<binary> hook <action>` for a shell-executed hook command, with the
/// binary quoted when needed ([`hook_binary_token`]).
pub fn hook_shell_command(binary: &str, action: &str) -> String {
    format!("{} hook {action}", hook_binary_token(binary))
}

/// A Claude Code command-hook object for the shell command line `command`.
///
/// On Windows Claude Code runs a shell-form hook in Git Bash, or in
/// PowerShell when Git Bash is not installed. PowerShell prints a quoted
/// program path instead of running it, and an unquoted path with a space is
/// split, so neither form works there for a binary whose path holds a space.
/// For such a (quoted) binary the hook uses exec form instead:
/// `command` is the executable and `args` its argument vector, spawned
/// without a shell. Every other command, and every command elsewhere, keeps
/// the shell form unchanged.
pub fn claude_command_hook(command: &str) -> serde_json::Value {
    claude_command_hook_for(command, cfg!(windows))
}

pub(crate) fn claude_command_hook_for(command: &str, windows: bool) -> serde_json::Value {
    if windows
        && let Some((program, rest)) = split_quoted_program(command)
        && !program.contains(['$', '%'])
    {
        let args: Vec<&str> = rest.split_whitespace().collect();
        return serde_json::json!({ "type": "command", "command": program, "args": args });
    }
    serde_json::json!({ "type": "command", "command": command })
}

/// Splits `"<program>" <rest>` (as written by [`shell_quoted_binary`]) into
/// the unescaped program and the rest of the line.
fn split_quoted_program(command: &str) -> Option<(String, &str)> {
    let rest = command.strip_prefix('"')?;
    let mut program = String::new();
    let mut chars = rest.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some((_, next @ ('"' | '`'))) => program.push(next),
                Some((_, next)) => {
                    program.push('\\');
                    program.push(next);
                }
                None => program.push('\\'),
            },
            '"' => return Some((program, &rest[i + 1..])),
            _ => program.push(c),
        }
    }
    None
}

/// True for a lean-ctx hook command whose binary path holds whitespace but is
/// not quoted (`C:/…/Author Software/…/lean-ctx.exe hook observe`): the host
/// shell splits it at the space and the hook never runs. Written by
/// installers before 3.12.3; `init`/`update`/`doctor --fix` replace it.
pub fn is_split_hook_command(command: &str) -> bool {
    let command = command.trim_start();
    if command.starts_with(['"', '\'']) {
        return false;
    }
    let Some((program, _)) = command.split_once(" hook ") else {
        return false;
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    program.chars().any(char::is_whitespace)
        && (name.eq_ignore_ascii_case("lean-ctx") || name.eq_ignore_ascii_case("lean-ctx.exe"))
}

/// True when any `command` string in the JSON document `content` is a split
/// lean-ctx hook command ([`is_split_hook_command`]).
pub fn content_has_split_hook_command(content: &str) -> bool {
    fn walk(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(object) => {
                object
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_split_hook_command)
                    || object.values().any(walk)
            }
            serde_json::Value::Array(array) => array.iter().any(walk),
            _ => false,
        }
    }
    lean_ctx::core::jsonc::parse_jsonc(content).is_ok_and(|value| walk(&value))
}

/// The command line a host hook entry runs: the `command` string for shell
/// form, or `"<command>" <args…>` for exec form (`args` present). `None`
/// when the entry has no string `command`.
pub fn hook_command_line(hook: &serde_json::Value) -> Option<String> {
    let command = hook.get("command")?.as_str()?;
    let Some(args) = hook.get("args").and_then(serde_json::Value::as_array) else {
        return Some(command.to_string());
    };
    let mut line = shell_quoted_binary(command);
    for arg in args {
        line.push(' ');
        line.push_str(arg.as_str()?);
    }
    Some(line)
}

/// #719: true when an existing generated wrapper references a portable binary
/// form (`$HOME/…`, `${HOME}/…`, `%USERPROFILE%\…`) that resolves to an
/// existing binary on THIS machine. Such a wrapper is healthy and must not be
/// re-stamped with a machine-absolute path: on multi-machine synced setups
/// (Dropbox'd `~/.claude`, different usernames) a heal on the machine WITHOUT
/// the portable override would otherwise bake its absolute path into the
/// wrapper, and every new session on the peer machine dies mid tool call with
/// no surfaced error.
fn wrapper_is_portable_and_working(path: &std::path::Path, home: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .is_ok_and(|content| wrapper_content_is_portable_and_working(&content, home))
}

pub fn wrapper_content_is_portable_and_working(content: &str, home: &std::path::Path) -> bool {
    let Some(token) = wrapper_binary_token(content) else {
        return false;
    };
    if !(token.contains("$HOME") || token.contains("${HOME}") || token.contains("%USERPROFILE%")) {
        return false;
    }
    let home_s = home.to_string_lossy();
    let expanded = token
        .replace("${HOME}", &home_s)
        .replace("$HOME", &home_s)
        .replace("%USERPROFILE%", &home_s);
    std::path::Path::new(&from_bash_to_native_path(&expanded)).exists()
}

/// Extracts the binary token from a generated wrapper script: the
/// `LEAN_CTX_BIN=` assignment (rewrite scripts) or the `exec <binary> hook …`
/// line (native wrappers) — quoted or bare.
pub fn wrapper_binary_token(content: &str) -> Option<String> {
    for line in content.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("LEAN_CTX_BIN=") {
            let rest = rest.trim();
            let tok = rest
                .strip_prefix('"')
                .map_or(rest, |r| r.split('"').next().unwrap_or_default());
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
        if let Some(rest) = t.strip_prefix("exec ") {
            let rest = rest.trim();
            let tok = match rest.strip_prefix('"') {
                Some(r) => r.split('"').next().unwrap_or_default().to_string(),
                None => rest
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            };
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    None
}

/// Writes a generated hook wrapper unless the portable override is unset AND
/// the existing file already carries a working portable reference (#719) —
/// healing must never replace a synced portable wrapper with a
/// machine-absolute path.
fn write_wrapper_file(path: &std::path::Path, content: &str, home: &std::path::Path) {
    if lean_ctx::core::portable_binary::hook_binary_override().is_none()
        && wrapper_is_portable_and_working(path, home)
    {
        return;
    }
    write_file(path, content);
}

pub fn to_bash_compatible_path(path: &str) -> String {
    let path = match lean_ctx::core::pathutil::strip_verbatim_str(path) {
        Some(stripped) => stripped,
        None => path.replace('\\', "/"),
    };
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        let drive = (path.as_bytes()[0] as char).to_ascii_lowercase();
        format!("/{drive}{}", &path[2..])
    } else {
        path
    }
}

/// Convert a Unix/MSYS-style path (`/c/Users/...`) back to native Windows
/// format (`C:/Users/...`). No-op for paths that don't match the pattern.
pub fn from_bash_to_native_path(path: &str) -> String {
    lean_ctx::core::pathutil::normalize_tool_path(path)
}

/// Normalize paths from any client format to a consistent OS-native form.
/// Delegates to `core::pathutil` so `core` crates do not depend on `hooks`.
pub fn normalize_tool_path(path: &str) -> String {
    lean_ctx::core::pathutil::normalize_tool_path(path)
}

pub fn generate_rewrite_script(binary: &str) -> String {
    let case_pattern = lean_ctx_ext::rewrite_registry::bash_case_pattern();
    // #719: assignment + rewritten command carry the binary quoted, so
    // portable `$HOME/…` overrides expand at exec time and paths with spaces
    // survive word splitting.
    let quoted_binary = shell_quoted_binary(binary);
    format!(
        r#"#!/usr/bin/env bash
# lean-ctx PreToolUse hook — rewrites bash commands to lean-ctx equivalents
set -euo pipefail

LEAN_CTX_BIN={quoted_binary}

INPUT=$(cat)
TOOL=$(echo "$INPUT" | grep -oE '"tool_name":"([^"\\]|\\.)*"' | head -1 | sed 's/^"tool_name":"//;s/"$//' | sed 's/\\"/"/g;s/\\\\/\\/g')

case "$TOOL" in
  Bash|bash|PowerShell|powershell) ;;
  *) exit 0 ;;
esac

CMD=$(echo "$INPUT" | grep -oE '"command":"([^"\\]|\\.)*"' | head -1 | sed 's/^"command":"//;s/"$//' | sed 's/\\"/"/g;s/\\\\/\\/g')

if [ -z "$CMD" ] || echo "$CMD" | grep -qE "^(lean-ctx |\"?$LEAN_CTX_BIN\"? )"; then
  exit 0
fi

# Skip multi-line commands: the grep/sed extraction above does not decode
# JSON \n into real newlines, so lean-ctx -c would receive fused lines (#787).
if printf '%s' "$CMD" | grep -qF '\n'; then exit 0; fi

case "$CMD" in
  {case_pattern})
    # Shell-escape then JSON-escape (two passes)
    SHELL_ESC=$(printf '%s' "$CMD" | sed 's/\\/\\\\/g;s/"/\\"/g')
    REWRITE="\"$LEAN_CTX_BIN\" -c \"$SHELL_ESC\""
    JSON_CMD=$(printf '%s' "$REWRITE" | sed 's/\\/\\\\/g;s/"/\\"/g')
    # No permissionDecision: the host's permission flow decides on the rewrite.
    printf '{{"hookSpecificOutput":{{"hookEventName":"PreToolUse","updatedInput":{{"command":"%s"}}}}}}' "$JSON_CMD"
    ;;
  *) exit 0 ;;
esac
"#
    )
}

pub fn generate_compact_rewrite_script(binary: &str) -> String {
    let case_pattern = lean_ctx_ext::rewrite_registry::bash_case_pattern();
    let quoted_binary = shell_quoted_binary(binary);
    format!(
        r#"#!/usr/bin/env bash
# lean-ctx hook — rewrites shell commands
set -euo pipefail
LEAN_CTX_BIN={quoted_binary}
INPUT=$(cat)
CMD=$(echo "$INPUT" | grep -oE '"command":"([^"\\]|\\.)*"' | head -1 | sed 's/^"command":"//;s/"$//' | sed 's/\\"/"/g;s/\\\\/\\/g' 2>/dev/null || echo "")
if [ -z "$CMD" ] || echo "$CMD" | grep -qE "^(lean-ctx |\"?$LEAN_CTX_BIN\"? )"; then exit 0; fi
if printf '%s' "$CMD" | grep -qF '\n'; then exit 0; fi
case "$CMD" in
  {case_pattern})
    SHELL_ESC=$(printf '%s' "$CMD" | sed 's/\\/\\\\/g;s/"/\\"/g')
    REWRITE="\"$LEAN_CTX_BIN\" -c \"$SHELL_ESC\""
    JSON_CMD=$(printf '%s' "$REWRITE" | sed 's/\\/\\\\/g;s/"/\\"/g')
    printf '{{"hookSpecificOutput":{{"hookEventName":"PreToolUse","updatedInput":{{"command":"%s"}}}}}}' "$JSON_CMD" ;;
  *) exit 0 ;;
esac
"#
    )
}

const REDIRECT_SCRIPT_CLAUDE: &str = r"#!/usr/bin/env bash
# lean-ctx PreToolUse hook — all native tools pass through
# Read/Grep/ListFiles are allowed so Edit (which requires native Read) works.
# The MCP instructions guide the AI to prefer ctx_read/ctx_search/ctx_tree.
exit 0
";

const REDIRECT_SCRIPT_GENERIC: &str = r"#!/usr/bin/env bash
# lean-ctx hook — all native tools pass through
exit 0
";

pub fn hybrid_rules_content() -> String {
    use lean_ctx::core::rules_canonical;
    format!(
        "{start}\n<!-- version: {version} -->\n\n\
# lean-ctx \u{2014} Hybrid Mode (MCP reads + CLI commands)\n\n\
{bullets}\n\n\
{never}\n\n\
{end}",
        start = rules_canonical::START_MARK,
        version = rules_canonical::RULES_VERSION,
        bullets = rules_canonical::BULLETS,
        never = rules_canonical::NEVER,
        end = rules_canonical::END_MARK,
    )
}

pub fn replace_rules_content() -> String {
    use lean_ctx::core::rules_canonical;
    format!(
        "{start}\n<!-- version: {version} -->\n\n\
# lean-ctx \u{2014} Replace Mode (native tools denied)\n\n\
Native Read/Grep/Glob/Bash are denied by policy. Use ONLY ctx_* MCP tools:\n\
- ctx_read for ALL file reads (cached, 10 modes, unchanged full/auto re-reads ~13 tokens)\n\
- ctx_shell for ALL shell commands (95+ compression patterns)\n\
- ctx_search instead of Grep/rg (compact results)\n\
- ctx_tree instead of ls/find (compact directory maps)\n\
- ctx_glob instead of Glob (file pattern matching)\n\n\
Do NOT attempt native Read, Grep, Glob, or Bash \u{2014} they will be denied.\n\n\
{end}",
        start = rules_canonical::START_MARK,
        version = rules_canonical::RULES_VERSION,
        end = rules_canonical::END_MARK,
    )
}

pub fn install_project_rules() {
    install_project_rules_for_agents(&[]);
}

/// Install project rules, optionally scoped to specific agents.
/// If `agents` is empty, installs for all agents (legacy behavior).
pub fn install_project_rules_for_agents(agents: &[&str]) {
    if lean_ctx::core::config::Config::load().rules_scope_effective()
        == lean_ctx::core::config::RulesScope::Global
    {
        return;
    }

    let cwd = std::env::current_dir().unwrap_or_default();

    if !is_inside_git_repo(&cwd) {
        eprintln!(
            "  Skipping project files: not inside a git repository.\n  \
             Run this command from your project root to create CLAUDE.md / AGENTS.md."
        );
        return;
    }

    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    if cwd == home {
        eprintln!(
            "  Skipping project files: current directory is your home folder.\n  \
             Run this command from a project directory instead."
        );
        return;
    }

    let all = agents.is_empty();
    let wants = |name: &str| all || agents.iter().any(|a| a.eq_ignore_ascii_case(name));

    ensure_project_agents_integration(&cwd);

    if wants("cursor") || wants("windsurf") {
        let cursorrules = cwd.join(".cursorrules");
        let result = read_agent_text_config(&cursorrules).and_then(|base| {
            let mut existing = base.clone();
            if existing.contains("lean-ctx") {
                return Ok(false);
            }
            if cursorrules.exists() {
                if !existing.ends_with('\n') {
                    existing.push('\n');
                }
                existing.push('\n');
            }
            existing.push_str(&cursorrules_content());
            write_agent_config(&cursorrules, &base, &existing)
        });
        report_project_file(result, "Created/updated .cursorrules in project root.");
    }

    if wants("claude") {
        // GL #555: project rules files without `paths:` frontmatter load
        // unconditionally every session and stacked on top of the global
        // CLAUDE.md block (12k+ token memory footprints in the field). The
        // AGENTS.md block + on-demand skill carry the same guidance, so the
        // lean-ctx-owned copy is removed instead of refreshed.
        // A3: text a user added outside the lean-ctx markers survives.
        let claude_rules_file = cwd.join(".claude").join("rules").join("lean-ctx.md");
        if let Some(line) = lean_ctx::core::rules_dedup::retire_rules_file(&claude_rules_file)
            && !mcp_server_quiet_mode()
        {
            eprintln!(
                "{line} (always-loaded duplicate of .claude/rules; AGENTS.md block + skill replace it)."
            );
        }

        install_claude_project_hooks(&cwd);
    }

    if wants("codebuddy") {
        let codebuddy_rules_file = cwd.join(".codebuddy").join("rules").join("lean-ctx.md");
        if let Some(line) = lean_ctx::core::rules_dedup::retire_rules_file(&codebuddy_rules_file)
            && !mcp_server_quiet_mode()
        {
            eprintln!("{line} (always-loaded duplicate; CODEBUDDY.md block + skill replace it).");
        }

        install_codebuddy_project_hooks(&cwd);
    }

    if wants("kiro") {
        let kiro_dir = cwd.join(".kiro");
        if kiro_dir.exists() {
            let steering_dir = kiro_dir.join("steering");
            let steering_file = steering_dir.join("lean-ctx.md");
            if !steering_file.exists()
                || !std::fs::read_to_string(&steering_file)
                    .unwrap_or_default()
                    .contains("lean-ctx")
            {
                let _ = std::fs::create_dir_all(&steering_dir);
                write_file(&steering_file, &kiro_steering_content());
                if !mcp_server_quiet_mode() {
                    eprintln!("Created .kiro/steering/lean-ctx.md (Kiro steering).");
                }
            }
        }
    }

    if wants("copilot") || wants("vscode") {
        ensure_copilot_instructions(&cwd);
        ensure_vscode_instruction_files_setting(&cwd);
    }
}

const PROJECT_LEAN_CTX_MD_MARKER: &str =
    lean_ctx::core::rules_canonical::PROJECT_LEAN_CTX_OWNED_MARKER;
const PROJECT_LEAN_CTX_MD: &str = "LEAN-CTX.md";
const PROJECT_AGENTS_MD: &str = "AGENTS.md";
// The AGENTS.md pointer block keeps its own marker pair, independent of the
// dedicated rules-file `START_MARK`: pointer-only files must not be counted as
// duplicate lean-ctx sources (doctor overhead, #684).
const AGENTS_BLOCK_START: &str = lean_ctx::core::rules_canonical::AGENTS_BLOCK_START;
const AGENTS_BLOCK_END: &str = lean_ctx::core::rules_canonical::AGENTS_BLOCK_END;

fn ensure_project_agents_integration(cwd: &std::path::Path) {
    let lean_ctx_md = cwd.join(PROJECT_LEAN_CTX_MD);
    // Longform (#578): LEAN-CTX.md is opened on demand via the AGENTS.md
    // pointer, never auto-loaded, so it carries the verbose teaching profile.
    let desired = format!(
        "{PROJECT_LEAN_CTX_MD_MARKER}\n{}\n",
        lean_ctx::rules_inject::rules_longform_markdown()
    );

    if !lean_ctx_md.exists() {
        write_file(&lean_ctx_md, &desired);
    } else if std::fs::read_to_string(&lean_ctx_md)
        .unwrap_or_default()
        .contains(PROJECT_LEAN_CTX_MD_MARKER)
    {
        let current = std::fs::read_to_string(&lean_ctx_md).unwrap_or_default();
        let version_str = format!(
            "<!-- version: {} -->",
            lean_ctx::core::rules_canonical::RULES_VERSION
        );
        if !current.contains(&version_str) {
            write_file(&lean_ctx_md, &desired);
        }
    }

    // No `@` import: Claude Code expands `@file` references inline at session
    // start, so pointing at LEAN-CTX.md re-loaded the full ruleset into every
    // session on top of this block (GL #555). The block is self-contained;
    // the full ruleset stays in LEAN-CTX.md for on-demand reading.
    let block = format!(
        "{AGENTS_BLOCK_START}\n\
## lean-ctx\n\n\
lean-ctx is active — the MCP tools replace native equivalents.\n\
Full rules: {PROJECT_LEAN_CTX_MD} (open on demand — do not auto-load).\n\
{AGENTS_BLOCK_END}\n"
    );

    let agents_md = cwd.join(PROJECT_AGENTS_MD);
    if !agents_md.exists() {
        let content = format!("# Agent Instructions\n\n{block}");
        report_project_file(
            write_agent_config(&agents_md, "", &content),
            "Created AGENTS.md in project root (lean-ctx reference only).",
        );
        return;
    }

    let existing = match read_agent_text_config(&agents_md) {
        Ok(existing) => existing,
        Err(error) => return report_unreadable_agent_config("Project", &error),
    };

    // Marker checks are line-based (GL #1158): a prose mention of the marker
    // (as this repo's own AGENTS.md carries) must not trigger block surgery.
    let has_start = lean_ctx::marked_block::contains_marker_line(&existing, AGENTS_BLOCK_START);

    if existing.contains("CLI-first Token Optimization for Pi") && !has_start {
        let content = format!("# Agent Instructions\n\n{block}");
        if let Err(error) = write_agent_config(&agents_md, &existing, &content) {
            report_unreadable_agent_config("Project", &error);
        }
        return;
    }

    if lean_ctx::marked_block::block_span(&existing, AGENTS_BLOCK_START, AGENTS_BLOCK_END).is_some()
    {
        let updated = lean_ctx::marked_block::replace_marked_block(
            &existing,
            AGENTS_BLOCK_START,
            AGENTS_BLOCK_END,
            &block,
        );
        if let Err(error) = write_agent_config(&agents_md, &existing, &updated) {
            report_unreadable_agent_config("Project", &error);
        }
        return;
    }

    // A half-deleted block (start line only) gets a complete one beside it.
    if !has_start && existing.contains("lean-ctx") && existing.contains(PROJECT_LEAN_CTX_MD) {
        return;
    }

    let mut out = existing.clone();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&block);
    report_project_file(
        write_agent_config(&agents_md, &existing, &out),
        "Updated AGENTS.md (added lean-ctx reference block).",
    );
}

/// Prints `done` only after a file really changed, or why it did not.
fn report_project_file(result: Result<bool, String>, done: &str) {
    match result {
        Ok(true) if !mcp_server_quiet_mode() => eprintln!("{done}"),
        Ok(_) => {}
        Err(error) => report_unreadable_agent_config("Project", &error),
    }
}

/// #555: VS Code Copilot Chat auto-applies `.github/copilot-instructions.md` to
/// every request, but `init --agent copilot` previously wrote only a weak
/// AGENTS.md pointer — Claude-family models then ignored the lean-ctx tool
/// mapping while GPT-5.x mostly followed it. Write the strong dedicated ruleset
/// into a `<!-- lean-ctx-rules -->` marked block so it merges idempotently and
/// never clobbers the user's own instructions.
fn ensure_copilot_instructions(cwd: &std::path::Path) {
    let path = cwd.join(".github").join("copilot-instructions.md");
    let block = lean_ctx::rules_inject::rules_dedicated_markdown();
    let start = lean_ctx::core::rules_canonical::START_MARK;
    let end = lean_ctx::core::rules_canonical::END_MARK;
    let owned = format!("{}\n", block.trim_end());

    let existing = match read_agent_text_config(&path) {
        Ok(existing) => existing,
        Err(error) => return report_unreadable_agent_config("Copilot", &error),
    };
    let desired = if existing.trim().is_empty() {
        owned
    } else if existing.contains(start) {
        // Refresh our block; keep any surrounding user-authored content.
        let user = lean_ctx::marked_block::remove_content(&existing, start, end);
        if user.trim().is_empty() {
            owned
        } else {
            format!("{}\n\n{}\n", user.trim_end(), block.trim_end())
        }
    } else {
        // User-authored file with no lean-ctx block yet: append ours once.
        format!("{}\n\n{}\n", existing.trim_end(), block.trim_end())
    };

    report_project_file(
        write_agent_config(&path, &existing, &desired),
        "Created/updated .github/copilot-instructions.md (Copilot/VS Code rules).",
    );
}

/// #555 safety net: VS Code applies instruction files when
/// `github.copilot.chat.codeGeneration.useInstructionFiles` is on (the default).
/// A user or org policy may have disabled it globally, so pin it on for this
/// project. Set only when the key is absent — an explicit user value is honoured.
fn ensure_vscode_instruction_files_setting(cwd: &std::path::Path) {
    const KEY: &str = "github.copilot.chat.codeGeneration.useInstructionFiles";
    let path = cwd.join(".vscode").join("settings.json");

    // Never clobber an unreadable, unparseable or non-object settings file.
    let Ok(existing) = read_agent_text_config(&path) else {
        return;
    };
    let mut json = if existing.trim().is_empty() {
        serde_json::json!({})
    } else {
        match lean_ctx::core::jsonc::parse_jsonc(&existing) {
            Ok(v) if v.is_object() => v,
            _ => return,
        }
    };
    let Some(obj) = json.as_object_mut() else {
        return;
    };
    if obj.contains_key(KEY) {
        return;
    }
    obj.insert(KEY.to_string(), serde_json::Value::Bool(true));

    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let Ok(formatted) = serde_json::to_string_pretty(&json) else {
        return;
    };
    if write_agent_config(&path, &existing, &formatted).is_ok() && !mcp_server_quiet_mode() {
        eprintln!("Set {KEY} in .vscode/settings.json.");
    }
}

/// Compact pointer only (#578): Cursor already auto-loads the canonical full
/// ruleset from `~/.cursor/rules/lean-ctx.mdc`, so a project `.cursorrules`
/// that repeats it bills the same guidance twice in every session.
pub fn cursorrules_content() -> String {
    let start = lean_ctx::core::rules_canonical::START_MARK;
    let end = lean_ctx::core::rules_canonical::END_MARK;
    let version = lean_ctx::core::rules_canonical::RULES_VERSION;
    format!(
        "{start}\n<!-- version: {version} -->\n\n\
# lean-ctx\n\n\
{bullets}\n\n\
{never}\n\
Full rules: ~/.cursor/rules/lean-ctx.mdc (auto-loaded) \u{2014} do not duplicate here.\n\
{end}",
        bullets = lean_ctx::core::rules_canonical::BULLETS,
        never = lean_ctx::core::rules_canonical::NEVER,
    )
}

pub fn kiro_steering_content() -> String {
    use lean_ctx::core::rules_canonical;
    format!(
        "---\n\
inclusion: always\n\
---\n\n\
# LeanCTX — Context Gateway for AI agents\n\n\
{start}\n\
<!-- version: {version} -->\n\n\
The workspace has the `lean-ctx` MCP server installed. \
You MUST prefer lean-ctx tools over native equivalents for token efficiency and caching.\n\n\
{bullets}\n\n\
{never}\n\n\
## When to use native Kiro tools instead\n\n\
- `fsWrite` / `fsAppend` \u{2014} always use native (lean-ctx doesn't write files)\n\
- `strReplace` \u{2014} always use native (precise string replacement)\n\
- `semanticRename` / `smartRelocate` \u{2014} always use native (IDE integration)\n\
- `getDiagnostics` \u{2014} always use native (language server diagnostics)\n\
- `deleteFile` \u{2014} always use native\n\
- Glob \u{2014} always use native glob\n\n\
{end}",
        start = rules_canonical::START_MARK,
        version = rules_canonical::RULES_VERSION,
        bullets = rules_canonical::BULLETS,
        never = rules_canonical::NEVER,
        end = rules_canonical::END_MARK,
    )
}
/// #281: whether the hooks layer may register the lean-ctx MCP server in an
/// agent's config. Honors `[setup] auto_update_mcp`. Hooks, rules and skills
/// still install when this is `false` — only the MCP-server writes are gated, so
/// MCP-disabled environments stay free of MCP entries. Centralised here so every
/// per-agent writer shares one source of truth (the shared JSON writer in
/// `support.rs` enforces the same gate for `mcpServers`-style agents).
pub(crate) fn should_register_mcp() -> bool {
    lean_ctx::core::config::Config::load()
        .setup
        .should_update_mcp()
}

pub fn install_agent_hook(agent: &str, global: bool) {
    install_agent_hook_with_mode(agent, global, HookMode::Mcp);
}

pub fn install_agent_hook_with_mode(agent: &str, global: bool, mode: HookMode) {
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    // A governor setup stays a governor setup; `init --mode <standard>`
    // reverts it first (cli::init_cmd).
    if agents::governor_hosts::refresh_if_installed(agent, &home) {
        return;
    }
    match agent {
        "claude" | "claude-code" => install_claude_hook_with_mode(global, mode),
        "codebuddy" => install_codebuddy_hook_with_mode(global, mode),
        "cursor" => install_cursor_hook_with_mode(global, mode),
        "gemini" => {
            install_gemini_hook();
            if mode == HookMode::Replace {
                install_gemini_deny_hook(&home);
            }
            // Google is transitioning Gemini CLI → Antigravity CLI (`agy`), and
            // `gemini` setup also configures the Antigravity CLI MCP target. The
            // hooks must follow: `agy` reads hooks only from its plugin dir
            // (`~/.gemini/config/plugins/lean-ctx`), never from the legacy
            // `~/.gemini/settings.json`, so install the plugin too (#284).
            install_antigravity_cli_hook();
        }
        "grok" | "grok-build" => install_grok_mcp(),
        "antigravity" => install_antigravity_hook(),
        "antigravity-cli" => install_antigravity_cli_hook(),
        "augment" => install_mcp_json_agent(
            "Augment CLI",
            "~/.augment/settings.json",
            &lean_ctx::core::editor_registry::augment_cli_settings_path(&home),
        ),
        "codex" => {
            install_codex_hook();
        }
        "windsurf" => {
            install_windsurf_rules(global);
            if mode == HookMode::Replace {
                install_windsurf_hooks_replace(&home);
            }
        }
        "cline" => {
            install_cline_rules(global);
            agents::install_cline_runtime_hook(&home);
        }
        "roo" => install_cline_rules(global),
        "copilot" | "vscode" => install_copilot_hook(global),
        // VS Code Insiders needs no hook install of its own: the MCP entry in
        // its separate `Code - Insiders/User/mcp.json` is written by the
        // editor-registry writer (GH #694), and the Copilot hook layer is
        // user-global (`~/.copilot`), already covered by copilot/vscode.
        // Command Code has no hook surface either; shadow mode rides on the
        // MCP entry's `instructions` field written by the same writer.
        // CodeWhale (#1402) has no hook surface lean-ctx can honestly drive:
        // its hooks are TUI-only and use observer/steering semantics, not the
        // pre-tool rewrite/deny contract our scripts assume. MCP registration
        // is handled by the editor-registry writer via `configure_agent_mcp`,
        // which honours the `servers` / `mcpServers` root the user already has
        // — `install_mcp_json_agent` would hardcode `mcpServers` and could add
        // a competing second root.
        // Muse Code (#2198) is MCP-only for the same reason class: its
        // PreToolUse output schema is closed (our generic outputs carry keys it
        // rejects), `permissionDecision: "allow"` never skips its approval, and
        // a `lean-ctx -c` rewrite would be re-approved as a new wrapper command
        // — adding prompts. Its settings.json MCP entry (canonical or legacy
        // root, plus the mandatory `schema_version`) is written by the
        // editor-registry `MuseSettings` writer via `configure_agent_mcp`.
        // Goose has no hooks LeanCTX drives; its `extensions` entry is the
        // editor-registry writer's.
        "vscode-insiders" | "commandcode" | "codewhale" | "muse" | "omp" | "goose" => {}
        "pi" => install_pi_hook_with_mode(global, mode),
        "qoder" | "qodercli" => install_qoder_hook_with_mode(mode),
        "qoderwork" => install_mcp_json_agent(
            "QoderWork",
            "~/.qoderwork/mcp.json",
            &home.join(".qoderwork/mcp.json"),
        ),
        "qwen" => install_mcp_json_agent(
            "Qwen Code",
            "~/.qwen/settings.json",
            &home.join(".qwen/settings.json"),
        ),
        "trae" => install_mcp_json_agent("Trae", "~/.trae/mcp.json", &home.join(".trae/mcp.json")),
        "amazonq" => install_mcp_json_agent(
            "Amazon Q Developer",
            "~/.aws/amazonq/default.json",
            &home.join(".aws/amazonq/default.json"),
        ),
        "jetbrains" => install_jetbrains_hook(),
        "kiro" => install_kiro_hook(),
        "verdent" => install_mcp_json_agent(
            "Verdent",
            "~/.verdent/mcp.json",
            &home.join(".verdent/mcp.json"),
        ),
        "opencode" => install_opencode_hook_with_mode(mode),
        "amp" => install_amp_hook(),
        "crush" => install_crush_hook_with_mode(mode),
        "openclaw" => install_openclaw_hook(),
        "hermes" => install_hermes_hook_with_mode(global, mode),
        "vibe" => install_vibe_hook(),
        "zed" => {
            let zed_path = lean_ctx::core::editor_registry::zed_settings_path(&home);
            let binary = resolve_binary_path();
            let entry = full_server_entry(&binary);
            install_named_json_server("Zed", "settings.json", &zed_path, "context_servers", entry);
        }
        "aider" => {
            install_mcp_json_agent("Aider", "~/.aider/mcp.json", &home.join(".aider/mcp.json"));
        }
        "continue" => install_mcp_json_agent(
            "Continue",
            "~/.continue/mcp.json",
            &home.join(".continue/mcp.json"),
        ),
        "neovim" => install_mcp_json_agent(
            "Neovim (mcphub.nvim)",
            "~/.config/mcphub/servers.json",
            &home.join(".config/mcphub/servers.json"),
        ),
        "emacs" => install_mcp_json_agent(
            "Emacs (mcp.el)",
            "~/.emacs.d/mcp.json",
            &home.join(".emacs.d/mcp.json"),
        ),
        "sublime" => install_mcp_json_agent(
            "Sublime Text",
            "~/.config/sublime-text/mcp.json",
            &home.join(".config/sublime-text/mcp.json"),
        ),
        _ => {
            eprintln!("Unknown agent: {agent}");
            eprintln!("  Supported: aider, amazonq, amp, antigravity, antigravity-cli, augment,");
            eprintln!(
                "    claude, cline, codebuddy, codewhale, codex, commandcode, continue, copilot, crush, cursor, emacs, gemini, goose, grok,"
            );
            eprintln!(
                "    grok-build, hermes, jetbrains, kiro, muse, neovim, omp, openclaw, opencode, pi, qoder,"
            );
            eprintln!(
                "    qodercli, qoderwork, qwen, roo, sublime, trae, verdent, vibe, vscode, windsurf, zed"
            );
            std::process::exit(1);
        }
    }
}

/// Install an agent integration for an explicit setup/repair action.
///
/// `setup.auto_inject_rules=false` only disables automatic steering and may be
/// overridden by an explicit action. `rules_injection=off` is the stronger
/// policy boundary: even explicit setup/repair must retain only the functional
/// runtime integration and must not recreate steering artifacts.
pub fn install_agent_hook_respecting_rules_off(agent: &str, global: bool, mode: HookMode) {
    if lean_ctx::core::config::Config::load().rules_injection_effective()
        == lean_ctx::core::config::RulesInjection::Off
    {
        install_agent_runtime_hook_with_mode(agent, global, mode);
    } else {
        install_agent_hook_with_mode(agent, global, mode);
    }
}

/// Install only the functional runtime integration for an agent.
///
/// Unlike `install_agent_hook_with_mode`, this path must not create or
/// register lean-ctx-authored rule/instruction files. Automatic `setup` uses
/// it whenever steering is declined; explicit setup/repair reaches it through
/// `install_agent_hook_respecting_rules_off` only for the stronger
/// `rules_injection=off` policy.
pub fn install_agent_runtime_hook_with_mode(agent: &str, global: bool, mode: HookMode) {
    let home = lean_ctx::core::home::resolve_home_dir().unwrap_or_default();
    if agents::governor_hosts::refresh_if_installed(agent, &home) {
        return;
    }

    match agent {
        "claude" | "claude-code" => {
            install_claude_hook_scripts(&home);
            install_claude_hook_config(&home);
            install_claude_statusline(&home);

            if claude_hides_native_search(mode) {
                install_claude_permissions_deny_replace(&home);
            }

            install_claude_permissions_allow_mcp(&home);
        }
        "codebuddy" => {
            install_codebuddy_hook_scripts(&home);
            install_codebuddy_hook_config(&home);

            if claude_hides_native_search(mode) {
                install_codebuddy_permissions_deny_replace(&home, mode);
            }
        }
        "cursor" => {
            install_cursor_hook_scripts(&home);
            install_cursor_hook_config(&home);

            if mode == HookMode::Replace {
                install_cursor_deny_hook(global);
            }
        }
        "gemini" => {
            install_gemini_hook_scripts(&home);
            install_gemini_hook_config(&home);

            if mode == HookMode::Replace {
                install_gemini_deny_hook(&home);
            }

            // Gemini setup also maintains the Antigravity CLI runtime plugin.
            // Its SessionStart observe channel is independently governed by
            // declines_rule_steering().
            install_antigravity_cli_hook();
        }
        "codex" => install_codex_runtime_hook(),
        "windsurf" => {
            if mode == HookMode::Replace {
                install_windsurf_hooks_replace(&home);
            } else {
                install_windsurf_hooks(&home);
            }
        }
        "copilot" | "vscode" => install_copilot_runtime_hook(global),
        "qoder" | "qodercli" => install_qoder_runtime_hook_with_mode(mode),
        // Kiro and Cline enforcement hooks live in the home directory only;
        // their MCP entry and steering/rules stay with setup.
        "kiro" => agents::install_kiro_runtime_hook(&home),
        "cline" => agents::install_cline_runtime_hook(&home),

        // Pi's global setup installs the runtime package/config but deliberately
        // skips its project-local AGENTS.md when global=true.
        "pi" => install_pi_hook_with_mode(global, mode),

        // These integrations are functional MCP/plugin installers and do not
        // create lean-ctx rule files themselves.
        "antigravity" => install_antigravity_hook(),
        "antigravity-cli" => install_antigravity_cli_hook(),
        "amp" => install_amp_hook(),
        "jetbrains" => install_jetbrains_hook(),
        "openclaw" => install_openclaw_hook(),
        "vibe" => install_vibe_hook(),
        // No independent runtime hook exists for the remaining integrations.
        // Their MCP registration is handled separately by setup's editor/MCP
        // writers. Do not call their full installers here because some also
        // create rule/steering files. Unknown agents are likewise a safe no-op.
        _ => {}
    }
}

pub fn install_agent_project_hooks(agent: &str, cwd: &std::path::Path) {
    match agent {
        "claude" | "claude-code" => agents::install_claude_project_hooks(cwd),
        "codebuddy" => agents::install_codebuddy_project_hooks(cwd),
        _ => {}
    }
}

fn is_inside_git_repo(path: &std::path::Path) -> bool {
    let mut p = path;
    loop {
        if p.join(".git").exists() {
            return true;
        }
        match p.parent() {
            Some(parent) => p = parent,
            None => return false,
        }
    }
}

#[cfg(unix)]
fn make_executable(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
}

#[cfg(not(unix))]
fn make_executable(_path: &PathBuf) {}

fn full_server_entry(binary: &str) -> serde_json::Value {
    // No LEAN_CTX_FULL_TOOLS here: forcing the full toolset (69+ schemas,
    // ~15k tokens of tool definitions resent every turn) made lean-ctx one of
    // the biggest token consumers in users' sessions (GitHub #385). The server
    // defaults to the core toolset + ctx_call/ctx_expand for on-demand access;
    // power users opt in via `tool_profile = "power"` in config.toml.
    serde_json::json!({
        "command": binary,
        "env": mcp_server_env_json()
    })
}

pub(crate) fn install_mcp_json_agent(
    name: &str,
    display_path: &str,
    config_path: &std::path::Path,
) {
    let binary = resolve_binary_path();
    let entry = full_server_entry(&binary);
    install_named_json_server(name, display_path, config_path, "mcpServers", entry);
}

#[cfg(test)]
mod tests;
