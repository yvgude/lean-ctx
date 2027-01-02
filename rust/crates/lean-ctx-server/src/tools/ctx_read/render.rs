// SPDX-License-Identifier: Apache-2.0
//! Output rendering: full-output framing, header building, per-mode
//! processing, task-relevant filtering and line-range extraction.
//! Split out of `ctx_read/mod.rs`.

use super::{
    CrpMode, SymbolMap, append_compressed_hint, compressor, count_tokens, deps,
    detect_project_root, entropy, protocol, resolve_auto_mode, signatures, symbol_map,
};
use lean_ctx_ext::core::aggressiveness::AggressivenessProfile;

#[cfg(test)]
pub(crate) use super::fallback_banner::NO_COMPRESSION_BANNER_MIN_TOKENS;
pub(crate) use super::fallback_banner::{AutoRequestGuard, no_compression_banner};

fn monotonic_check(original: usize, compressed: usize) -> bool {
    compressed < original
}

fn raw_fallback(
    path: &str,
    content: &str,
    original_tokens: usize,
    compressed: usize,
) -> (String, usize) {
    tracing::debug!(
        "monotonic guard: {path} compressed {compressed} >= original {original_tokens}, using raw"
    );
    let mode =
        lean_ctx::core::savings_footer::current_mode().unwrap_or_else(|| "compressed".into());
    match no_compression_banner(&mode, original_tokens) {
        Some(banner) => {
            let out = format!("{banner}\n{content}");
            let sent = count_tokens(&out);
            (out, sent)
        }
        None => (content.to_string(), original_tokens),
    }
}

/// Per-read tuning threaded into the per-mode renderers. `Default` reproduces
/// the behaviour from before the aggressiveness knob existed (no override), so
/// every existing caller and test keeps its exact byte output (#498).
#[derive(Clone, Copy, Default)]
pub(crate) struct ReadTuning<'a> {
    /// Resolved 0.0–1.0 compression intensity, or `None` to use each mode's
    /// built-in default. Already resolved via `aggressiveness::effective` at the
    /// read boundary, so the renderer treats it as authoritative.
    pub aggressiveness: Option<f64>,
    /// Explicit `protect` tokens (#709): every line containing one of these
    /// survives the line-based lossy filters (entropy / information-bottleneck)
    /// verbatim. Empty slice reproduces the pre-protect byte output (#498).
    /// Borrowed from the read boundary for the duration of the render call.
    pub protect: &'a [String],
}

impl<'a> ReadTuning<'a> {
    /// Resolves the effective tuning from an explicit per-call aggressiveness
    /// (falling back to the `LEAN_CTX_AGGRESSIVENESS` env var / config field) and
    /// the explicit `protect` token list.
    pub(crate) fn resolve(explicit_aggressiveness: Option<f64>, protect: &'a [String]) -> Self {
        Self {
            aggressiveness: lean_ctx_ext::core::aggressiveness::effective(explicit_aggressiveness),
            protect,
        }
    }

    /// For an `auto` read, the `density:` mode an aggressiveness setting maps to
    /// (so one knob drives whole-file intensity via the proven density path).
    pub(crate) fn auto_density_mode(self) -> Option<String> {
        self.aggressiveness.map(|a| {
            format!(
                "density:{:.2}",
                AggressivenessProfile::from_level(a).density_target
            )
        })
    }
}

/// Render a trailing ` [a, b]` techniques tag, or `""` when no compression
/// technique fired. Avoids the empty ` []` metadata field a bare `join` would
/// leave on an incompressible file (#509 output-waste audit, same class as the
/// `ctx_semantic_search` `(rrf: X, )` fix in #511).
fn techniques_tag(techniques: &[String]) -> String {
    if techniques.is_empty() {
        String::new()
    } else {
        format!(" [{}]", techniques.join(", "))
    }
}

/// Code-health annotations (function name → note like `cc=18`) for the
/// over-threshold functions in `content`, honoring `[code_health].annotate_reads`.
/// Empty when disabled, unsupported, or nothing qualifies. Deterministic
/// (#498-safe): a pure function of content + the active threshold.
fn health_annotations(content: &str, ext: &str) -> std::collections::HashMap<String, String> {
    let cfg = lean_ctx::core::config::Config::load();
    if !cfg.code_health.annotate_reads {
        return std::collections::HashMap::new();
    }
    let annotations = lean_ctx::core::code_health::annotate::annotations_for_file(
        content,
        ext,
        cfg.code_health.cognitive_threshold,
    );
    lean_ctx::core::code_health::annotate::by_name(&annotations)
}

pub(crate) fn format_full_output(
    file_ref: &str,
    short: &str,
    ext: &str,
    content: &str,
    original_tokens: usize,
    line_count: usize,
    _task: Option<&str>,
) -> (String, usize) {
    let _mode_guard = lean_ctx::core::savings_footer::ModeGuard::new("full");
    let tokens = original_tokens;
    let metadata = build_header(file_ref, short, ext, content, line_count, true);

    let output = format!("{metadata}\n{content}");
    let sent = count_tokens(&output);
    (protocol::append_savings(&output, tokens, sent), sent)
}

/// Headerless, trailing-whitespace-stripped output for the Read redirect path.
///
/// The hook redirect writes this into a temp file the host reads *as* the real
/// file's content. No framing header (fixes offset/limit correctness, #1021
/// follow-up) and trailing whitespace is stripped per line for modest
/// compression without breaking line structure or edit round-trips.
pub(crate) fn format_full_compact_output(content: &str) -> (String, usize) {
    let _mode_guard = lean_ctx::core::savings_footer::ModeGuard::new("full-compact");
    let output: String = content
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    let sent = count_tokens(&output);
    (output, sent)
}

/// Render `content` with per-line `N:hh|` hash anchors for `ctx_patch`
/// (mode=anchored, epic #1008). The body is verbatim source prefixed with a
/// stable, self-describing one-line legend so a vanilla agent can read the
/// format without prior knowledge (GL#580 self-describing-output philosophy).
///
/// #498 determinism: the output is a pure function of `(file_ref, short,
/// content, line_count)` — no savings footer, timestamps or counters — so
/// identical re-reads stay byte-stable and provider prompt caching applies. No
/// `append_savings`: anchors are lossless *additions*, so a savings line would
/// always be negative and misleading.
pub(crate) fn format_anchored_output(
    file_ref: &str,
    short: &str,
    content: &str,
    line_count: usize,
) -> (String, usize) {
    format_anchored_output_window(file_ref, short, content, line_count, None)
}

/// Windowed variant of [`format_anchored_output`] (#811): when `window` is
/// `Some((start, end))`, `content` is sliced to that 1-based inclusive span
/// *before* anchoring, so a bounded anchored read never has to hash/render
/// lines outside the requested window — only the slice is annotated, numbered
/// from its true position in the file so anchors still line up with
/// `ctx_patch`. `None` reproduces the whole-file behaviour above.
pub(crate) fn format_anchored_output_window(
    file_ref: &str,
    short: &str,
    body: &str,
    line_count: usize,
    window: Option<(usize, usize)>,
) -> (String, usize) {
    let _mode_guard = lean_ctx::core::savings_footer::ModeGuard::new("anchored");
    let (start_line, range_suffix) = match window {
        Some((start, end)) => (start, format!(" lines:{start}-{end}")),
        None => (1, String::new()),
    };
    let header = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
        format!(
            "{file_ref}={short} {line_count}L{range_suffix} [anchored: N:hh|line → edit via ctx_patch]"
        )
    } else {
        format!("{short} {line_count}L{range_suffix} [anchored: N:hh|line → edit via ctx_patch]")
    };
    let annotated = lean_ctx_ext::core::anchor::annotate(body, start_line);
    let output = format!("{header}\n{annotated}");
    let sent = count_tokens(&output);
    (output, sent)
}

pub(crate) fn build_header(
    file_ref: &str,
    short: &str,
    ext: &str,
    content: &str,
    line_count: usize,
    include_deps: bool,
) -> String {
    let mut header = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
        format!("{file_ref}={short} {line_count}L")
    } else {
        format!("{short} {line_count}L")
    };

    if include_deps {
        let dep_info = deps::extract_deps(content, ext);
        if !dep_info.imports.is_empty() {
            let imports_str: Vec<&str> = dep_info
                .imports
                .iter()
                .take(8)
                .map(std::string::String::as_str)
                .collect();
            header.push_str(&format!("\n deps {}", imports_str.join(",")));
        }
        if !dep_info.exports.is_empty() {
            let exports_str: Vec<&str> = dep_info
                .exports
                .iter()
                .take(8)
                .map(std::string::String::as_str)
                .collect();
            header.push_str(&format!("\n exports {}", exports_str.join(",")));
        }
    }

    header
}

#[allow(clippy::too_many_arguments)]
pub fn process_mode(
    content: &str,
    mode: &str,
    file_ref: &str,
    short: &str,
    ext: &str,
    original_tokens: usize,
    crp_mode: CrpMode,
    file_path: &str,
    task: Option<&str>,
) -> (String, usize) {
    process_mode_tuned(
        content,
        mode,
        file_ref,
        short,
        ext,
        original_tokens,
        crp_mode,
        file_path,
        task,
        ReadTuning::default(),
    )
}

/// Hand [`process_mode`] to the engine's conformance scorecard
/// (`core::conformance`), whose read-mode accuracy checks measure it. The CLI
/// calls this at start-up; the first registration wins.
pub fn register_conformance_renderer() {
    lean_ctx::core::conformance::register_read_mode_renderer(process_mode);
}

/// Renders `content` for `mode`, honouring the aggressiveness knob carried in
/// `tuning`. `process_mode` is the unchanged-behaviour wrapper (`ReadTuning::
/// default()`); the real read path threads a resolved `tuning` through here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_mode_tuned(
    content: &str,
    mode: &str,
    file_ref: &str,
    short: &str,
    ext: &str,
    original_tokens: usize,
    crp_mode: CrpMode,
    file_path: &str,
    task: Option<&str>,
    tuning: ReadTuning<'_>,
) -> (String, usize) {
    let _mode_guard = lean_ctx::core::savings_footer::ModeGuard::new(mode);
    let line_count = content.lines().count();
    let ctx = RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        crp_mode,
        line_count,
        task,
    };

    match mode {
        "raw" => {
            let sent = count_tokens(content);
            (content.to_string(), sent)
        }
        "auto" => {
            // The aggressiveness knob routes `auto` through the density path so a
            // single number drives whole-file intensity; otherwise the learned
            // auto-resolver picks the mode.
            let chosen = tuning.auto_density_mode().unwrap_or_else(|| {
                let lc = content.lines().count();
                resolve_auto_mode(None, file_path, original_tokens, Some(lc), task)
            });
            process_mode_tuned(
                content,
                &chosen,
                file_ref,
                short,
                ext,
                original_tokens,
                crp_mode,
                file_path,
                task,
                tuning,
            )
        }
        "full" => format_full_output(
            file_ref,
            short,
            ext,
            content,
            original_tokens,
            line_count,
            task,
        ),
        "full-compact" => format_full_compact_output(content),
        "anchored" => format_anchored_output(file_ref, short, content, line_count),
        mode if mode.starts_with("anchored:") => {
            let range_str = &mode[9..];
            let (start, end) = parse_anchored_range(range_str, line_count);
            let (body, start, end) = slice_window(content, start, end);
            format_anchored_output_window(file_ref, short, &body, line_count, Some((start, end)))
        }
        "signatures" => render_signatures(content, ctx),
        // `cognitive` and `mdl`: former science views, retired 2026-10-16
        // without a measured retrieval gain; they render the map view.
        "map" | "cognitive" | "mdl" => render_map(content, ctx),
        "aggressive" => render_aggressive(content, ctx),
        "entropy" => render_entropy(content, ctx, &tuning),
        "task" => render_task_mode(content, ctx, &tuning),
        "reference" => {
            let tok = count_tokens(content);
            let output = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
                format!("{file_ref}={short}: {line_count} lines, {tok} tok ({ext})")
            } else {
                format!("{short}: {line_count} lines, {tok} tok ({ext})")
            };
            let sent = count_tokens(&output);
            let savings = protocol::format_savings(original_tokens, sent);
            (format!("{output}\n{savings}"), sent)
        }
        mode if mode.starts_with("lines:") => {
            let range_str = &mode[6..];
            let extracted = extract_line_range(content, range_str);
            let header = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
                format!("{file_ref}={short} {line_count}L lines:{range_str}")
            } else {
                format!("{short} {line_count}L lines:{range_str}")
            };
            let multi_hint = if range_str.contains(',') {
                LINES_COMMA_HINT
            } else {
                ""
            };
            let sent = count_tokens(&extracted);
            let baseline = requested_baseline_tokens(content, mode, original_tokens);
            let savings = protocol::format_savings(baseline, sent);
            (
                format!("{header}\n{extracted}{multi_hint}\n{savings}"),
                sent,
            )
        }
        mode if mode.starts_with("density:") => {
            // SDE target-density mode: compress to a token budget instead of
            // maximum compression. `density:0.4` ≈ 40% of original tokens. A bare
            // `density:` falls back to the aggressiveness target (else 0.5).
            let aggr_target = tuning
                .aggressiveness
                .map(|a| AggressivenessProfile::from_level(a).density_target);
            let target: f64 = mode[8..].parse().ok().or(aggr_target).unwrap_or(0.5);
            let result = entropy::entropy_compress_to_density_for(content, target, ext);
            // #798: Quality gate — reject density output that breaks AST/symbols.
            // #940: use density-specific guard that only checks AST/identifiers,
            // not line count — density mode *intentionally* reduces lines.
            let (guarded_output, _q) =
                lean_ctx_ext::core::quality::guard_density(content, &result.output, ext, target);
            let guarded_tokens = count_tokens(&guarded_output);
            let actual = if result.original_tokens > 0 {
                guarded_tokens as f64 / result.original_tokens as f64
            } else {
                0.0
            };
            let techs = techniques_tag(&result.techniques);
            let target_clamped = target.clamp(0.05, 1.0);
            let header = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
                format!(
                    "{file_ref}={short} {line_count}L density target={target_clamped:.2} actual={actual:.2}{techs}"
                )
            } else {
                format!(
                    "{short} {line_count}L density target={target_clamped:.2} actual={actual:.2}{techs}"
                )
            };
            let output = format!("{header}\n{guarded_output}");
            finish_lossy_view(&output, content, original_tokens, file_path)
        }
        // `diff` is a delta view rendered against the session cache by
        // `core_logic::handle_diff`, not a whole-file render — there is no
        // content-only way to produce it. Reaching the generic renderer means a
        // caller bypassed the cache-aware path; answer in one bounded line
        // instead of falling through to `unknown` and dumping the whole file
        // under a warning the caller pays full tokens for (#1584).
        "diff" => {
            let msg = format!(
                "{short}: mode=diff renders against the session cache and cannot be produced here. \
                 Read the file once with mode=full, then request mode=diff on the re-read."
            );
            let sent = count_tokens(&msg);
            (msg, sent)
        }
        unknown => {
            let header = build_header(file_ref, short, ext, content, line_count, true);
            let out = format!(
                "[WARNING: unknown mode '{unknown}', falling back to full — valid modes: {}]\n{header}\n{content}",
                lean_ctx::core::mcp_manifest::READ_MODES.join(", ")
            );
            let sent = count_tokens(&out);
            (out, sent)
        }
    }
}

/// When a task is active, find the symbol whose name best matches a task
/// keyword and return its body as numbered source lines (capped).
///
/// `map`/`signatures` stay compact but include the one symbol body the agent is
/// most likely about to read, avoiding a follow-up full read. Uses the
/// tree-sitter chunk extractor (which carries spans + body across languages); a
/// no-op when tree-sitter is unavailable.
#[cfg(not(feature = "tree-sitter"))]
pub(crate) fn task_relevant_body(
    _content: &str,
    _file_path: &str,
    _ext: &str,
    _task: Option<&str>,
) -> Option<String> {
    None
}

#[cfg(feature = "tree-sitter")]
pub(crate) fn task_relevant_body(
    content: &str,
    file_path: &str,
    ext: &str,
    task: Option<&str>,
) -> Option<String> {
    const MAX_BODY_LINES: usize = 80;

    let task = task.map(str::trim).filter(|t| !t.is_empty())?;
    let (_files, keywords) = lean_ctx::core::task_relevance::parse_task_hints(task);
    if keywords.is_empty() {
        return None;
    }
    let kw_lower: Vec<String> = keywords.iter().map(|k| k.to_lowercase()).collect();

    let chunks = lean_ctx::core::chunks_ts::extract_chunks_ts(file_path, content, ext)?;

    // Score: exact name match (2) beats substring overlap (1).
    let mut best_idx: Option<usize> = None;
    let mut best_score = 0u8;
    for (i, ch) in chunks.iter().enumerate() {
        if ch.symbol_name.is_empty() {
            continue;
        }
        let name_l = ch.symbol_name.to_lowercase();
        let substr = kw_lower
            .iter()
            .any(|k| k.len() >= 3 && (name_l.contains(k.as_str()) || k.contains(name_l.as_str())));
        let score = if kw_lower.contains(&name_l) {
            2
        } else {
            u8::from(substr)
        };
        if score > best_score {
            best_score = score;
            best_idx = Some(i);
        }
    }

    let ch = &chunks[best_idx?];
    let body_lines: Vec<&str> = ch.content.lines().collect();
    let total = body_lines.len();
    let shown = total.min(MAX_BODY_LINES);
    let body: String = body_lines[..shown]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{:>4}|{l}", ch.start_line + i))
        .collect::<Vec<_>>()
        .join("\n");
    let truncated = if shown < total {
        format!(
            "\n  … +{} lines — ctx_read(mode=\"lines:{}-{}\")",
            total - shown,
            ch.start_line + shown,
            ch.end_line
        )
    } else {
        String::new()
    };
    Some(format!(
        "  ▸ body {} L{}-{}:\n{body}{truncated}",
        ch.symbol_name, ch.start_line, ch.end_line
    ))
}

/// One-line explainer appended whenever a `lines:` payload uses a comma —
/// comma means multi-select, and a caller who meant a `N-M` span must be able
/// to see that from the output (limitations #7). Shared with the CLI arm.
pub const LINES_COMMA_HINT: &str = "\n[lines: comma = multi-select (e.g. 5,10-20 picks line 5 and lines 10-20); use N-M for one span]";

/// Marker for a map/signatures view that extracted nothing — a language with
/// no grammar/regex coverage must be distinguishable from a file with no API
/// (limitations audit, #4). Shared with the CLI arms.
pub fn no_structure_marker(ext: &str) -> String {
    format!(
        "\n  [no extractable structure for .{ext} — header only; use mode=\"lines:N-M\" or \"full\"]"
    )
}

pub fn extract_line_range(content: &str, range_str: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let selected: Vec<String> = selected_line_numbers(lines.len(), range_str)
        .into_iter()
        .map(|n| format!("{n:>4}| {}", lines[n - 1]))
        .collect();
    if selected.is_empty() {
        "No lines matched the range.".to_string()
    } else {
        selected.join("\n")
    }
}

/// The 1-based line numbers a `lines:` payload selects from a file of `total`
/// lines, in the order of its comma parts.
fn selected_line_numbers(total: usize, range_str: &str) -> Vec<usize> {
    let mut selected = Vec::new();
    for part in range_str.split(',') {
        let part = part.trim();
        if let Some(count_s) = part.strip_prefix('-') {
            // #1759: `-N` is a tail window — the last N lines. This arm must
            // precede `split_once('-')`, which would otherwise read `-3` as
            // the span `""-"3"` and print the FIRST three lines instead.
            if let Ok(count) = count_s.trim().parse::<usize>()
                && count >= 1
            {
                selected.extend(total.saturating_sub(count) + 1..=total);
            }
        } else if let Some((start_s, end_s)) = part.split_once('-') {
            let start = start_s.trim().parse::<usize>().unwrap_or(1).max(1);
            let end = end_s.trim().parse::<usize>().unwrap_or(total).min(total);
            selected.extend(start..=end);
        } else if let Ok(n) = part.parse::<usize>()
            && n >= 1
            && n <= total
        {
            selected.push(n);
        }
    }
    selected
}

/// The raw lines a line-window mode (`lines:…`, `anchored:N-M`) asks for: what a
/// native ranged read or `sed -n` returns for the same request. `None` for every
/// mode that reads the whole file.
pub fn requested_text(content: &str, mode: &str) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    if let Some(range) = mode.strip_prefix("lines:") {
        let picked: Vec<&str> = selected_line_numbers(lines.len(), range)
            .into_iter()
            .map(|n| lines[n - 1])
            .collect();
        return Some(picked.join("\n"));
    }
    let (start, end) = parse_anchored_range(mode.strip_prefix("anchored:")?, lines.len());
    Some(slice_window(content, start, end).0)
}

/// Token baseline of a read: the requested lines for a line window, else the whole
/// file (`file_tokens`). Savings are measured against this, so a window never books
/// the lines nobody asked for.
pub fn requested_baseline_tokens(content: &str, mode: &str, file_tokens: usize) -> usize {
    requested_text(content, mode).map_or(file_tokens, |text| count_tokens(&text))
}

/// Parses a single `"start-end"` (or bare `"start"`, meaning "to EOF") window
/// payload for `anchored:N-M` (#811). Single-span only — unlike `lines:`,
/// an anchored window feeds `ctx_patch`, which edits one contiguous region at
/// a time, so comma multi-select isn't needed here.
fn parse_anchored_range(range_str: &str, total: usize) -> (usize, usize) {
    if let Some((s, e)) = range_str.split_once('-') {
        let start = s.trim().parse::<usize>().unwrap_or(1).max(1);
        let end = e.trim().parse::<usize>().unwrap_or(total).min(total);
        (start, end)
    } else {
        let start = range_str.trim().parse::<usize>().unwrap_or(1).max(1);
        (start, total)
    }
}

/// Slices `content` to 1-based inclusive `[start, end]`, clamped to the
/// file's real bounds. Returns the joined body and the clamped `(start, end)`
/// actually served — shared by the in-memory `anchored:N-M` render path.
fn slice_window(content: &str, start: usize, end: usize) -> (String, usize, usize) {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let start = start.max(1).min(total.max(1));
    let end = end.min(total);
    let body = if total > 0 && end >= start {
        lines[start - 1..end].join("\n")
    } else {
        String::new()
    };
    (body, start, end)
}

/// Shared, `Copy` bundle of the per-call rendering context threaded to the
/// per-mode `render_*` helpers extracted from `process_mode_tuned` (keeps each
/// mode arm testable and the dispatcher a thin `match`).
#[derive(Clone, Copy)]
struct RenderCtx<'a> {
    file_ref: &'a str,
    short: &'a str,
    ext: &'a str,
    file_path: &'a str,
    original_tokens: usize,
    crp_mode: CrpMode,
    line_count: usize,
    task: Option<&'a str>,
}

fn render_signatures(content: &str, ctx: RenderCtx<'_>) -> (String, usize) {
    let RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        crp_mode,
        line_count,
        task,
    } = ctx;
    let sigs = signatures::extract_signatures(content, ext);
    let dep_info = deps::extract_deps(content, ext);

    let mut output = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
        format!("{file_ref}={short} {line_count}L")
    } else {
        format!("{short} {line_count}L")
    };
    if !dep_info.imports.is_empty() {
        let imports_str: Vec<&str> = dep_info
            .imports
            .iter()
            .take(8)
            .map(std::string::String::as_str)
            .collect();
        output.push_str(&format!("\n deps {}", imports_str.join(",")));
    }
    // Self-describing outputs (GL #580): symbol notation always ships
    // its own one-line legend so vanilla agents can read it.
    if crp_mode.is_tdd() {
        let refs: Vec<&signatures::Signature> = sigs.iter().collect();
        let legend = signatures::tdd_legend(&refs);
        if !legend.is_empty() {
            output.push('\n');
            output.push_str(&legend);
        }
    }
    let health = health_annotations(content, ext);
    let refs: Vec<&signatures::Signature> = sigs.iter().collect();
    let (lines, budget_note) =
        super::outline_budget::outline_lines(&refs, crp_mode.is_tdd(), &health);
    for line in lines.iter().chain(budget_note.iter()) {
        output.push('\n');
        output.push_str(line);
    }
    // Same honesty rule as map: an empty signature view for a language
    // without an extractor must be labeled (limitations audit, #4).
    if sigs.is_empty() && dep_info.imports.is_empty() {
        output.push_str(&no_structure_marker(ext));
    }
    if let Some(body) = task_relevant_body(content, file_path, ext, task) {
        output.push('\n');
        output.push_str(&body);
    }
    // JIT disclosure (GL#447): signatures carry L-spans, so point at the
    // targeted range expansion before the full-read escalation.
    if lean_ctx::core::profiles::active_profile()
        .output_hints
        .compressed_hint()
        && !sigs.is_empty()
    {
        output.push_str(&format!(
                    "\n  ↳ expand a symbol: ctx_read(\"{file_path}\", mode=\"lines:N-M\") using the spans above"
                ));
        // Located symbols are addressable as stable handles (#607).
        output.push_str(&format!("\n  {}", lean_ctx::core::handle::USAGE_HINT));
    }
    let sent = count_tokens(&output);
    (
        append_compressed_hint(
            &protocol::append_savings(&output, original_tokens, sent),
            file_path,
        ),
        sent,
    )
}

fn render_map(content: &str, ctx: RenderCtx<'_>) -> (String, usize) {
    let RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        crp_mode,
        line_count,
        task,
    } = ctx;
    if ext == "php"
        && let Some(php_map) = lean_ctx::core::patterns::php::compress_php_map(content, short)
    {
        let output = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
            format!("{file_ref}={short} {line_count}L\n{php_map}")
        } else {
            format!("{short} {line_count}L\n{php_map}")
        };
        let sent = count_tokens(&output);
        let output = protocol::append_savings(&output, original_tokens, sent);
        return (append_compressed_hint(&output, file_path), sent);
    }

    let structured = match ext {
        "md" | "mdx" | "rst" => lean_ctx::core::structured_read::extract_markdown_outline(content),
        "json" => lean_ctx::core::structured_read::extract_json_structure(content),
        "yaml" | "yml" => lean_ctx::core::structured_read::extract_yaml_structure(content),
        "toml" => lean_ctx::core::structured_read::extract_toml_structure(content),
        _ if file_path.to_lowercase().ends_with(".lock")
            || file_path.to_lowercase().ends_with("go.sum") =>
        {
            lean_ctx::core::structured_read::extract_lock_summary(content, file_path)
        }
        _ => String::new(),
    };

    if !structured.is_empty() {
        let mut output = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
            format!("{file_ref}={short} {line_count}L\n{structured}")
        } else {
            format!("{short} {line_count}L\n{structured}")
        };
        let sent = count_tokens(&output);
        output = protocol::append_savings(&output, original_tokens, sent);
        return (append_compressed_hint(&output, file_path), sent);
    }

    let sigs = signatures::extract_signatures(content, ext);
    let dep_info = deps::extract_deps(content, ext);

    let mut output = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
        format!("{file_ref}={short} {line_count}L")
    } else {
        format!("{short} {line_count}L")
    };

    if !dep_info.imports.is_empty() {
        output.push_str("\n  deps: ");
        output.push_str(&dep_info.imports.join(", "));
    }

    let key_sigs: Vec<&signatures::Signature> = sigs
        .iter()
        .filter(|s| s.is_exported || s.indent == 0)
        .collect();

    // Drop exports the API section already lists with full signatures
    // (pure redundant tokens in map mode, #361).
    let extra_exports = signatures::exports_not_in_signatures(&dep_info.exports, &key_sigs);
    if !extra_exports.is_empty() {
        output.push_str("\n  exports: ");
        output.push_str(&extra_exports.join(", "));
    }

    if !key_sigs.is_empty() {
        output.push_str("\n  API:");
        // Self-describing outputs (GL #580): legend precedes symbols.
        if crp_mode.is_tdd() {
            let legend = signatures::tdd_legend(&key_sigs);
            if !legend.is_empty() {
                output.push_str(&format!(" {legend}"));
            }
        }
        let health = health_annotations(content, ext);
        let (lines, budget_note) =
            super::outline_budget::outline_lines(&key_sigs, crp_mode.is_tdd(), &health);
        for line in &lines {
            output.push_str("\n    ");
            output.push_str(line);
        }
        if let Some(note) = budget_note {
            output.push_str("\n  ");
            output.push_str(&note);
        }
    }

    // Nothing extractable (no grammar/regex coverage for this language):
    // an information-free map must say so, or the caller reads the bare
    // header as "this file has no API" (limitations audit, #4 residual).
    if key_sigs.is_empty() && dep_info.imports.is_empty() && extra_exports.is_empty() {
        output.push_str(&no_structure_marker(ext));
    }

    if let Some(body) = task_relevant_body(content, file_path, ext, task) {
        output.push('\n');
        output.push_str(&body);
    }
    // Located symbols are addressable as stable handles (#607).
    if lean_ctx::core::profiles::active_profile()
        .output_hints
        .compressed_hint()
        && !key_sigs.is_empty()
    {
        output.push_str(&format!("\n  {}", lean_ctx::core::handle::USAGE_HINT));
    }

    let sent = count_tokens(&output);
    (
        append_compressed_hint(
            &protocol::append_savings(&output, original_tokens, sent),
            file_path,
        ),
        sent,
    )
}

fn render_aggressive(content: &str, ctx: RenderCtx<'_>) -> (String, usize) {
    let RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        line_count,
        ..
    } = ctx;
    // Structured JSON (#936): a redundant array-of-objects compacts far
    // better — and losslessly — through the shared `json_crush` core than
    // generic text pruning, which mangles structure. Fires only when it
    // at least halves the file and shrinks the token count; the exact
    // bytes stay recoverable via a `full`/`raw` re-read.
    if ext == "json"
        && let Some(crushed) = lean_ctx::core::json_crush::crush_text_if_beneficial(content)
    {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let body = format!("{header}\n{crushed}");
        let sent = count_tokens(&body);
        if monotonic_check(original_tokens, sent) {
            let savings = protocol::format_savings(original_tokens, sent);
            return (
                append_compressed_hint(&format!("{body}\n{savings}"), file_path),
                sent,
            );
        }
        return raw_fallback(file_path, content, original_tokens, sent);
    }

    // Tabular data (CSV/TSV, #982): a redundant table hoists its constant
    // columns once through the columnar crusher (lossless); the exact
    // bytes stay recoverable via a `full`/`raw` re-read.
    if let Some(delim) = compressor::tabular_delimiter(Some(ext))
        && let Some(crushed) =
            lean_ctx::core::tabular_crush::crush_text_if_beneficial(content, delim)
    {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let body = format!("{header}\n{crushed}");
        let sent = count_tokens(&body);
        if monotonic_check(original_tokens, sent) {
            let savings = protocol::format_savings(original_tokens, sent);
            return (
                append_compressed_hint(&format!("{body}\n{savings}"), file_path),
                sent,
            );
        }
        return raw_fallback(file_path, content, original_tokens, sent);
    }

    // YAML (#985): a verbose document compacts losslessly to compact JSON
    // through the shared crusher (formatting dropped, redundant
    // `items`/`list` arrays factored); the exact bytes stay recoverable
    // via a `full`/`raw` re-read.
    if compressor::is_yaml_ext(Some(ext))
        && let Some(crushed) = lean_ctx::core::yaml_crush::crush_text_if_beneficial(content)
    {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let body = format!("{header}\n{crushed}");
        let sent = count_tokens(&body);
        if monotonic_check(original_tokens, sent) {
            let savings = protocol::format_savings(original_tokens, sent);
            return (
                append_compressed_hint(&format!("{body}\n{savings}"), file_path),
                sent,
            );
        }
        return raw_fallback(file_path, content, original_tokens, sent);
    }

    #[cfg(feature = "tree-sitter")]
    let ast_pruned = lean_ctx::core::signatures_ts::ast_prune(content, ext);
    #[cfg(not(feature = "tree-sitter"))]
    let ast_pruned: Option<String> = None;

    let base = ast_pruned.as_deref().unwrap_or(content);

    let session_intent =
        lean_ctx::core::session::caller::with(|s| s.active_structured_intent.clone()).flatten();
    let raw = if let Some(ref intent) = session_intent {
        compressor::task_aware_compress(base, Some(ext), intent)
    } else {
        compressor::aggressive_compress(base, Some(ext))
    };
    let compressed = compressor::safeguard_ratio(content, &raw);
    let header = build_header(file_ref, short, ext, content, line_count, true);

    let mut sym = SymbolMap::new();
    let idents = symbol_map::extract_identifiers(&compressed, &[ext]);
    for ident in &idents {
        sym.register(ident);
    }

    if symbol_map::substitution_enabled() && sym.len() >= 3 {
        let sym_table = sym.format_table();
        let sym_applied = sym.apply(&compressed);
        let orig_tok = count_tokens(&compressed);
        let comp_tok = count_tokens(&sym_applied) + count_tokens(&sym_table);
        let net = orig_tok.saturating_sub(comp_tok);
        if orig_tok > 0 && net * 100 / orig_tok >= 5 {
            if !monotonic_check(original_tokens, comp_tok) {
                return raw_fallback(file_path, content, original_tokens, comp_tok);
            }
            let savings = protocol::format_savings(original_tokens, comp_tok);
            return (
                append_compressed_hint(
                    &format!("{header}\n{sym_applied}{sym_table}\n{savings}"),
                    file_path,
                ),
                comp_tok,
            );
        }
        if !monotonic_check(original_tokens, orig_tok) {
            return raw_fallback(file_path, content, original_tokens, orig_tok);
        }
        let savings = protocol::format_savings(original_tokens, orig_tok);
        return (
            append_compressed_hint(&format!("{header}\n{compressed}\n{savings}"), file_path),
            orig_tok,
        );
    }

    let sent = count_tokens(&compressed);
    if !monotonic_check(original_tokens, sent) {
        return raw_fallback(file_path, content, original_tokens, sent);
    }
    let savings = protocol::format_savings(original_tokens, sent);
    (
        append_compressed_hint(&format!("{header}\n{compressed}\n{savings}"), file_path),
        sent,
    )
}

fn render_entropy(content: &str, ctx: RenderCtx<'_>, tuning: &ReadTuning<'_>) -> (String, usize) {
    let RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        line_count,
        task,
        ..
    } = ctx;
    // Query-conditioned IB (#542) — relevance source chain: explicit
    // task param > active session intent > last semantic-search query.
    let task_kws: Vec<String> = task
        .filter(|t| !t.trim().is_empty())
        .map(|t| lean_ctx::core::task_relevance::parse_task_hints(t).1)
        .filter(|kws| !kws.is_empty())
        .or_else(|| {
            // The caller's own session, never another agent's (I07/S03).
            lean_ctx::core::session::caller::with(|session| {
                if let Some(intent) = &session.active_structured_intent
                    && !intent.keywords.is_empty()
                {
                    return Some(intent.keywords.clone());
                }
                let q = session.last_semantic_query.as_deref()?;
                let kws = lean_ctx::core::task_relevance::parse_task_hints(q).1;
                (!kws.is_empty()).then_some(kws)
            })
            .flatten()
        })
        .unwrap_or_default();
    let result = match (task_kws.is_empty(), tuning.aggressiveness) {
        // Aggressiveness overrides the file-adaptive BPE-entropy threshold for
        // the plain (no task keywords) path; task-conditioned entropy
        // keeps its own relevance-aware thresholds.
        (true, Some(a)) => entropy::entropy_compress_with_threshold(
            content,
            file_path,
            AggressivenessProfile::from_level(a).bpe_entropy,
            tuning.protect,
        ),
        (true, None) => entropy::entropy_compress_adaptive(content, file_path, tuning.protect),
        (false, _) => entropy::entropy_compress_task_conditioned(
            content,
            file_path,
            &task_kws,
            tuning.protect,
        ),
    };
    let avg_h = entropy::analyze_entropy(content).avg_entropy;
    let header = build_header(file_ref, short, ext, content, line_count, false);
    let output = format!(
        "{header} H̄={avg_h:.1}{}\n{}",
        techniques_tag(&result.techniques),
        result.output
    );
    finish_lossy_view(&output, content, original_tokens, file_path)
}

/// Appends the savings line and recovery hint to a lossy view, and keeps the
/// view only when what is *delivered* still beats the raw file (#361). The
/// footer counts: an entropy view a few tokens under raw on a CRLF checkout
/// went over it once the footer was added, with no "no compression" notice.
fn finish_lossy_view(
    output: &str,
    content: &str,
    original_tokens: usize,
    file_path: &str,
) -> (String, usize) {
    let sent = count_tokens(output);
    if !monotonic_check(original_tokens, sent) {
        return raw_fallback(file_path, content, original_tokens, sent);
    }
    let savings = protocol::format_savings(original_tokens, sent);
    let delivered = append_compressed_hint(&format!("{output}\n{savings}"), file_path);
    if !monotonic_check(original_tokens, count_tokens(&delivered)) {
        return raw_fallback(file_path, content, original_tokens, sent);
    }
    (delivered, sent)
}

/// Renders a task-mode selection as numbered lines with explicit gap markers.
///
/// Task mode returns *fragments*. Delivered bare they read like a small,
/// complete file: nothing says where a fragment sits or that anything was
/// dropped between two adjacent lines, so the view gives a false picture of the
/// source (#1589). `N|` matches the numbering `lines:N-M` and `anchored` use,
/// so the numbers double as coordinates for the follow-up read or patch.
fn render_task_selection(keywords: &[String], selected: &[(usize, &str)]) -> String {
    let mut out = format!("[task: {}]", keywords.join(", "));
    let mut prev_line: Option<usize> = None;
    for (idx, line) in selected {
        let lineno = idx + 1;
        if let Some(prev) = prev_line
            && lineno > prev + 1
        {
            let skipped = lineno - prev - 1;
            out.push_str(&format!("\n… {skipped}L"));
        }
        out.push_str(&format!("\n{lineno}|{line}"));
        prev_line = Some(lineno);
    }
    out
}

fn render_task_mode(content: &str, ctx: RenderCtx<'_>, tuning: &ReadTuning<'_>) -> (String, usize) {
    let RenderCtx {
        file_ref,
        short,
        ext,
        file_path,
        original_tokens,
        line_count,
        task,
        ..
    } = ctx;
    let task_str = task.unwrap_or("");
    if task_str.is_empty() {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let out = format!("{header}\n{content}\n[task mode: no task set — returned full]");
        let sent = count_tokens(&out);
        return (out, sent);
    }
    let (_files, keywords) = lean_ctx::core::task_relevance::parse_task_hints(task_str);
    if keywords.is_empty() {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let out =
            format!("{header}\n{content}\n[task mode: no keywords extracted — returned full]");
        let sent = count_tokens(&out);
        return (out, sent);
    }
    // #840: small files save too few tokens to justify the risk of dropping
    // relevant content. Degrade to full — the agent gets the complete file
    // for a negligible token cost and avoids the "had to retry with mode=full"
    // round-trip that the issue reported.
    const TASK_MIN_LINES: usize = 250;
    if line_count < TASK_MIN_LINES {
        let header = build_header(file_ref, short, ext, content, line_count, true);
        let out = format!(
            "{header}\n{content}\n[task mode: file below {TASK_MIN_LINES}L threshold — returned full]"
        );
        let sent = count_tokens(&out);
        return (out, sent);
    }
    // Aggressiveness tightens the IB keep-budget; default 0.3 preserved
    // when the knob is unset.
    let ib_budget = tuning.aggressiveness.map_or(0.3, |a| {
        AggressivenessProfile::from_level(a).ib_budget_ratio
    });
    let is_markdown = matches!(ext, "md" | "markdown" | "mdx" | "rst");
    let filtered = if is_markdown {
        lean_ctx::core::task_relevance::information_bottleneck_filter_with_headers(
            content,
            &keywords,
            ib_budget,
            tuning.protect,
            true,
        )
    } else {
        // #1589: code fragments need coordinates. Prose does not — markdown
        // keeps its section-header reconstruction instead.
        let selected = lean_ctx::core::task_relevance::ib_select(
            content,
            &keywords,
            ib_budget,
            None,
            tuning.protect,
        );
        render_task_selection(&keywords, &selected)
    };
    let filtered_lines = filtered.lines().count();
    let header = if lean_ctx::core::protocol::meta_visible() && !file_ref.is_empty() {
        format!("{file_ref}={short} {line_count}L [task-filtered: {line_count}→{filtered_lines}]")
    } else {
        format!("{short} {line_count}L [task-filtered: {line_count}→{filtered_lines}]")
    };
    let graph_ctx = if lean_ctx::core::profiles::active_profile()
        .output_hints
        .graph_context_block()
    {
        let project_root = detect_project_root(file_path);
        lean_ctx::core::graph_context::build_graph_context(
            file_path,
            &project_root,
            Some(lean_ctx::core::graph_context::GraphContextOptions::default()),
        )
        .map(|c| lean_ctx::core::graph_context::format_graph_context(&c))
        .unwrap_or_default()
    } else {
        String::new()
    };

    let sent = count_tokens(&filtered) + count_tokens(&header) + count_tokens(&graph_ctx);
    if !monotonic_check(original_tokens, sent) {
        return raw_fallback(file_path, content, original_tokens, sent);
    }
    let savings = protocol::format_savings(original_tokens, sent);
    (
        append_compressed_hint(
            &format!("{header}\n{filtered}{graph_ctx}\n{savings}"),
            file_path,
        ),
        sent,
    )
}

#[cfg(test)]
mod render_tests {
    use super::techniques_tag;

    /// The full conformance scorecard, read-mode accuracy included, passes
    /// with this renderer registered.
    #[test]
    fn conformance_suite_passes_with_the_read_renderer() {
        super::register_conformance_renderer();
        let card = lean_ctx::core::conformance::run();
        assert!(
            card.all_passed(),
            "conformance failures: {:?}",
            card.failures()
        );
        assert!(
            card.checks.iter().any(|c| c.category == "accuracy"
                && c.name.starts_with("read_mode_keeps_symbols:")),
            "the read-mode accuracy checks ran"
        );
    }

    #[test]
    fn techniques_tag_omits_empty_brackets() {
        // An incompressible file leaves no techniques — the header must not
        // carry an empty ` []` field (#509 output-waste audit).
        assert_eq!(techniques_tag(&[]), "");
    }

    #[test]
    fn techniques_tag_wraps_nonempty_with_leading_space() {
        assert_eq!(
            techniques_tag(&["⊘ 3 low-entropy lines".to_string(), "⊘ 2 dups".to_string()]),
            " [⊘ 3 low-entropy lines, ⊘ 2 dups]"
        );
    }

    #[test]
    fn techniques_tag_single() {
        assert_eq!(
            techniques_tag(&["density target=0.40".to_string()]),
            " [density target=0.40]"
        );
    }

    /// #1584: `diff` reaching the whole-file dispatcher used to be reported as
    /// an *unknown* mode and answered with the entire file under a warning —
    /// the caller paid full tokens for a delta they never got. It now answers
    /// in one bounded line that names the way to get a real delta.
    #[test]
    fn diff_mode_never_falls_through_to_the_unknown_mode_dump() {
        let content = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let (out, _) = super::process_mode_tuned(
            content,
            "diff",
            "",
            "sample.rs",
            "rs",
            32,
            crate::tools::CrpMode::Off,
            "sample.rs",
            None,
            super::ReadTuning {
                aggressiveness: None,
                protect: &[],
            },
        );
        assert!(
            !out.contains("unknown mode"),
            "diff is a documented mode, not an unknown one: {out}"
        );
        assert!(
            !out.contains("fn b()"),
            "the fallback must not dump the file the caller did not ask for: {out}"
        );
        assert!(
            out.contains("mode=full"),
            "it must name the way forward: {out}"
        );
    }

    /// #1584: when a mode really is unknown, the warning names what is valid
    /// instead of leaving the caller to guess — the schema list and the runtime
    /// now come from one constant, which is what let `diff` drift apart.
    #[test]
    fn unknown_mode_warning_names_the_valid_modes() {
        let (out, _) = super::process_mode_tuned(
            "fn a() {}\n",
            "definitely-not-a-mode",
            "",
            "sample.rs",
            "rs",
            8,
            crate::tools::CrpMode::Off,
            "sample.rs",
            None,
            super::ReadTuning {
                aggressiveness: None,
                protect: &[],
            },
        );
        assert!(
            out.contains("unknown mode 'definitely-not-a-mode'"),
            "{out}"
        );
        for mode in lean_ctx::core::mcp_manifest::READ_MODES {
            assert!(out.contains(mode), "warning must list `{mode}`: {out}");
        }
    }
}
