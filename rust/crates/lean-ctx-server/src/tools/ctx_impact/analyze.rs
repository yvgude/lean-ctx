// SPDX-License-Identifier: Apache-2.0
use super::{GRAPH_SOURCE_EXTS, build, open_graph};
use crate::tools::graph_meta::{graph_summary, project_meta};
use crate::tools::output_format::{OutputFormat, parse_format};
use lean_ctx::core::graph_index::rust_modules;
use lean_ctx::core::property_graph::{CodeGraph, DependencyChain, EdgeKind, ImpactResult};
use lean_ctx::core::tokens::count_tokens;
use lean_ctx_ext::core::git_util::{git_dirty, git_out};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;

pub fn handle(
    action: &str,
    path: Option<&str>,
    root: &str,
    depth: Option<usize>,
    format: Option<&str>,
) -> String {
    let fmt = match parse_format(format) {
        Ok(f) => f,
        Err(e) => return e,
    };

    match action {
        "analyze" => handle_analyze(path, root, depth.unwrap_or(5), fmt),
        "diff" => handle_diff(root, depth.unwrap_or(5), fmt),
        "chain" => handle_chain(path, root, fmt),
        "build" => build::handle_build(root, fmt),
        "update" => build::handle_update(root, fmt),
        "status" => handle_status(root, fmt),
        "parity" => handle_parity(root, fmt),
        _ => "Unknown action. Use: analyze, diff, chain, build, status, update, parity".to_string(),
    }
}

/// Shadow-mode parity proof (#682.3): build an in-memory PropertyGraph from the
/// current graph_index and quantify whether PG reproduces everything the
/// facade exposes (symbols, edges, dependencies) before any backend flip.
fn handle_parity(root: &str, fmt: OutputFormat) -> String {
    // Compare the *fresh extractor* output (a real graph_index scan, built
    // in-memory from the file walk + signature extraction) against a
    // PropertyGraph populated from it — the genuine "mirror is lossless"
    // invariant. Loading the persisted index would be circular since #696 C4
    // (it is itself materialized from the PG), yielding a meaningless trivially
    // lossless result, so always rescan to keep this a real proof.
    let index = lean_ctx::core::graph_index::scan_with_content_cache(root).0;

    let report = match lean_ctx_ext::core::graph_parity::compare(&index) {
        Ok(r) => r,
        Err(e) => return format!("Parity comparison failed: {e}"),
    };

    match fmt {
        OutputFormat::Json => {
            let v = json!({
                "tool": "ctx_impact",
                "action": "parity",
                "lossless": report.is_lossless(),
                "files": report.files,
                "symbols": { "gi": report.symbol_count_gi, "pg": report.symbol_count_pg,
                             "matched": report.symbols_matched, "checked": report.symbols_checked },
                "edges": { "gi": report.edge_count_gi, "pg": report.edge_count_pg,
                           "superset": report.edge_pairs_lossless },
                "dependencies": { "lossless": report.dependencies_lossless,
                                  "checked": report.files_checked, "extra": report.dependencies_extra },
                "dependents": { "lossless": report.dependents_lossless, "checked": report.files_checked },
                "divergences": report.divergences,
            });
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let body = lean_ctx_ext::core::graph_parity::format_report(&report);
            let tokens = count_tokens(&body);
            format!("{body}\n[ctx_impact parity: {tokens} tok]")
        }
    }
}

/// Open the property graph for a *query*, rebuilding first when it cannot be
/// trusted: either empty (never built) or produced by an engine older than
/// [`lean_ctx::core::property_graph::GRAPH_ENGINE_VERSION`] — e.g. an upgraded
/// install whose graph predates the C#/Java `type_ref` edges (GH #398). The
/// rebuild is one-shot and idempotent: a fresh build stamps the current engine
/// version, so a healthy graph is returned without rebuilding.
fn open_graph_fresh(root: &str) -> Result<CodeGraph, String> {
    let graph = open_graph(root)?;
    let empty = graph.node_count().unwrap_or(0) == 0;
    let outdated = !empty && lean_ctx::core::property_graph::engine_outdated(root);
    if empty || outdated {
        drop(graph);
        let build_result = build::handle_build(root, OutputFormat::Text);
        tracing::info!(
            "Rebuilt property graph before impact query ({}): {}",
            if empty { "empty" } else { "engine outdated" },
            &build_result[..build_result.len().min(100)]
        );
        return open_graph(root);
    }
    Ok(graph)
}

fn handle_analyze(path: Option<&str>, root: &str, max_depth: usize, fmt: OutputFormat) -> String {
    let Some(target) = path else {
        return "path is required for 'analyze' action".to_string();
    };

    let graph = match open_graph_fresh(root) {
        Ok(g) => g,
        Err(e) => return e,
    };

    if graph.node_count().unwrap_or(0) == 0 {
        return "Graph is empty after auto-build. No supported source files found.".to_string();
    }

    let rel_target = graph_target_key(target, root);

    // 1) Direct file-node match — the documented contract (a file path).
    if super::served_file_node(&graph, &rel_target) {
        let semantic = verify_references(&graph, root, std::slice::from_ref(&rel_target));
        let impact = match super::served_impact(&graph, &rel_target, max_depth) {
            Ok(r) => r,
            Err(e) => return format!("Impact analysis failed: {e}"),
        };
        let unknown = rust_dependents_unknown(&graph, &rel_target);
        return format_impact(&impact, &rel_target, root, fmt, semantic.as_ref(), unknown);
    }

    // 2) Symbol-name fallback (GH #398): callers — and LLMs — routinely ask for
    //    the impact of a *class/type* by name (`ctx_impact analyze ArcPoint`)
    //    rather than its file path. Resolve the bare name to the file(s) that
    //    define it and report their combined blast radius, instead of the
    //    misleading "leaf node" answer a non-file target produced before.
    let symbol = symbol_query_name(target);
    if !symbol.is_empty()
        && let Ok(def_files) = super::served_def_files(&graph, &symbol)
        && !def_files.is_empty()
    {
        return analyze_symbol(&graph, &symbol, &def_files, root, max_depth, fmt);
    }

    // 3) Neither a file nor a known symbol: an actionable diagnostic beats a
    //    false "no impact".
    analyze_unresolved(&graph, target, &rel_target, root, fmt)
}

/// Outcome of the on-demand semantic check of who uses the changed files.
struct ReferencesCheck {
    /// Files the backend verified as users (sorted).
    users: BTreeSet<String>,
    /// Every symbol of every checked file got a definitive answer.
    complete: bool,
    backend: Option<String>,
}

impl ReferencesCheck {
    fn text_line(&self) -> String {
        let via = self
            .backend
            .as_deref()
            .map_or_else(String::new, |b| format!(" via {b}"));
        let partial = if self.complete {
            ""
        } else {
            " (partial: budget or backend limits)"
        };
        format!(
            "Semantic check: {} direct user file(s) verified by references{via}{partial}\n",
            self.users.len()
        )
    }

    fn json(&self) -> Value {
        json!({
            "verified_users": self.users,
            "complete": self.complete,
            "backend": self.backend,
        })
    }
}

/// Verifies who really uses `files` (at most three): one `references`
/// question per symbol they declare, bounded and cached per project
/// revision, recorded as verified `references` edges — so the propagation
/// that follows rests on facts wherever the backend can provide them.
/// Skipped (`None`) when no backend could answer without starting one, or
/// none answered.
fn verify_references(graph: &CodeGraph, root: &str, files: &[String]) -> Option<ReferencesCheck> {
    use lean_ctx::core::call_graph::{CallGraphInputs, current_file_hashes};
    use lean_ctx::core::config::SemanticMode;
    use lean_ctx::core::semantic::relations::{Relation, RelationBudget, resolve_relation_edges};
    use lean_ctx::lsp::router::StartPolicy;

    let mode = SemanticMode::for_project(root);
    let policy = match mode {
        SemanticMode::Off => return None,
        SemanticMode::Auto => StartPolicy::ReuseOnly,
        SemanticMode::Eager => StartPolicy::Lazy,
    };
    let files: Vec<&String> = files
        .iter()
        .take(3)
        .filter(|f| lean_ctx::core::semantic::resolve::backend_may_answer(root, f, policy))
        .collect();
    if files.is_empty() {
        return None;
    }
    let started = std::time::Instant::now();
    let inputs = CallGraphInputs::open(root);
    let inputs_ms = started.elapsed().as_millis();
    let hashes = current_file_hashes(&inputs);
    let prepared_ms = started.elapsed().as_millis();
    let mut check = ReferencesCheck {
        users: BTreeSet::new(),
        complete: true,
        backend: None,
    };
    let mut answered = false;
    for file in files {
        let pass = resolve_relation_edges(
            graph,
            root,
            &inputs,
            &hashes,
            mode,
            Relation::References,
            Some(file),
            RelationBudget::INTERACTIVE,
        );
        let settled = pass.settled.contains(file.as_str());
        answered |= pass.answered > 0;
        check.complete &= settled;
        lean_ctx::core::graph_enricher::apply_relation_edges(
            graph,
            Relation::References,
            &pass,
            |_, _| false,
        )
        .ok()?;
        for e in pass.edges {
            check.backend.get_or_insert(e.backend);
            // A user file is named and counted only while it is served (G04).
            if graph.serves_file(&e.from) {
                check.users.insert(e.from);
            }
        }
    }
    tracing::debug!(
        target: "lean_ctx::semantic",
        "ctx_impact references: inputs {inputs_ms} ms, +hashes {prepared_ms} ms, total {} ms, {} users, complete {}",
        started.elapsed().as_millis(),
        check.users.len(),
        check.complete
    );
    answered.then_some(check)
}

/// Why the dependents of the Rust file `file` cannot be known from the graph,
/// or `None` when its resolution is complete (or it is not a Rust file). Same
/// criteria as `ctx_graph impact` (gh-2269): Rust paths reach a file only
/// through its crate's module tree, so a file no `mod` declaration places in
/// it has unresolved users, and a crate root's users are recorded against the
/// modules that define the used items. An empty dependent set is then not
/// proof that nothing depends on the file.
fn rust_dependents_unknown(graph: &CodeGraph, file: &str) -> Option<&'static str> {
    if Path::new(file).extension().is_none_or(|e| e != "rs") {
        return None;
    }
    let modules = graph.file_edges_of_kind(&EdgeKind::Module).ok()?;
    let served = |from: &str, to: &str| graph.serves_file(from) && graph.serves_file(to);
    let declared = modules
        .iter()
        .any(|(from, to, _)| to == file && served(from, to));
    let declares_children = modules
        .iter()
        .any(|(from, to, _)| from == file && served(from, to));
    rust_modules::unresolved_dependents_reason(declared, declares_children)
}

/// Text answer for an empty dependent set whose completeness is unknown.
fn unknown_dependents_line(subject: &str, reason: &str) -> String {
    format!(
        "Dependents of {subject}: unknown — {reason}. {}\n",
        rust_modules::UNKNOWN_DEPENDENTS_ADVICE
    )
}

/// Reduce a user-supplied target to a bare symbol name for the #398 fallback:
/// drop any directory prefix and a single trailing source extension, so
/// `Models/ArcPoint.cs`, `ArcPoint.cs` and `ArcPoint` all query `ArcPoint`.
/// Returns an empty string for inputs that cannot name a single symbol
/// (namespace separators, generics, globs, whitespace) — those would only
/// produce bogus matches.
fn symbol_query_name(target: &str) -> String {
    let base = target.rsplit(['/', '\\']).next().unwrap_or(target).trim();
    let stem = base
        .rsplit_once('.')
        .filter(|(_, ext)| GRAPH_SOURCE_EXTS.contains(ext))
        .map_or(base, |(s, _)| s);
    if stem.is_empty()
        || stem.contains(|c: char| {
            c.is_whitespace() || matches!(c, '.' | ':' | '*' | '<' | '>' | '(' | ')' | '/' | '\\')
        })
    {
        return String::new();
    }
    stem.to_string()
}

/// Combined blast radius of every file that defines `symbol` (GH #398
/// symbol-name fallback). The defining files are what changes, so they are
/// excluded from the affected set; the resolved files are surfaced so the
/// answer stays transparent. Output is sorted + capped for determinism (#498).
fn analyze_symbol(
    graph: &CodeGraph,
    symbol: &str,
    def_files: &[String],
    root: &str,
    max_depth: usize,
    fmt: OutputFormat,
) -> String {
    let mut affected: BTreeSet<String> = BTreeSet::new();
    let mut max_depth_reached = 0usize;
    let mut edges_traversed = 0usize;
    let semantic = verify_references(graph, root, def_files);
    for f in def_files {
        if let Ok(r) = super::served_impact(graph, f, max_depth) {
            max_depth_reached = max_depth_reached.max(r.max_depth_reached);
            edges_traversed += r.edges_traversed;
            affected.extend(r.affected_files);
        }
    }
    // The definers are the thing being changed, not impacted by it.
    for f in def_files {
        affected.remove(f);
    }

    let mut sorted: Vec<String> = affected.into_iter().collect();
    let total = sorted.len();
    // Only an empty answer can be falsely complete: name each Rust definer
    // whose dependents the graph cannot resolve.
    let unknown: Vec<(String, &'static str)> = if total == 0 {
        def_files
            .iter()
            .filter_map(|f| rust_dependents_unknown(graph, f).map(|r| (f.clone(), r)))
            .collect()
    } else {
        Vec::new()
    };
    let limit = lean_ctx::core::budgets::IMPACT_AFFECTED_FILES_LIMIT.max(1);
    let truncated = total > limit;
    if truncated {
        sorted.truncate(limit);
    }

    match fmt {
        OutputFormat::Json => {
            let v = json!({
                "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                "tool": "ctx_impact",
                "action": "analyze",
                "project": project_meta(root),
                "graph": graph_summary(root),
                "graph_meta": lean_ctx::core::property_graph::load_meta(root),
                "target": symbol,
                "resolved_from": "symbol",
                "defined_in": def_files,
                "max_depth_reached": max_depth_reached,
                "edges_traversed": edges_traversed,
                "affected_files_total": total,
                "affected_files": sorted,
                "semantic_references": semantic.as_ref().map(ReferencesCheck::json),
                "truncated": truncated
            });
            let mut v = v;
            if !unknown.is_empty() {
                v["dependents_unknown"] = unknown
                    .iter()
                    .map(|(file, reason)| json!({ "file": file, "reason": reason }))
                    .collect();
            }
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let defined = def_files.join(", ");
            let semantic_line = semantic
                .as_ref()
                .map(ReferencesCheck::text_line)
                .unwrap_or_default();
            if total == 0 && !unknown.is_empty() {
                let reasons: Vec<String> = unknown
                    .iter()
                    .map(|(file, reason)| format!("{file}: {reason}"))
                    .collect();
                let subject = format!("{symbol} (defined in {defined})");
                let result = format!(
                    "{}{semantic_line}",
                    unknown_dependents_line(&subject, &reasons.join("; "))
                );
                let tokens = count_tokens(&result);
                return format!("{}\n[ctx_impact: {tokens} tok]", result.trim_end());
            }
            if total == 0 {
                let result = format!(
                    "No files depend on {symbol} (defined in {defined}); it is a leaf in the dependency graph.\n{semantic_line}"
                );
                let tokens = count_tokens(&result);
                return format!("{}\n[ctx_impact: {tokens} tok]", result.trim_end());
            }
            let mut result = format!(
                "Impact of changing {symbol} (defined in {defined}): {total} affected files \
                 (depth: {max_depth_reached}, edges traversed: {edges_traversed})\n{semantic_line}"
            );
            for file in &sorted {
                result.push_str(&format!("  {file}\n"));
            }
            if truncated {
                result.push_str(&format!("  ... +{} more\n", total - limit));
            }
            let tokens = count_tokens(&result);
            format!("{result}[ctx_impact: {tokens} tok]")
        }
    }
}

/// Diagnostic for an `analyze` target that matched neither a file node nor a
/// symbol. Replaces the old silent "leaf node" answer — indistinguishable from
/// a real leaf — with the indexed counts and a concrete next step (GH #398).
fn analyze_unresolved(
    graph: &CodeGraph,
    target: &str,
    rel_target: &str,
    root: &str,
    fmt: OutputFormat,
) -> String {
    let files = graph.file_node_count().unwrap_or(0);
    let symbols = graph.symbol_count().unwrap_or(0);
    match fmt {
        OutputFormat::Json => {
            let v = json!({
                "tool": "ctx_impact",
                "action": "analyze",
                "project": project_meta(root),
                "graph": graph_summary(root),
                "target": target,
                "resolved": false,
                "indexed_files": files,
                "indexed_symbols": symbols,
                "hint": "Target is neither an indexed file path nor a known symbol. Pass a path relative to the project root, or rebuild with action='build'."
            });
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let result = format!(
                "'{target}' is not a known file or symbol in the graph \
                 ({files} files, {symbols} symbols indexed).\n  \
                 - As a file: pass a path relative to the project root (looked up '{rel_target}').\n  \
                 - As a class/type: check the spelling, or run ctx_graph action='build' to (re)index."
            );
            let tokens = count_tokens(&result);
            format!("{result}\n[ctx_impact: {tokens} tok]")
        }
    }
}

fn format_impact(
    impact: &ImpactResult,
    target: &str,
    root: &str,
    fmt: OutputFormat,
    semantic: Option<&ReferencesCheck>,
    unknown: Option<&str>,
) -> String {
    let mut sorted = impact.affected_files.clone();
    // Only an empty answer can be falsely complete.
    let unknown = unknown.filter(|_| impact.affected_files.is_empty());
    sorted.sort();

    let total = sorted.len();
    let limit = lean_ctx::core::budgets::IMPACT_AFFECTED_FILES_LIMIT.max(1);
    let truncated = total > limit;
    if truncated {
        sorted.truncate(limit);
    }

    match fmt {
        OutputFormat::Json => {
            // Bounded like `affected_files`: only the returned files' marks.
            let weak: Vec<&String> = sorted
                .iter()
                .filter(|f| impact.weak_files.binary_search(f).is_ok())
                .collect();
            let v = json!({
                "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                "tool": "ctx_impact",
                "action": "analyze",
                "project": project_meta(root),
                "graph": graph_summary(root),
                "graph_meta": lean_ctx::core::property_graph::load_meta(root),
                "target": target,
                "max_depth_reached": impact.max_depth_reached,
                "edges_traversed": impact.edges_traversed,
                "affected_files_total": total,
                "affected_files": sorted,
                "weak_files_total": impact.weak_files.len(),
                "weak_files": weak,
                "semantic_references": semantic.map(ReferencesCheck::json),
                "truncated": truncated
            });
            let mut v = v;
            if let Some(reason) = unknown {
                v["dependents_unknown_reason"] = json!(reason);
            }
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let semantic_line = semantic.map(ReferencesCheck::text_line).unwrap_or_default();
            if let Some(reason) = unknown {
                let result = format!("{}{semantic_line}", unknown_dependents_line(target, reason));
                let tokens = count_tokens(&result);
                return format!("{}\n[ctx_impact: {tokens} tok]", result.trim_end());
            }
            if total == 0 {
                let result = format!(
                    "No files depend on {target} (leaf node in the dependency graph).\n{semantic_line}"
                );
                let tokens = count_tokens(&result);
                return format!("{}\n[ctx_impact: {tokens} tok]", result.trim_end());
            }

            let mut result = format!(
                "Impact of changing {target}: {total} affected files (depth: {}, edges traversed: {})\n{semantic_line}",
                impact.max_depth_reached, impact.edges_traversed
            );

            for file in &sorted {
                if impact.weak_files.binary_search(file).is_ok() {
                    result.push_str(&format!("  {file}  (name match only)\n"));
                } else {
                    result.push_str(&format!("  {file}\n"));
                }
            }
            if truncated {
                result.push_str(&format!("  ... +{} more\n", total - limit));
            }

            let tokens = count_tokens(&result);
            format!("{result}[ctx_impact: {tokens} tok]")
        }
    }
}

fn handle_diff(root: &str, max_depth: usize, fmt: OutputFormat) -> String {
    let changed = git_changed_files(root);
    if changed.is_empty() {
        return match fmt {
            OutputFormat::Json => {
                let v = json!({
                    "tool": "ctx_impact",
                    "action": "diff",
                    "changed_files": [],
                    "blast_radius": [],
                    "total_affected": 0
                });
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
            }
            OutputFormat::Text => "No uncommitted changes found.".to_string(),
        };
    }

    let graph = match open_graph_fresh(root) {
        Ok(g) => g,
        Err(e) => return e,
    };

    compute_diff_impact(&graph, &changed, root, max_depth, fmt)
}

fn git_changed_files(root: &str) -> Vec<String> {
    let output = lean_ctx::core::git::read_only_command()
        .args(["diff", "--name-only", "HEAD"])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();

    let mut files: BTreeSet<String> = BTreeSet::new();

    if let Ok(o) = output
        && o.status.success()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_string());
            }
        }
    }

    let staged = lean_ctx::core::git::read_only_command()
        .args(["diff", "--name-only", "--cached"])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();

    if let Ok(o) = staged
        && o.status.success()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_string());
            }
        }
    }

    let untracked = lean_ctx::core::git::read_only_command()
        .args(["ls-files", "--others", "--exclude-standard"])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();

    if let Ok(o) = untracked
        && o.status.success()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_string());
            }
        }
    }

    files.into_iter().collect()
}

fn compute_diff_impact(
    graph: &CodeGraph,
    changed: &[String],
    root: &str,
    max_depth: usize,
    fmt: OutputFormat,
) -> String {
    let mut all_affected: BTreeSet<String> = BTreeSet::new();
    let mut per_file: Vec<(String, Vec<String>)> = Vec::new();

    for file in changed {
        let rel = graph_target_key(file, root);
        if let Ok(impact) = super::served_impact(graph, &rel, max_depth) {
            let mut affected: Vec<String> = impact
                .affected_files
                .into_iter()
                .filter(|f| !changed.contains(f))
                .collect();
            affected.sort();
            for a in &affected {
                all_affected.insert(a.clone());
            }
            if !affected.is_empty() {
                per_file.push((rel, affected));
            }
        }
    }

    match fmt {
        OutputFormat::Json => {
            let items: Vec<Value> = per_file
                .iter()
                .map(|(file, affected)| {
                    json!({
                        "changed_file": file,
                        "affected": affected,
                        "count": affected.len()
                    })
                })
                .collect();
            let v = json!({
                "tool": "ctx_impact",
                "action": "diff",
                "changed_files": changed,
                "blast_radius": items,
                "total_affected": all_affected.len()
            });
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let mut result = format!(
                "Diff Impact Analysis ({} changed files, {} blast radius)\n\n",
                changed.len(),
                all_affected.len()
            );
            result.push_str("Changed files:\n");
            for f in changed.iter().take(30) {
                result.push_str(&format!("  {f}\n"));
            }

            if !per_file.is_empty() {
                result.push_str("\nBlast radius:\n");
                for (file, affected) in per_file.iter().take(15) {
                    result.push_str(&format!("  {file} -> {} affected\n", affected.len()));
                    for a in affected.iter().take(10) {
                        result.push_str(&format!("    {a}\n"));
                    }
                    if affected.len() > 10 {
                        result.push_str(&format!("    ... +{} more\n", affected.len() - 10));
                    }
                }
            }

            let tokens = count_tokens(&result);
            format!("{result}\n[ctx_impact diff: {tokens} tok]")
        }
    }
}

fn handle_chain(path: Option<&str>, root: &str, fmt: OutputFormat) -> String {
    let Some(spec) = path else {
        return "path is required for 'chain' action (format: from_file->to_file)".to_string();
    };

    let (from, to) = match spec.split_once("->") {
        Some((f, t)) => (f.trim(), t.trim()),
        None => {
            return format!(
                "Invalid chain spec '{spec}'. Use format: from_file->to_file\n\
                 Example: src/server.rs->src/core/config.rs"
            );
        }
    };

    let graph = match open_graph_fresh(root) {
        Ok(g) => g,
        Err(e) => return e,
    };

    let rel_from = graph_target_key(from, root);
    let rel_to = graph_target_key(to, root);

    match super::served_chain(&graph, &rel_from, &rel_to) {
        Ok(Some(chain)) => format_chain(&chain, root, fmt),
        Ok(None) => match fmt {
            OutputFormat::Json => {
                let v = json!({
                    "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                    "tool": "ctx_impact",
                    "action": "chain",
                    "project": project_meta(root),
                    "graph": graph_summary(root),
                    "graph_meta": lean_ctx::core::property_graph::load_meta(root),
                    "from": rel_from,
                    "to": rel_to,
                    "found": false
                });
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
            }
            OutputFormat::Text => {
                let result = format!("No dependency path from {rel_from} to {rel_to}");
                let tokens = count_tokens(&result);
                format!("{result}\n[ctx_impact chain: {tokens} tok]")
            }
        },
        Err(e) => format!("Chain analysis failed: {e}"),
    }
}

fn format_chain(chain: &DependencyChain, root: &str, fmt: OutputFormat) -> String {
    match fmt {
        OutputFormat::Json => {
            let v = json!({
                "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                "tool": "ctx_impact",
                "action": "chain",
                "project": project_meta(root),
                "graph": graph_summary(root),
                "graph_meta": lean_ctx::core::property_graph::load_meta(root),
                "found": true,
                "depth": chain.depth,
                "path": chain.path
            });
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let mut result = format!("Dependency chain (depth {}):\n", chain.depth);
            for (i, step) in chain.path.iter().enumerate() {
                if i > 0 {
                    result.push_str("  -> ");
                } else {
                    result.push_str("  ");
                }
                result.push_str(step);
                result.push('\n');
            }
            let tokens = count_tokens(&result);
            format!("{result}[ctx_impact chain: {tokens} tok]")
        }
    }
}

fn graph_target_key(path: &str, root: &str) -> String {
    let rel = lean_ctx::core::index_paths::graph_relative_key(path, root);
    let rel_key = lean_ctx::core::index_paths::graph_match_key(&rel);
    if rel_key.is_empty() {
        lean_ctx::core::index_paths::graph_match_key(path)
    } else {
        rel_key
    }
}

fn handle_status(root: &str, fmt: OutputFormat) -> String {
    let graph = match open_graph(root) {
        Ok(g) => g,
        Err(e) => return e,
    };

    let nodes = graph.node_count().unwrap_or(0);
    let edges = graph.edge_count().unwrap_or(0);

    if nodes == 0 {
        return match fmt {
            OutputFormat::Json => {
                let v = json!({
                    "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                    "tool": "ctx_impact",
                    "action": "status",
                    "project": project_meta(root),
                    "graph": graph_summary(root),
                    "freshness": "empty",
                    "hint": "Run ctx_impact action='build' to index."
                });
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
            }
            OutputFormat::Text => {
                "Graph is empty. Run ctx_impact action='build' to index.".to_string()
            }
        };
    }

    let root_path = Path::new(root);
    let meta = lean_ctx::core::property_graph::load_meta(root);
    let current_head = git_out(root_path, &["rev-parse", "--short", "HEAD"]);
    let current_dirty = git_dirty(root_path);
    let stale = meta.as_ref().is_some_and(|m| {
        let head_mismatch = match (m.git_head.as_ref(), current_head.as_ref()) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        let dirty_mismatch = match (m.git_dirty, Some(current_dirty)) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        head_mismatch || dirty_mismatch
    });
    let freshness = if stale { "stale" } else { "fresh" };

    match fmt {
        OutputFormat::Json => {
            let v = json!({
                "schema_version": lean_ctx::core::contracts::GRAPH_REPRODUCIBILITY_V1_SCHEMA_VERSION,
                "tool": "ctx_impact",
                "action": "status",
                "project": project_meta(root),
                "graph": graph_summary(root),
                "freshness": freshness,
                "meta": meta
            });
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string())
        }
        OutputFormat::Text => {
            let db_display = graph.db_path().display();
            let mut out =
                format!("Property Graph: {nodes} nodes, {edges} edges\nStored: {db_display}");
            if stale {
                out.push_str("\nWARNING: graph looks stale (git HEAD / dirty mismatch). Run ctx_impact action='build' to refresh.");
            }
            out
        }
    }
}

#[cfg(test)]
#[path = "../ctx_impact_tests.rs"]
mod tests;
