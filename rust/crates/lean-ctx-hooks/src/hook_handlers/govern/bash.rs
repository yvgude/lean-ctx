// SPDX-License-Identifier: Apache-2.0

//! Governor rules for native Bash results (R5 for `cat <file>`, R1.bash, R2,
//! R4, R3 shadow).
//!
//! Claude Code's Bash result is `{stdout, stderr, interrupted, isImage}`; a
//! replacement mirrors that object and swaps only `stdout`. Anything else is
//! an unknown shape and passes through.

use super::diagnostics::has_diagnostics;
use super::{Decision, MIN_SAVED_TOKENS, Policy, RuleMode};
use crate::hook_handlers::read_dedup;
use lean_ctx::core::patterns::{lossless_collapse, template_collapse};
use lean_ctx::core::tokens::count_tokens;

/// Below this size an R1 stub saves too little to be worth the risk.
const R1_MIN_BYTES: usize = 512;
/// R2 trigger and minimum saving (design §2 R2).
const R2_MIN_TOKENS: usize = 2000;
const R2_MIN_SAVED_TOKENS: usize = 500;
const R2_MIN_SAVED_SHARE: f64 = 0.25;
/// R4 trigger and minimum saving. The model sees a grouped view, not the
/// bytes, so a replacement must at least halve the output.
const R4_MIN_TOKENS: usize = 2000;
const R4_MIN_SAVED_TOKENS: usize = 500;
const R4_MIN_SAVED_SHARE: f64 = 0.5;
/// Stand-in archive id (real ids are 16 hex) for shadow measurement.
const R4_SHADOW_ID: &str = "ffffffffffffffff";
/// R3: this many consecutive non-blank lines identical to an earlier result.
const R3_WINDOW: usize = 20;
/// R3 window store cap per session; past it no new windows are added.
const R3_MAX_STORE_BYTES: u64 = 1024 * 1024;
/// Longest command echoed in a stub (deterministic truncation, #498).
const STUB_LABEL_CHARS: usize = 120;

const EPOCH_FILE: &str = "edit.epoch";
const R3_FILE: &str = "r3.win";

/// Who reads the result. `Model`: the host hands it to the model, every rule
/// applies. `Script`: a Code Mode REPL script gets it as data; R1 and R3 point
/// into a conversation the model may never have seen, so they neither fire
/// nor record, and the caller replays only an R2/R4 view ([`super::repl`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Model,
    Script,
}

pub(super) fn decide(
    v: &serde_json::Value,
    policy: &Policy,
    session_id: &str,
    scope: Scope,
) -> Decision {
    let args = crate::hook_handlers::payload::resolve_tool_args(v);
    let Some(cmd) = crate::hook_handlers::payload::resolve_command(v, args.as_ref()) else {
        return Decision::default();
    };
    let viewer = is_viewer_command(&cmd);
    if !viewer {
        // Anything that is not a pure viewer may have changed files.
        bump_epoch(session_id);
    }
    let Some(resp) = v.get("tool_response").and_then(|r| r.as_object()) else {
        return Decision::default();
    };
    let Some(stdout) = resp.get("stdout").and_then(|s| s.as_str()) else {
        return Decision::default();
    };
    let stderr = resp.get("stderr").and_then(|s| s.as_str()).unwrap_or("");
    let flag = |k: &str| resp.get(k).and_then(serde_json::Value::as_bool) == Some(true);
    if flag("interrupted") || flag("isImage") {
        return Decision::default();
    }
    // Claude Code moved the output to a file: the model gets a 2 KB preview,
    // whatever this hook returns. A rule would book a saving that never
    // happened and remember text the model has not seen.
    if scope == Scope::Model && resp.contains_key("persistedOutputPath") {
        return Decision::default();
    }
    // Whole-output guard for R1–R3. R4 judges line by line instead: it keeps
    // every error, traceback and test line visible and refuses diffs whole.
    let diagnostics = has_diagnostics(stdout) || has_diagnostics(stderr);
    let agent_id = v.get("agent_id").and_then(|s| s.as_str()).unwrap_or("");
    let cwd = v.get("cwd").and_then(|s| s.as_str()).unwrap_or("");
    let tool_use_id = v.get("tool_use_id").and_then(|s| s.as_str()).unwrap_or("");

    // A live replacement beats a shadow observation; among shadow rules the
    // earlier one keeps the receipt.
    let mut shadow = None;
    let excluded = std::cell::OnceCell::new();
    let excluded = || {
        excluded
            .get_or_init(|| lean_ctx::core::config::Config::load().excluded_commands)
            .as_slice()
    };
    if viewer && let Some(d) = r5_cat(v, policy, &cmd, stdout, excluded(), session_id) {
        if !d.output.is_empty() {
            return d;
        }
        shadow = Some(d);
    }
    if scope == Scope::Model && !diagnostics && viewer && policy.r1_bash != RuleMode::Off {
        let key = R1Key {
            session_id,
            agent_id,
            cwd,
            cmd: &cmd,
        };
        if let Some(d) = r1(v, policy.r1_bash, &key, stdout, stderr, tool_use_id) {
            return d;
        }
    }
    let class = lean_ctx::shell::output_policy::classify(&cmd, excluded());
    let protected = class.is_protected();
    let r4_allowed = policy.r4 != RuleMode::Off && r4_may_collapse(&cmd, class);
    if protected && !r4_allowed {
        return shadow.unwrap_or_default();
    }
    if !protected
        && !diagnostics
        && policy.r2 != RuleMode::Off
        && let Some(d) = r2(v, policy.r2, stdout, session_id)
    {
        if !d.output.is_empty() {
            return d;
        }
        shadow.get_or_insert(d);
    }
    if r4_allowed {
        let ctx = R4Context {
            cmd: &cmd,
            cwd,
            session_id,
        };
        if let Some(d) = r4(v, policy.r4, &ctx, stdout) {
            if !d.output.is_empty() {
                return d;
            }
            shadow.get_or_insert(d);
        }
    }
    if let Some(d) = shadow {
        return d;
    }
    if scope == Scope::Model && !protected && !diagnostics && policy.r3 != RuleMode::Off {
        return r3(stdout, session_id);
    }
    Decision::default()
}

/// R5 for a Bash read of one whole file: `cat <file>` gets the same first
/// view, record and escape as a native whole-file Read of that file (a second
/// whole read passes in full). Only a bare `cat` with exactly one operand
/// qualifies — no flags, pipes, lists, redirections, globs or expansions —
/// naming a regular file inside the session's project (`cwd`) whose content
/// the output is, byte for byte. Secret-like paths and user-excluded commands
/// pass untouched (`excluded`: the user's `excluded_commands`). In Code Mode
/// the caller only remembers the view ([`super::repl`]); the script still
/// gets the file.
pub(super) fn r5_cat(
    v: &serde_json::Value,
    policy: &Policy,
    cmd: &str,
    stdout: &str,
    excluded: &[String],
    session_id: &str,
) -> Option<Decision> {
    if policy.r5 == RuleMode::Off {
        return None;
    }
    let name = whole_cat_operand(cmd)?;
    let root = v
        .get("cwd")
        .and_then(|c| c.as_str())
        .filter(|c| !c.trim().is_empty())
        .and_then(|c| std::fs::canonicalize(c).ok())?;
    let (path, content) = super::repl::project_file(&root, &name)?;
    if lean_ctx::core::io_boundary::is_secret_like(&path).is_some()
        || lean_ctx::shell::output_policy::classify(cmd, excluded)
            == lean_ctx::shell::output_policy::OutputPolicy::Passthrough
        || stdout.trim_end_matches('\n') != content.trim_end_matches('\n')
    {
        return None;
    }
    let agent_id = v.get("agent_id").and_then(|s| s.as_str()).unwrap_or("");
    let tool_use_id = v.get("tool_use_id").and_then(|s| s.as_str()).unwrap_or("");
    let (view, baseline, actual) = super::outline::first_view(
        &path.to_string_lossy(),
        &content,
        content.lines().count(),
        agent_id,
        tool_use_id,
        session_id,
    )?;
    let output = replace_stdout(v, &view).unwrap_or_default();
    Some(Decision::from_rule(policy.r5, output, "R5", baseline, actual, session_id).with_view(view))
}

/// The one file operand of a bare `cat <file>`, or `None` for anything else.
fn whole_cat_operand(cmd: &str) -> Option<String> {
    if cmd.contains(|c: char| {
        matches!(
            c,
            '|' | '&'
                | ';'
                | '<'
                | '>'
                | '$'
                | '`'
                | '('
                | ')'
                | '*'
                | '?'
                | '['
                | '{'
                | '~'
                | '\n'
        )
    }) {
        return None;
    }
    match crate::hook_handlers::shell_tokenize(cmd.trim()).as_slice() {
        [cat, file] if cat == "cat" && !file.is_empty() && !file.starts_with('-') => {
            Some(file.clone())
        }
        _ => None,
    }
}

/// R4's command guard (owner decision 2026-10-31). Compressible commands
/// qualify. Of the verbatim class only file viewers do (`cat`, `head`,
/// `tail`, `sed`, `awk`, also as a pipe or compound segment), and only
/// while no file read in the pipeline looks like source code or data: every
/// segment that is verbatim on its own must be a viewer, and no viewer or
/// search segment names a code or data file. User-excluded and other
/// passthrough commands never qualify.
pub(super) fn r4_may_collapse(
    cmd: &str,
    class: lean_ctx::shell::output_policy::OutputPolicy,
) -> bool {
    use lean_ctx::shell::output_policy::OutputPolicy;
    match class {
        OutputPolicy::Compressible => true,
        OutputPolicy::Passthrough => false,
        OutputPolicy::Verbatim => {
            let mut any_command = false;
            for segment in lean_ctx_ext::compound_lexer::split_compound(cmd) {
                let lean_ctx_ext::compound_lexer::Segment::Command(c) = segment else {
                    continue;
                };
                any_command = true;
                let tokens = crate::hook_handlers::shell_tokenize(c.trim());
                let Some(kind) = tokens.first().map(|t| reader_kind(t, &tokens)) else {
                    continue;
                };
                if kind != ReaderKind::Other && tokens[1..].iter().any(|t| is_code_or_data_path(t))
                {
                    return false;
                }
                if kind != ReaderKind::Viewer
                    && lean_ctx::shell::compress::is_verbatim_output(c.trim())
                {
                    return false;
                }
            }
            any_command
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReaderKind {
    /// Prints file content as is (no follow mode, no in-place edit).
    Viewer,
    /// Prints selected lines of the files it reads.
    Search,
    Other,
}

fn reader_kind(first: &str, tokens: &[String]) -> ReaderKind {
    let program = first.rsplit('/').next().unwrap_or(first);
    let has = |flags: &[&str]| tokens.iter().any(|t| flags.contains(&t.as_str()));
    match program {
        "cat" | "bat" | "batcat" | "head" => ReaderKind::Viewer,
        "tail" if !has(&["-f", "-F", "--follow"]) => ReaderKind::Viewer,
        "sed" | "awk" | "gawk" | "mawk" | "nawk"
            if !tokens
                .iter()
                .any(|t| t.starts_with("-i") || t == "--in-place") =>
        {
            ReaderKind::Viewer
        }
        "grep" | "egrep" | "fgrep" | "rg" | "ag" | "cut" | "sort" | "uniq" | "nl" | "less"
        | "more" | "column" => ReaderKind::Search,
        _ => ReaderKind::Other,
    }
}

/// Source code and data files stay verbatim: their numbers and repeated
/// shapes are content, not noise.
fn is_code_or_data_path(token: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        // Source code.
        "rs",
        "py",
        "pyi",
        "ts",
        "tsx",
        "js",
        "jsx",
        "mjs",
        "cjs",
        "go",
        "java",
        "kt",
        "kts",
        "scala",
        "c",
        "h",
        "cc",
        "cpp",
        "cxx",
        "hpp",
        "hh",
        "cs",
        "rb",
        "php",
        "swift",
        "m",
        "mm",
        "sh",
        "bash",
        "zsh",
        "fish",
        "ps1",
        "lua",
        "pl",
        "pm",
        "r",
        "dart",
        "ex",
        "exs",
        "erl",
        "hs",
        "ml",
        "clj",
        "vue",
        "svelte",
        "html",
        "css",
        "scss",
        "less",
        "proto",
        "graphql",
        "gradle",
        "tf",
        "hcl",
        "nix",
        "zig",
        "sol",
        // Data and configuration.
        "json",
        "jsonl",
        "ndjson",
        "geojson",
        "csv",
        "tsv",
        "psv",
        "parquet",
        "avro",
        "yaml",
        "yml",
        "toml",
        "ini",
        "cfg",
        "conf",
        "properties",
        "env",
        "xml",
        "sql",
        "lock",
    ];
    const NAMES: &[&str] = &[
        "Makefile",
        "Dockerfile",
        "Containerfile",
        "Jenkinsfile",
        "Gemfile",
        "Rakefile",
        "Justfile",
        "justfile",
        "CMakeLists.txt",
    ];
    if token.starts_with('-') {
        return false;
    }
    let name = token.rsplit('/').next().unwrap_or(token);
    if NAMES.contains(&name) {
        return true;
    }
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
    })
}

struct R4Context<'a> {
    cmd: &'a str,
    cwd: &'a str,
    session_id: &'a str,
}

/// R4: template collapse. The model gets the grouped view plus the archive
/// id of the exact original; without a usable archive R4 never fires. In
/// shadow mode nothing is stored: the receipt measures the view with a
/// stand-in id of the real id's length.
fn r4(
    v: &serde_json::Value,
    mode: RuleMode,
    ctx: &R4Context<'_>,
    stdout: &str,
) -> Option<Decision> {
    let baseline = count_tokens(stdout);
    if baseline < R4_MIN_TOKENS {
        return None;
    }
    let root = r4_archive_root(ctx.cwd)?;
    let collapsed = template_collapse::collapse(stdout)?;
    let view = |id: &str| template_collapse::render(&collapsed, &r4_recovery_clause(id));
    let actual = count_tokens(&view(R4_SHADOW_ID));
    if !r4_worthwhile(baseline, actual) {
        return None;
    }
    if mode != RuleMode::On {
        return Some(Decision::from_rule(
            mode,
            String::new(),
            "R4",
            baseline,
            actual,
            ctx.session_id,
        ));
    }
    let id = r4_archive(&root, ctx.cmd, stdout)?;
    let text = view(&id);
    let actual = count_tokens(&text);
    let output = replace_stdout(v, &text)?;
    Some(Decision::from_rule(mode, output, "R4", baseline, actual, ctx.session_id).with_view(text))
}

/// R4's trigger and minimum saving, from the token counts of the original
/// and of the grouped view.
pub(super) fn r4_worthwhile(baseline: usize, actual: usize) -> bool {
    let saved = baseline.saturating_sub(actual);
    baseline >= R4_MIN_TOKENS
        && saved >= R4_MIN_SAVED_TOKENS
        && (saved as f64) >= baseline as f64 * R4_MIN_SAVED_SHARE
}

/// The project whose archive partition holds R4 originals, or `None` when
/// the archive may not hold them (archive off, minimal escape hatch, no cwd).
fn r4_archive_root(cwd: &str) -> Option<String> {
    if cwd.is_empty()
        || lean_ctx::core::config::Config::minimal_escape_hatch()
        || !lean_ctx::core::archive::is_enabled()
    {
        return None;
    }
    Some(lean_ctx::core::protocol::detect_project_root(cwd).unwrap_or_else(|| cwd.to_string()))
}

/// Archive the exact original; `None` unless the stored bytes are exactly
/// `stdout` (policy redaction, admission refusal or truncation all refuse).
fn r4_archive(root: &str, cmd: &str, stdout: &str) -> Option<String> {
    use lean_ctx::core::archive;
    lean_ctx::core::policy::runtime::with_project_source_view(root, || {
        let stored = archive::store_with_result("governor", cmd, stdout, None)?;
        (!stored.truncated && archive::content_matches_id(&stored.id, stdout)).then_some(stored.id)
    })
    .ok()
    .flatten()
}

fn r4_recovery_clause(id: &str) -> String {
    lean_ctx::core::recovery::handle_clause(
        id,
        Some(&lean_ctx::core::archive::content_path_str(id)),
    )
}

struct R1Key<'a> {
    session_id: &'a str,
    agent_id: &'a str,
    cwd: &'a str,
    cmd: &'a str,
}

fn r1(
    v: &serde_json::Value,
    mode: RuleMode,
    key: &R1Key<'_>,
    stdout: &str,
    stderr: &str,
    tool_use_id: &str,
) -> Option<Decision> {
    let dir = read_dedup::session_dir(key.session_id)?;
    let normalized = key.cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let record_key =
        blake3::hash(format!("{}\u{0}{}\u{0}{normalized}", key.agent_id, key.cwd).as_bytes())
            .to_hex()[..16]
            .to_string();
    let store = dir.join(format!("{record_key}.gvb"));
    let mut hasher = blake3::Hasher::new();
    hasher.update(stdout.as_bytes());
    hasher.update(b"\0");
    hasher.update(stderr.as_bytes());
    let out_hash = hasher.finalize().to_hex()[..32].to_string();
    let epoch = read_epoch(&dir);
    let current = format!("{out_hash}:{epoch}");

    let prev = std::fs::read_to_string(&store).ok();
    let _ = read_dedup::write_atomic(&store, format!("{current} {tool_use_id}").as_bytes());
    let (prev_state, prev_tool_use) = read_dedup::parse_record(&prev?)?;
    // Same tool_use_id = a duplicate fire of the same event, not a re-run.
    if prev_state != current
        || (!tool_use_id.is_empty() && prev_tool_use == tool_use_id)
        || !stderr.is_empty()
        || stdout.len() < R1_MIN_BYTES
    {
        return None;
    }
    let stub = render_bash_stub(key.cmd, stdout.lines().count());
    let (baseline, actual) = (count_tokens(stdout), count_tokens(&stub));
    if baseline.saturating_sub(actual) < MIN_SAVED_TOKENS {
        return None;
    }
    let output = replace_stdout(v, &stub)?;
    Some(Decision::from_rule(
        mode,
        output,
        "R1.bash",
        baseline,
        actual,
        key.session_id,
    ))
}

fn r2(v: &serde_json::Value, mode: RuleMode, stdout: &str, session_id: &str) -> Option<Decision> {
    let baseline = count_tokens(stdout);
    if baseline < R2_MIN_TOKENS {
        return None;
    }
    let collapsed = lossless_collapse::collapse(stdout)?;
    let actual = count_tokens(&collapsed.text);
    let saved = baseline.saturating_sub(actual);
    if saved < R2_MIN_SAVED_TOKENS || (saved as f64) < baseline as f64 * R2_MIN_SAVED_SHARE {
        return None;
    }
    let output = replace_stdout(v, &collapsed.text)?;
    Some(
        Decision::from_rule(mode, output, "R2", baseline, actual, session_id)
            .with_view(collapsed.text),
    )
}

/// R3 (shadow only): count the lines of this output that sit in a run of at
/// least [`R3_WINDOW`] non-blank lines identical to an earlier result of this
/// session, then remember this output's windows.
fn r3(stdout: &str, session_id: &str) -> Decision {
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < R3_WINDOW {
        return Decision::default();
    }
    let Some(dir) = read_dedup::session_dir(session_id) else {
        return Decision::default();
    };
    let store = dir.join(R3_FILE);
    let known: std::collections::HashSet<String> = std::fs::read_to_string(&store)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let windows: Vec<String> = lines
        .windows(R3_WINDOW)
        .map(|w| blake3::hash(w.join("\n").as_bytes()).to_hex()[..16].to_string())
        .collect();
    let mut covered = vec![false; lines.len()];
    for (i, w) in windows.iter().enumerate() {
        if known.contains(w) {
            covered[i..i + R3_WINDOW].iter_mut().for_each(|c| *c = true);
        }
    }
    let within_cap = !std::fs::metadata(&store).is_ok_and(|m| m.len() >= R3_MAX_STORE_BYTES);
    if within_cap {
        let fresh: Vec<&String> = windows.iter().filter(|w| !known.contains(*w)).collect();
        if !fresh.is_empty() {
            use std::io::Write;
            let mut buf = String::new();
            for w in fresh {
                buf.push_str(w);
                buf.push('\n');
            }
            // Append: concurrent appends of whole small lines are safe on
            // O_APPEND, and a lost window only costs a shadow observation.
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&store)
                .and_then(|mut f| f.write_all(buf.as_bytes()));
        }
    }
    let repeated: Vec<&str> = lines
        .iter()
        .zip(&covered)
        .filter_map(|(l, c)| c.then_some(*l))
        .collect();
    if repeated.is_empty() {
        return Decision::default();
    }
    let would_save = count_tokens(&repeated.join("\n"));
    let baseline = count_tokens(stdout);
    // v1: R3 is log-only whatever the policy says.
    Decision::from_rule(
        RuleMode::Shadow,
        String::new(),
        "R3",
        baseline,
        baseline.saturating_sub(would_save),
        session_id,
    )
}

fn replace_stdout(v: &serde_json::Value, stdout: &str) -> Option<String> {
    let mut updated = v.get("tool_response")?.clone();
    *updated.get_mut("stdout")? = serde_json::Value::String(stdout.to_string());
    Some(read_dedup::post_tool_use_output(&updated))
}

/// Deterministic (#498) stub for an identical re-run.
fn render_bash_stub(cmd: &str, line_count: usize) -> String {
    let label: String = cmd.chars().take(STUB_LABEL_CHARS).collect();
    let ellipsis = if cmd.chars().count() > STUB_LABEL_CHARS {
        "…"
    } else {
        ""
    };
    format!(
        "{label}{ellipsis} [unchanged {line_count}L · lean-ctx governor]\nSame output as your last run of this command in this session, with no edit in between — the full output is already above. It is shown again after any edit or other command changes state."
    )
}

fn read_epoch(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join(EPOCH_FILE))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

/// Invalidate every R1.bash record and R3 window of the session: an edit or
/// a command with possible side effects ran. The epoch is a fresh unique
/// token, so racing bumps can never restore an old value.
pub(super) fn bump_epoch(session_id: &str) {
    let Some(dir) = read_dedup::session_dir(session_id) else {
        return;
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let token = blake3::hash(format!("{}\u{0}{nanos}", std::process::id()).as_bytes()).to_hex()
        [..16]
        .to_string();
    let _ = read_dedup::write_atomic(&dir.join(EPOCH_FILE), token.as_bytes());
    let _ = std::fs::remove_file(dir.join(R3_FILE));
}

/// A pipeline of read-only viewer commands with no redirection or command
/// substitution. Conservative: unknown means "may have side effects".
pub(super) fn is_viewer_command(cmd: &str) -> bool {
    let cleaned = cmd.replace("2>&1", "").replace("2>/dev/null", "");
    if cleaned.contains(['>', '<', '`']) || cleaned.contains("$(") || cleaned.contains("<<") {
        return false;
    }
    let segments = lean_ctx_ext::compound_lexer::split_compound(&cleaned);
    if segments.is_empty() {
        return false;
    }
    segments.iter().all(|s| match s {
        lean_ctx_ext::compound_lexer::Segment::Operator(op) => op == "|",
        lean_ctx_ext::compound_lexer::Segment::Command(c) => segment_is_viewer(c),
    })
}

fn segment_is_viewer(segment: &str) -> bool {
    let tokens = crate::hook_handlers::shell_tokenize(segment.trim());
    let Some(first) = tokens.first() else {
        return false;
    };
    let program = first.rsplit('/').next().unwrap_or(first);
    let has = |flags: &[&str]| tokens.iter().any(|t| flags.contains(&t.as_str()));
    match program {
        "cat" | "nl" | "head" | "grep" | "egrep" | "fgrep" | "rg" | "ls" | "wc" | "tree"
        | "stat" | "file" | "cut" | "pwd" => true,
        "tail" => !has(&["-f", "-F", "--follow"]),
        "sed" => {
            has(&["-n"])
                && !tokens
                    .iter()
                    .any(|t| t.starts_with("-i") || t == "--in-place")
        }
        "find" => !has(&[
            "-exec", "-execdir", "-delete", "-ok", "-okdir", "-fprint", "-fprintf", "-fls",
        ]),
        "git" => matches!(
            tokens.get(1).map(String::as_str),
            Some("status" | "diff" | "log" | "show" | "blame" | "ls-files")
        ),
        _ => false,
    }
}
