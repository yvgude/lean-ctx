// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rmcp::ErrorData;
use rmcp::model::Tool;
use serde_json::{Map, Value};

use crate::server::tool_trait::{
    McpTool, ToolContext, ToolOutput, get_bool, get_f64, get_int, get_str, get_str_array,
    require_resolved_path,
};
use lean_ctx::core::cache::ReuseOutcome;

/// Per-file lock that serializes concurrent reads of the same path.
///
/// When multiple subagents read sequentially through a shared set of files,
/// they tend to hit the same path at the same time. Without per-file locking
/// they all contend on the global cache write lock while doing redundant I/O.
/// This lock ensures only one thread reads a given file from disk; the others
/// wait cheaply on the per-file mutex, then hit the warm cache.
///
/// Backed by the shared `core::path_locks` registry so reads and edits of the
/// same path coordinate through a single mutex (see issue #320).
fn per_file_lock(path: &str) -> Arc<Mutex<()>> {
    lean_ctx_ext::core::path_locks::per_file_lock(path)
}

pub struct CtxReadTool;

#[path = "ctx_read_delivery.rs"]
mod delivery;
use delivery::{
    CacheSourceIdentity, PendingCacheDelivery, PendingCrossAgentDelivery, PendingReadDelivery,
};

pub(super) struct PreparedRead {
    pub(super) output: ToolOutput,
    delivery: Option<PendingReadDelivery>,
}

impl PreparedRead {
    pub(super) fn commit(self, ctx: &ToolContext, record_agent_budget: bool) -> ToolOutput {
        if let Some(delivery) = self.delivery {
            delivery.commit(ctx, &self.output, record_agent_budget);
        }
        note_served_anchors(ctx, &self.output);
        self.output
    }
}

/// Tell the edit side which anchors this read showed, and to whom: `ctx_patch`
/// needs it to tell a fresh anchor from a stale one on an equal line.
fn note_served_anchors(ctx: &ToolContext, output: &ToolOutput) {
    use crate::tools::ctx_patch::versions;
    let Some(path) = output.path.as_deref() else {
        return;
    };
    if !output.text.contains("[anchored: N:hh|line") {
        return;
    }
    let rows: Vec<(usize, &str)> = output
        .text
        .lines()
        .filter_map(versions::parse_anchor)
        .filter(|(_, _, rest)| rest.starts_with('|'))
        .map(|(line, hash, _)| (line, hash))
        .collect();
    let reader = crate::tools::claims_gate::editing_agent(ctx);
    versions::serve_rows(path, &reader, &rows);
}

#[path = "ctx_read_dispatch.rs"]
pub mod dispatch;

impl CtxReadTool {
    #[allow(clippy::unused_self)]
    pub(super) fn handle_inner(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        path: &str,
        engine_interface_v1: bool,
    ) -> Result<ToolOutput, ErrorData> {
        self.handle_inner_prepared(args, ctx, path, engine_interface_v1)
            .map(|prepared| prepared.commit(ctx, true))
    }

    #[allow(clippy::unused_self)]
    pub(super) fn handle_inner_prepared(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        path: &str,
        engine_interface_v1: bool,
    ) -> Result<PreparedRead, ErrorData> {
        let session_lock = ctx
            .session
            .as_ref()
            .ok_or_else(|| ErrorData::internal_error("session not available", None))?;
        let cache_lock = ctx
            .cache
            .as_ref()
            .ok_or_else(|| ErrorData::internal_error("cache not available", None))?;

        let current_task = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            let mut attempt = 0u32;
            loop {
                // #1018: use try_read_owned instead of Handle::block_on to avoid
                // the async-runtime-saturation anti-pattern on Windows.
                if let Ok(guard) = session_lock.clone().try_read_owned() {
                    break guard
                        .task
                        .as_ref()
                        .map(|t| (t.description.clone(), t.intent.clone()));
                }
                attempt += 1;
                if std::time::Instant::now() >= deadline {
                    tracing::warn!(
                        "session read-lock timeout after {attempt} attempts in ctx_read for {path}"
                    );
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        };
        // #1590: `auto_infer_task` fabricates descriptions like
        // "Working on /repo/src/printer (explore)" from touched-file patterns.
        // That is fine as a telemetry hint, but its "keywords" (Working,
        // explore, a directory path) carry no signal about a file's contents —
        // filtering a file down to a quarter of its lines on that basis, or
        // pinning it to `full` as an intent target, invents a task the caller
        // never stated. Only an explicitly set task steers a read.
        let task_is_inferred = current_task
            .as_ref()
            .is_some_and(|(_, intent)| !task_intent_steers_read(intent.as_deref()));
        let current_task = current_task.map(|(description, _)| description);
        let task_ref = if task_is_inferred {
            None
        } else {
            current_task.as_deref()
        };
        // #513: `raw=true` is the intuitive "give me the exact bytes" escape an
        // agent reaches for. Alias it to mode="raw" (verbatim, unframed) and
        // force a fresh disk read below so a re-read never collapses to an
        // `[unchanged]`/auto-delta stub. An explicit raw flag wins over `mode`.
        let arg_raw = get_bool(args, "raw").unwrap_or(false);
        let explicit_mode_arg = resolve_explicit_mode(arg_raw, get_str(args, "mode"));
        let explicit_mode = explicit_mode_arg.is_some();
        // #1209: a malformed line-range payload (e.g. `lines:44:48` with a colon
        // instead of a dash) must fail loudly, not silently return an empty
        // window on small files or bounce to a full-file dump on large ones.
        // `lines:` and `anchored:` share `parse_line_range`, so validating both
        // line-range modes at the boundary catches the typo for either. Other
        // modes are left untouched: bare `density:` is a valid fallback and
        // unknown keywords keep the historical warn-and-fall-back behaviour.
        if let Some(ref requested) = explicit_mode_arg
            && (requested.starts_with("lines:") || requested.starts_with("anchored:"))
            && let Err(e) = requested.parse::<crate::tools::ctx_read::ReadMode>()
        {
            return Err(ErrorData::invalid_params(e.user_message(), None));
        }
        let configured_mode = (!explicit_mode)
            .then(lean_ctx::core::auto_mode_resolver::configured_default_mode)
            .flatten();
        // No range requested: the outline rule decides between the outline of
        // a large file and the whole small file (owner decision 2026-10-30).
        let learned_mode = if !explicit_mode && configured_mode.is_none() {
            if let Ok(cache) = cache_lock.try_read() {
                Some(crate::tools::ctx_smart_read::select_unranged_mode(
                    &cache, path, task_ref,
                ))
            } else {
                tracing::debug!(
                    "cache lock contested during auto-mode selection for {path}; \
                     resolving cold"
                );
                Some(crate::tools::ctx_smart_read::select_unranged_mode(
                    &lean_ctx::core::cache::SessionCache::new(),
                    path,
                    task_ref,
                ))
            }
        } else {
            None
        };
        let auto_or_no_mode =
            explicit_mode_arg.as_deref().is_none_or(|m| m == "auto") && configured_mode.is_none();
        let mut mode = lean_ctx::core::auto_mode_resolver::resolve_mode_precedence(
            explicit_mode_arg,
            configured_mode,
            learned_mode,
            "full",
        );
        let mut fresh = get_bool(args, "fresh").unwrap_or(false);
        // Reacquire original bytes under current rules; an older compressed
        // view can have omitted the classification marker that now blocks it.
        if lean_ctx::core::policy::runtime::is_active() {
            fresh = true;
        }
        // #513: a raw/verbatim request always reads from disk — the whole point
        // is exact current bytes, never a cached stub or delta.
        if arg_raw || engine_interface_v1 {
            fresh = true;
        }
        let cache_policy = crate::server::compaction_sync::effective_cache_policy();
        let cache_policy_bypassed = cache_policy == "off";
        if cache_policy_bypassed {
            fresh = true;
        }
        let aggressiveness =
            lean_ctx_ext::core::aggressiveness::effective(get_f64(args, "aggressiveness"));
        let protect = get_str_array(args, "protect").unwrap_or_default();
        // One-knob UX: when the caller sets aggressiveness without pinning a mode,
        // route through the proven density path at the mapped target. An explicit
        // mode (incl. entropy/task) instead has the knob tune it via ReadTuning.
        if !explicit_mode && let Some(a) = aggressiveness {
            // SSOT mode construction via the typed `ReadMode` (#528): the typed
            // `Density` Display emits the same `density:0.NN` the pipeline parses.
            mode = crate::tools::ctx_read::ReadMode::Density(
                lean_ctx_ext::core::aggressiveness::AggressivenessProfile::from_level(a)
                    .density_target,
            )
            .to_string();
        }
        // `start_line` (and its `offset`/`limit` aliases) can pin a line window.
        // The resolution lives in `apply_line_window`/`resolve_line_window` so
        // the runtime path and the unit tests share one implementation and can
        // never drift (GitHub #432 aliases, #259 explicit-mode, #253 line-1).
        apply_line_window(
            &mut mode,
            &mut fresh,
            explicit_mode,
            get_int(args, "start_line"),
            get_int(args, "offset"),
            get_int(args, "limit"),
        );

        // A concrete per-call request outranks saved views and adaptive heuristics.
        // `auto` explicitly delegates the choice; mandatory admission still runs.
        let pinned_mode = explicit_mode && mode != "auto";
        if pinned_mode
            && (matches!(mode.as_str(), "raw" | "full" | "full-compact")
                || mode.starts_with("lines:")
                || mode.starts_with("anchored"))
        {
            // Exact/full requests must not collapse to a cache stub or a delta,
            // including when the older delta_explicit preference is enabled.
            fresh = true;
        }

        let resolved_agent_id = ctx.agent_id.as_ref().and_then(|a| match a.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => None,
        });
        let gate_result = if pinned_mode {
            crate::server::context_gate::pre_dispatch_pinned_read_for_agent(
                path,
                &mode,
                resolved_agent_id.as_deref(),
            )
        } else {
            crate::server::context_gate::pre_dispatch_read_for_agent(
                path,
                &mode,
                task_ref,
                Some(&ctx.project_root),
                resolved_agent_id.as_deref(),
                fresh,
            )
        };
        let mut engine_policy_admission = engine::admission_or_reject(
            engine_interface_v1,
            &gate_result,
            &mode,
            &ctx.project_root,
            path,
        )?;
        let budget_warning = gate_result.budget_warning.clone();
        // A read without a range (no mode, or `auto`, no window, no density
        // knob) is answered by the outline rule; only a view the user saved
        // for this file (overlay) still replaces it, the gate's heuristics do not.
        let unranged = aggressiveness.is_none()
            && auto_or_no_mode
            && !mode.starts_with("lines:")
            && !mode.starts_with("anchored");
        let user_view = matches!(
            gate_result.reason,
            Some("overlay-set-view" | "pinned" | "excluded")
        );
        // #513: an explicit raw/verbatim request is never silently downgraded by
        // the budget gate — the caller asked for exact bytes.
        let mut mode_override_note: Option<String> = None;
        if mode != "raw"
            && (!unranged || user_view)
            && let Some(overridden) = gate_result.overridden_mode
        {
            if explicit_mode {
                let reason = gate_result.reason.unwrap_or("context-gate");
                // #1588: an override the caller cannot escape is a dead end.
                // Name the escape hatch for the two heuristics that honour it.
                let escape = if matches!(
                    reason,
                    "bounce-prevention" | "intent-target" | "learned-full"
                ) {
                    ", pass fresh=true to keep the requested mode"
                } else {
                    ""
                };
                mode_override_note = Some(format!(
                    "[mode overridden: {mode} -> {overridden}, reason={reason}{escape}]"
                ));
            }
            mode = overridden;
        }

        let (instruction_mode, instruction_mode_note) = resolve_instruction_file_mode(path, &mode);
        let mut mode = instruction_mode;
        engine::require_aggressive(
            engine_interface_v1,
            &mode,
            &ctx.project_root,
            path,
            &mut engine_policy_admission,
        )?;

        // Delta-aware explicit re-reads (opt-in: config `delta_explicit`, env
        // LCTX_DELTA_EXPLICIT). Re-requesting full/lines:N-M content for a file
        // this session already read re-emits content the model already holds;
        // when the file changed on disk, a diff carries the same information in
        // a fraction of the tokens, and an unchanged lines: request of a
        // fully-delivered file collapses to the full-mode stub. The decision is
        // a pure function of (cache, path, mode) — see
        // `ctx_read::resolve_explicit_delta_mode`. First reads are unaffected;
        // fresh=true always bypasses. Runs BEFORE the lines:→fresh guard below
        // so a changed-file lines: re-read can still be diverted to a diff.
        let mut delta_explicit_note: Option<String> = None;
        if !fresh
            && explicit_mode
            && (mode == "full" || mode == "full-compact" || mode.starts_with("lines:"))
            && lean_ctx::core::config::Config::load().delta_explicit_effective()
            && let Ok(cache) = cache_lock.try_read()
        {
            let decision = crate::tools::ctx_read::resolve_explicit_delta_mode(
                &cache,
                path,
                &mode,
                explicit_mode,
                fresh,
                true,
            );
            mode = decision.mode;
            delta_explicit_note = decision.note;
        }

        if mode.starts_with("lines:") {
            fresh = true;
        }

        engine::reject_non_text_extension(
            engine_interface_v1,
            &ctx.project_root,
            path,
            &mut engine_policy_admission,
        )?;
        // A directory has no text to read; failing with the OS error ("Is a
        // directory") left the agent guessing. Answer with its entries, as
        // ctx_tree would, so the next call can name a file.
        if !engine_interface_v1 && std::path::Path::new(path).is_dir() {
            let (tree, _) = crate::tools::ctx_tree::handle(path, 1, false, true);
            if tree.starts_with("ERROR:") {
                return Err(ErrorData::invalid_params(tree, None));
            }
            return Ok(PreparedRead {
                output: ToolOutput::simple(format!(
                    "{path} is a directory — pass one of its files to ctx_read:\n{tree}"
                )),
                delivery: None,
            });
        }
        if lean_ctx::core::binary_detect::is_llm_viewable_image(path) {
            // Text detectors cannot inspect pixels: the gateway says so, and
            // withholds the image where every detector is mandatory.
            let bytes = std::fs::metadata(path).map_or(0, |meta| meta.len());
            let note = lean_ctx::core::context_admission::admit_media(path, bytes)
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
            return read_image_file(path).map(|mut output| {
                if let (Some(note), Some(blocks)) = (note, output.content_blocks.as_mut()) {
                    blocks.push(rmcp::model::ContentBlock::text(note));
                }
                PreparedRead {
                    output,
                    delivery: None,
                }
            });
        }
        if !engine_interface_v1 && lean_ctx::core::binary_detect::is_binary_file(path) {
            let msg = lean_ctx::core::binary_detect::binary_file_message(path);
            return Err(ErrorData::invalid_params(msg, None));
        }
        if !engine_interface_v1 {
            let cap = lean_ctx::core::limits::max_read_bytes() as u64;
            if let Ok(meta) = std::fs::metadata(path)
                && meta.len() > cap
            {
                let msg = format!(
                    "File too large ({} bytes, limit {} bytes via LCTX_MAX_READ_BYTES). \
                     Use mode=\"lines:1-100\" or start_line+limit for partial reads, \
                     mode=\"anchored\" with start_line+limit for edit-ready windows, \
                     or increase the limit.",
                    meta.len(),
                    cap
                );
                return Err(ErrorData::invalid_params(msg, None));
            }
        }

        // Compaction-aware: if host compacted since last check, reset delivery flags
        // so post-compaction reads deliver full content instead of stubs.
        if !fresh
            && let Ok(data_dir) = lean_ctx::core::data_dir::lean_ctx_data_dir()
            && let Ok(mut cache) = cache_lock.try_write()
        {
            crate::server::compaction_sync::sync_if_compacted(&mut cache, &data_dir);
        }

        // Fast path: if both per-file lock and cache write-lock are immediately
        // available, execute inline without spawning a thread. This avoids thread +
        // channel overhead for the ~90% of calls that are cache hits.
        let read_timeout = std::time::Duration::from_secs(30);
        let cancelled = Arc::new(AtomicBool::new(false));
        let engine_snapshot = engine::SourceSnapshot::default();
        let pending_cache = Arc::new(Mutex::new(PendingCacheDelivery::default()));
        // Hash once for cross-agent delivery (avoids re-reading on record).
        let delivery_metadata = (!engine_interface_v1
            && lean_ctx::core::config::Config::load()
                .ocla
                .delivery_enabled())
        .then(|| crate::tools::ctx_read::file_blake3_prefix(path))
        .flatten();
        let (output, resolved_mode, original, is_cache_hit, file_ref, _cache_stats, reuse_outcome) = {
            let crp_mode = ctx.crp_mode;
            let fast_result = 'fast: {
                let file_lock = per_file_lock(path);
                let Some(_file_guard) = file_lock.try_lock().ok() else {
                    break 'fast None;
                };

                // Phase 1 (shared lock): the dominant case is re-reading an
                // unchanged file. Serve the `[unchanged]` stub under a *read* lock
                // so parallel reads of distinct files run concurrently instead of
                // serializing on the global write lock. `auto` is included because
                // a warm `auto` re-read of a fully-delivered file resolves to a
                // full cache-hit; `try_stub_hit_readonly` self-guards (returns None
                // unless full content was delivered and the file is unchanged), so a
                // first or compressed-only `auto` read still falls through to
                // Phase 2. When aggressiveness is set `mode` was already rewritten
                // to `density:` upstream, so it never reaches this `auto` branch.
                if !fresh
                    && (mode == "full" || mode == "full-compact" || mode == "auto")
                    && let Ok(cache) = cache_lock.try_read()
                    && let Some(read_output) =
                        crate::tools::ctx_read::try_stub_hit_readonly(&cache, path)
                {
                    let hit = read_output.is_cache_hit;
                    let content = read_output.content;
                    let rmode = read_output.resolved_mode;
                    let orig = cache.get(path).map_or(0, |e| e.original_tokens);
                    let fref = cache.file_ref_map().get(path).cloned();
                    let stats = cache.get_stats();
                    let stats_snapshot = (stats.total_reads(), stats.cache_hits());
                    break 'fast Some((
                        content,
                        rmode,
                        orig,
                        hit,
                        fref,
                        stats_snapshot,
                        ReuseOutcome::UnchangedStub,
                    ));
                }

                // Misses use the slow path's double-check sequence: it does a
                // second cache check, computes without the global lock, then
                // briefly takes a write lock to store the result.
                None
            };

            if let Some(result) = fast_result {
                result
            } else {
                let cache_lock = cache_lock.clone();
                let mode = mode.clone();
                let task_owned = current_task.clone();
                let protect_owned = protect.clone();
                let path_owned = path.to_string();
                let project_root_owned = ctx.project_root.clone();
                let cancel_flag = cancelled.clone();
                let snapshot_worker = engine_snapshot.clone();
                let pending_cache_worker = pending_cache.clone();
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                lean_ctx::core::task_spine::TaskSpine::spawn_thread(move || {
                    let file_lock = per_file_lock(&path_owned);

                    // The per-file lock only deduplicates concurrent reads of
                    // one file. When an earlier read holds it past the
                    // deadline (an abandoned read of a huge file, a slow
                    // mount), this read proceeds without it: duplicate work
                    // beats failing the call — the cache store below has its
                    // own lock, and "retry in a moment" met the same holder.
                    let _file_guard = {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        loop {
                            if cancel_flag.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Ok(guard) = file_lock.try_lock() {
                                break Some(guard);
                            }
                            if std::time::Instant::now() >= deadline {
                                tracing::warn!(
                                    "ctx_read: per-file lock still held after 10s for \
                                     {path_owned}, reading without it"
                                );
                                break None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    };

                    if cancel_flag.load(Ordering::Relaxed) {
                        return;
                    }

                    // ── Two-Phase Read (#1098) ──────────────────────────
                    //
                    // Phase 1 (read lock): try the [unchanged] stub — this is the
                    // ~70% case (repeated reads of unchanged files). Previously
                    // missing in the slow path, forcing every slow-path call into
                    // the expensive write-lock branch.
                    if !fresh
                        && (mode == "full" || mode == "full-compact" || mode == "auto")
                        && let Ok(cache) = cache_lock.try_read()
                        && let Some(read_output) =
                            crate::tools::ctx_read::try_stub_hit_readonly(&cache, &path_owned)
                    {
                        let content = read_output.content;
                        let rmode = read_output.resolved_mode;
                        let orig = cache.get(&path_owned).map_or(0, |e| e.original_tokens);
                        let hit = true;
                        let fref = cache.file_ref_map().get(path_owned.as_str()).cloned();
                        let stats = cache.get_stats();
                        let stats_snapshot = (stats.total_reads(), stats.cache_hits());
                        let _ = tx.send((
                            content,
                            rmode,
                            orig,
                            hit,
                            fref,
                            stats_snapshot,
                            ReuseOutcome::UnchangedStub,
                        ));
                        return;
                    }

                    // The session-local stub is checked first so the current
                    // agent's own delivery always wins. On a miss, a verified
                    // cross-agent delivery can avoid the disk read below.
                    if !crate::tools::ctx_read::effective_fresh_for_delivery(fresh)
                        && let Some(fp) = delivery_metadata
                        && let Some(read_output) = crate::tools::ctx_read::try_cross_agent_stub(
                            &path_owned,
                            &mode,
                            fp.hash,
                            fp.mtime,
                            crp_mode,
                            crate::tools::ctx_read::ReadTuning::resolve(
                                aggressiveness,
                                &protect_owned,
                            ),
                        )
                    {
                        let _ = tx.send((
                            read_output.content,
                            read_output.resolved_mode,
                            0,
                            read_output.is_cache_hit,
                            None,
                            (0, 0),
                            ReuseOutcome::CrossFileRef,
                        ));
                        return;
                    }

                    // Phase 2a: disk I/O under per-file lock but WITHOUT cache lock.
                    let preread = match engine::read_source(
                        engine_interface_v1,
                        &path_owned,
                        &project_root_owned,
                        &snapshot_worker,
                    ) {
                        Ok(c) => Some(c),
                        Err(e) => {
                            tracing::warn!("ctx_read: cannot read {path_owned}: {e}");
                            if engine_interface_v1 {
                                let _ = tx.send((
                                    "Engine v1 source read failed".to_owned(),
                                    "error".into(),
                                    0,
                                    false,
                                    None,
                                    (0, 0),
                                    ReuseOutcome::Cold,
                                ));
                                return;
                            }
                            None
                        }
                    };

                    if cancel_flag.load(Ordering::Relaxed) {
                        return;
                    }

                    // ── Phase 2b: Three-sub-phase read (#807) ──────────
                    //
                    // Previously held the global cache write-lock for the
                    // entire computation (tree-sitter, entropy compression).
                    // For large files this caused 30+ second lock holds and
                    // cascading timeouts for all concurrent tool calls.
                    //
                    // New: prepare (brief lock) → compute (no lock) → store (brief lock).

                    // #1590: an inferred task never steers a lossy view.
                    let task_ref = if task_is_inferred {
                        None
                    } else {
                        task_owned.as_deref()
                    };
                    let tuning =
                        crate::tools::ctx_read::ReadTuning::resolve(aggressiveness, &protect_owned);

                    // Helper: acquire write lock with deadline. `None` means the
                    // lock stayed contended past the deadline; callers degrade
                    // to an uncached read instead of failing it (#1925).
                    macro_rules! acquire_write {
                        ($deadline_secs:expr, $label:expr) => {{
                            let deadline =
                                std::time::Instant::now() + cache_lock_deadline($deadline_secs);
                            loop {
                                if cancel_flag.load(Ordering::Relaxed) {
                                    return;
                                }
                                if let Ok(guard) = cache_lock.try_write() {
                                    break Some(guard);
                                }
                                if std::time::Instant::now() >= deadline {
                                    tracing::warn!(
                                        "ctx_read: cache write-lock timeout ({}) for {path_owned}, \
                                         serving uncached",
                                        $label,
                                    );
                                    break None;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(50));
                            }
                        }};
                    }

                    // Work that needs no cache state runs before the write lock
                    // (#1925). The first `count_tokens` call builds the BPE tables
                    // (seconds in debug builds); done under the lock it starved
                    // every concurrent read into the deadline. Counting the
                    // preread here also turns the count inside `cache.store()`
                    // into a token-cache hit.
                    let preread_tokens =
                        preread.as_deref().map(lean_ctx::core::tokens::count_tokens);
                    let mode_eff = if mode != "raw"
                        && !mode.starts_with("lines:")
                        && lean_ctx::core::config::Config::load()
                            .proxy
                            .is_path_compress_protected(&path_owned)
                    {
                        "full".to_string()
                    } else {
                        mode.clone()
                    };

                    // 2b-i: Brief write lock — prepare cache state, resolve
                    // mode, check for hits. Sub-millisecond: HashMap lookups,
                    // staleness checks, raw-content storage for new files.
                    let (outcome, source_identity) = 'prepare: {
                        let Some(mut cache) = acquire_write!(10, "prepare 10s") else {
                            match prepare_uncached(
                                preread,
                                preread_tokens,
                                &path_owned,
                                &mode_eff,
                                &tuning,
                                task_ref,
                            ) {
                                Ok(uncached) => break 'prepare (uncached, None),
                                Err(msg) => {
                                    let _ = tx.send((
                                        msg,
                                        "error".into(),
                                        0,
                                        false,
                                        None,
                                        (0, 0),
                                        ReuseOutcome::Cold,
                                    ));
                                    return;
                                }
                            }
                        };
                        let mut reuse_outcome = if cache_policy_bypassed {
                            ReuseOutcome::PolicyBypass
                        } else if fresh {
                            ReuseOutcome::FreshBypass
                        } else {
                            ReuseOutcome::Cold
                        };

                        let file_ref = cache.get_file_ref(&path_owned);

                        let effective_fresh = fresh
                            || crate::tools::ctx_read::force_fresh_env()
                            || (crate::tools::ctx_read::is_subagent_context()
                                && !lean_ctx::core::conversation::scope_enabled());

                        if effective_fresh {
                            cache.invalidate(&path_owned);
                        }

                        if !effective_fresh {
                            // #1584: `diff` is the one mode for which a stale
                            // entry is the *point* — it holds the baseline the
                            // delta is computed against. Dropping it here left
                            // `handle_diff` with nothing to compare and made
                            // every post-edit diff answer "no cached version".
                            // Every other mode still refuses to serve content
                            // that no longer matches the file on disk.
                            let stale = mode_eff != "diff"
                                && cache.get(&path_owned).is_some_and(|e| {
                                    lean_ctx::core::cache::is_cache_entry_stale_verified(
                                        &path_owned,
                                        e.stored_mtime,
                                        &e.hash,
                                    )
                                });
                            if stale {
                                cache.invalidate(&path_owned);
                                reuse_outcome = ReuseOutcome::Stale;
                            }
                        }

                        let snap = cache
                            .get(&path_owned)
                            .map(|e| (e.original_tokens, e.content()));

                        // #1584: `diff` is a delta view, not a whole-file
                        // render. It needs the cached baseline and has no arm in
                        // `process_mode_tuned`, so letting it fall through to the
                        // generic compute path made the MCP handler answer
                        // "[WARNING: unknown mode 'diff']" and return the entire
                        // file — while the CLI path handled it correctly. Both
                        // paths now share `handle_diff`.
                        let outcome = if mode_eff == "diff" {
                            // A file that cannot be read is this read's typed
                            // failure (`"error"`, answered as a tool error
                            // below) with the same text — never a `diff` reply.
                            let (out, baseline, diff_mode) = if fresh {
                                let warning = "[warning] fresh+diff is redundant — fresh invalidates the cache, so no baseline is left to diff against. Use mode=full with fresh=true instead.";
                                (warning.to_string(), None, "diff")
                            } else {
                                match crate::tools::ctx_read::prepare_diff(
                                    &cache,
                                    &path_owned,
                                    &file_ref,
                                ) {
                                    Ok((out, _sent, baseline)) => (out, baseline, "diff"),
                                    Err(failure) => (failure, None, "error"),
                                }
                            };
                            let out = lean_ctx::core::redaction::redact_text_if_enabled(&out);
                            let orig = baseline.as_deref().map_or_else(
                                || cache.get(&path_owned).map_or(0, |e| e.original_tokens),
                                lean_ctx::core::tokens::count_tokens,
                            );
                            pending_cache_worker
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .diff_baseline = baseline;
                            let fref = cache.file_ref_map().get(path_owned.as_str()).cloned();
                            let s = cache.get_stats();
                            PrepareOutcome::Hit(
                                out,
                                diff_mode.to_string(),
                                orig,
                                false,
                                fref,
                                (s.total_reads(), s.cache_hits()),
                                reuse_outcome,
                            )
                        } else if let Some((orig_tok, content_opt)) = snap {
                            let resolved = if mode_eff == "auto" {
                                tuning.auto_density_mode().unwrap_or_else(|| {
                                    crate::tools::ctx_read::resolve_unranged_auto_mode(
                                        Some(&cache),
                                        &path_owned,
                                        orig_tok,
                                        cache.get(&path_owned).map_or(0, |e| e.line_count),
                                        task_ref,
                                    )
                                })
                            } else {
                                mode_eff
                            };

                            if (resolved == "full" || resolved == "full-compact")
                                && let Some(out) = crate::tools::ctx_read::try_stub_hit_readonly(
                                    &cache,
                                    &path_owned,
                                )
                            {
                                let orig = cache.get(&path_owned).map_or(0, |e| e.original_tokens);
                                let fref = cache.file_ref_map().get(path_owned.as_str()).cloned();
                                let s = cache.get_stats();
                                PrepareOutcome::Hit(
                                    out.content,
                                    out.resolved_mode,
                                    orig,
                                    true,
                                    fref,
                                    (s.total_reads(), s.cache_hits()),
                                    ReuseOutcome::UnchangedStub,
                                )
                            } else if crate::tools::ctx_read::is_cacheable_mode(&resolved) {
                                let ck = crate::tools::ctx_read::request_scoped_key(
                                    crate::tools::ctx_read::compressed_cache_key(
                                        &resolved,
                                        crp_mode,
                                        task_ref,
                                        tuning.aggressiveness,
                                        tuning.protect,
                                    ),
                                    mode == "auto",
                                );
                                if let Some(hit) = cache.get_compressed(&path_owned, &ck).cloned() {
                                    lean_ctx::core::auto_mode_resolver::count_source(
                                        "compressed_cache_hit",
                                    );
                                    let hit =
                                        lean_ctx::core::redaction::redact_text_if_enabled(&hit);
                                    let orig =
                                        cache.get(&path_owned).map_or(0, |e| e.original_tokens);
                                    let fref =
                                        cache.file_ref_map().get(path_owned.as_str()).cloned();
                                    let s = cache.get_stats();
                                    PrepareOutcome::Hit(
                                        hit,
                                        resolved,
                                        orig,
                                        true,
                                        fref,
                                        (s.total_reads(), s.cache_hits()),
                                        ReuseOutcome::RenderCacheHit,
                                    )
                                } else {
                                    if reuse_outcome == ReuseOutcome::Cold
                                        && cache.was_compressed_variant_evicted(&path_owned, &ck)
                                    {
                                        reuse_outcome = ReuseOutcome::VariantEvicted;
                                    }
                                    let c = content_opt
                                        .or_else(|| preread.as_deref().map(String::from));
                                    PrepareOutcome::Compute {
                                        file_ref,
                                        resolved_mode: resolved,
                                        content: c.unwrap_or_default(),
                                        original_tokens: orig_tok,
                                        reuse_outcome,
                                        cacheable: true,
                                    }
                                }
                            } else {
                                let c =
                                    content_opt.or_else(|| preread.as_deref().map(String::from));
                                PrepareOutcome::Compute {
                                    file_ref,
                                    resolved_mode: resolved,
                                    content: c.unwrap_or_default(),
                                    original_tokens: orig_tok,
                                    reuse_outcome,
                                    cacheable: true,
                                }
                            }
                        } else {
                            let raw = match preread {
                                Some(c) if !c.is_empty() => c,
                                _ => match crate::tools::ctx_read::read_file_lossy(&path_owned) {
                                    Ok(c) if !c.is_empty() => c,
                                    Ok(_) => {
                                        tracing::debug!(
                                            "ctx_read: skipping cache for empty content: {path_owned}"
                                        );
                                        let _ = tx.send((
                                            empty_file_notice(&path_owned),
                                            "full".into(),
                                            0,
                                            false,
                                            None,
                                            (0, 0),
                                            ReuseOutcome::Cold,
                                        ));
                                        return;
                                    }
                                    Err(e) => {
                                        tracing::debug!(
                                            "ctx_read: skipping cache for empty content: {path_owned}"
                                        );
                                        let _ = tx.send((
                                            format!("Cannot read file: {path_owned}: {e}"),
                                            "error".into(),
                                            0,
                                            false,
                                            None,
                                            (0, 0),
                                            ReuseOutcome::Cold,
                                        ));
                                        return;
                                    }
                                },
                            };
                            let sr = cache.store(&path_owned, &raw);
                            let resolved = if mode_eff == "auto" {
                                tuning.auto_density_mode().unwrap_or_else(|| {
                                    crate::tools::ctx_read::resolve_unranged_auto_mode(
                                        None,
                                        &path_owned,
                                        sr.original_tokens,
                                        sr.line_count,
                                        task_ref,
                                    )
                                })
                            } else {
                                mode_eff
                            };
                            PrepareOutcome::Compute {
                                file_ref,
                                resolved_mode: resolved,
                                content: raw,
                                original_tokens: sr.original_tokens,
                                reuse_outcome,
                                cacheable: true,
                            }
                        };
                        let identity = cache.get(&path_owned).map(CacheSourceIdentity::from_entry);
                        (outcome, identity)
                    }; // write lock released

                    if let PrepareOutcome::Hit(c, rm, orig, hit, fref, ss, reuse_outcome) = outcome
                    {
                        // Update last_mode for compressed-cache hits so the auto-mode
                        // resolver can reuse this mode on future re-reads (#E26).
                        let mut pending = pending_cache_worker
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let diff_baseline = pending.diff_baseline.take();
                        *pending = PendingCacheDelivery {
                            identity: source_identity,
                            last_mode: Some(rm.clone()),
                            diff_baseline,
                            ..PendingCacheDelivery::default()
                        };
                        let _ = tx.send((c, rm, orig, hit, fref, ss, reuse_outcome));
                        return;
                    }
                    let PrepareOutcome::Compute {
                        file_ref,
                        resolved_mode,
                        content: compute_content,
                        original_tokens,
                        reuse_outcome,
                        cacheable,
                    } = outcome
                    else {
                        unreachable!()
                    };

                    if cancel_flag.load(Ordering::Relaxed) {
                        return;
                    }

                    // 2b-ii: Heavy computation WITHOUT cache lock.
                    // Tree-sitter, entropy compression, mode rendering all
                    // run under the per-file mutex only (serializes same-file
                    // reads, but does not block other files or tool calls).
                    let short = lean_ctx::core::protocol::shorten_path(&path_owned);
                    let ext_s = std::path::Path::new(&*path_owned)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");

                    let source_hash = blake3::hash(compute_content.as_bytes());
                    let mut source_fingerprint = [0u8; 12];
                    source_fingerprint.copy_from_slice(&source_hash.as_bytes()[..12]);
                    let (mut computed, rmode) = if resolved_mode == "full"
                        || resolved_mode == "full-compact"
                    {
                        if resolved_mode == "full-compact" {
                            let (out, _) = crate::tools::ctx_read::format_full_compact_output(
                                &compute_content,
                            );
                            (out, "full-compact".to_string())
                        } else {
                            let lc = compute_content.lines().count();
                            let (out, _) = crate::tools::ctx_read::format_full_output(
                                &file_ref,
                                &short,
                                ext_s,
                                &compute_content,
                                original_tokens,
                                lc,
                                task_ref,
                            );
                            let ft = lean_ctx::core::tokens::count_tokens(&out);
                            let out = crate::tools::ctx_read::cap_to_raw(
                                out,
                                ft,
                                &compute_content,
                                original_tokens,
                                "full",
                            );
                            (out, "full".to_string())
                        }
                    } else {
                        // #1910: a fallback inside an `auto` read returns the
                        // bare file, bannerless.
                        let _auto_guard = (mode == "auto")
                            .then(crate::tools::ctx_read::render::AutoRequestGuard::new);
                        let (out, _) = crate::tools::ctx_read::process_mode_tuned(
                            &compute_content,
                            &resolved_mode,
                            &file_ref,
                            &short,
                            ext_s,
                            original_tokens,
                            crp_mode,
                            &path_owned,
                            task_ref,
                            tuning,
                        );
                        let out = if crate::tools::ctx_read::mode_allows_raw_cap(&resolved_mode) {
                            let ft = lean_ctx::core::tokens::count_tokens(&out);
                            crate::tools::ctx_read::cap_to_raw(
                                out,
                                ft,
                                &compute_content,
                                original_tokens,
                                &resolved_mode,
                            )
                        } else {
                            out
                        };
                        (out, resolved_mode)
                    };

                    computed = lean_ctx::core::redaction::redact_text_if_enabled(&computed);
                    if let Some(note) =
                        lean_ctx::core::context_admission::note_for(&compute_content, &computed)
                    {
                        computed.push('\n');
                        computed.push_str(&note);
                    }

                    if cancel_flag.load(Ordering::Relaxed) {
                        return;
                    }

                    // Warming source bytes is acquisition; variants/full flags imply
                    // delivery and are committed only if this result is included.
                    // An uncached fallback (`F?` ref, #1925) never feeds the cache.
                    let compressed_variant = (cacheable
                        && crate::tools::ctx_read::is_cacheable_mode(&rmode))
                    .then(|| {
                        // #1910: an `auto` request's fallback is bannerless, an
                        // explicit one is not — they must never share a variant.
                        let key = crate::tools::ctx_read::request_scoped_key(
                            crate::tools::ctx_read::compressed_cache_key(
                                &rmode,
                                crp_mode,
                                task_ref,
                                tuning.aggressiveness,
                                tuning.protect,
                            ),
                            mode == "auto",
                        );
                        (key, computed.clone())
                    });
                    *pending_cache_worker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        PendingCacheDelivery {
                            identity: source_identity,
                            compressed_variant,
                            // A read the turn budget cuts is not a full delivery (#2172).
                            full_content: cacheable
                                && matches!(rmode.as_str(), "full" | "full-compact")
                                && !crate::tools::ctx_read::dedup_hook::exceeds_turn_budget(
                                    &computed,
                                ),
                            source_fingerprint: Some(source_fingerprint),
                            last_mode: cacheable.then(|| rmode.clone()),
                            record_bounce_read: true,
                            diff_baseline: None,
                        };
                    let baseline = crate::tools::ctx_read::requested_baseline_tokens(
                        &compute_content,
                        &rmode,
                        original_tokens,
                    );
                    let _ = tx.send((
                        computed,
                        rmode,
                        baseline,
                        false,
                        Some(file_ref),
                        (0, 0),
                        reuse_outcome,
                    ));
                });
                if let Ok(result) = rx.recv_timeout(read_timeout) {
                    result
                } else {
                    cancelled.store(true, Ordering::Relaxed);
                    tracing::error!("ctx_read timed out after {read_timeout:?} for {path}");
                    let msg = format!(
                        "ERROR: ctx_read timed out after {}s reading {path}. \
                     The file may be very large or a blocking I/O issue occurred. \
                     Try mode=\"lines:1-100\" for a partial read.",
                        read_timeout.as_secs()
                    );
                    return Err(ErrorData::internal_error(msg, None));
                }
            } // end else (slow path)
        };

        engine::reject_read_failure_if_enabled(
            engine_interface_v1,
            &resolved_mode,
            &ctx.project_root,
            path,
            &mut engine_policy_admission,
        )?;
        engine::require_aggressive(
            engine_interface_v1,
            &resolved_mode,
            &ctx.project_root,
            path,
            &mut engine_policy_admission,
        )?;
        if resolved_mode == "error" {
            return Err(ErrorData::invalid_params(output, None));
        }

        let mut output = output;
        // Raw and receipt-backed contracts retain their exact payload. Only a
        // newly acquired source can produce a current optional Pro hint.
        let code_hint = if !engine_interface_v1 && resolved_mode != "raw" && !is_cache_hit {
            engine_snapshot.code_hint(path)
        } else {
            None
        };
        let engine_warning = engine_snapshot.record_if_enabled(
            &ctx.project_root,
            engine_policy_admission,
            &mut output,
        );
        let output_tokens = lean_ctx::core::tokens::count_tokens(&output);

        let cache_delivery = std::mem::take(
            &mut *pending_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // A pre-read disk hash may describe older bytes. Relay only when it
        // agrees with the source that actually supplied this rendered result.
        let cross_agent = if is_cache_hit {
            None
        } else {
            delivery_metadata
                .filter(|fp| cache_delivery.source_fingerprint.as_ref() == Some(&fp.hash))
                .map(|fp| {
                    let relay_key = (matches!(resolved_mode.as_str(), "map" | "signatures")
                        && output.len() <= 8192)
                        .then(|| {
                            crate::tools::ctx_read::compressed_cache_key(
                                &resolved_mode,
                                ctx.crp_mode,
                                None,
                                aggressiveness,
                                &protect,
                            )
                        });
                    PendingCrossAgentDelivery {
                        hash: fp.hash,
                        mtime: fp.mtime,
                        line_count: fp.line_count,
                        output_tokens,
                        output: output.clone(),
                        relay_key,
                    }
                })
        };

        // #1098: graph-related hints (callers/callees) are now computed AFTER the
        // cache lock is released. They involve SQLite queries (~50-200ms) that
        // previously blocked all parallel reads while holding the write lock.
        let graph_hint = if !is_cache_hit
            && !resolved_mode.starts_with("lines:")
            && lean_ctx::core::profiles::active_profile()
                .output_hints
                .related_hint()
        {
            crate::tools::ctx_read::graph_related_hint(path)
        } else {
            None
        };

        // Cross-source hints: gated by profile `cross_source_hint` (default on).
        // When enabled, appends issue/PR/schema references from the property
        // graph. Skipped when graph.db doesn't exist (#682).
        // Legacy graph edges carry no source authority for protected reuse.
        // A project linked to an emspace space is indexed in the background
        // (detached, never waited for), so its page hints need no provider call.
        let hints_on = lean_ctx::core::profiles::active_profile()
            .output_hints
            .cross_source_hint()
            && !lean_ctx::core::policy::runtime::is_active();
        if hints_on && lean_ctx::core::providers::emspace::is_linked(&ctx.project_root) {
            lean_ctx::core::providers::emspace::refresh_index_if_due(&ctx.project_root);
        }
        if hints_on {
            lean_ctx::core::providers::vault_pages::index::refresh_index_if_due(&ctx.project_root);
        }
        let hints_suffix = if hints_on {
            let graph_db =
                lean_ctx::core::property_graph::graph_dir(&ctx.project_root).join("graph.db");
            let graph = graph_db
                .exists()
                .then(|| lean_ctx::core::property_graph::CodeGraph::open(&ctx.project_root))
                .transpose()
                .ok()
                .flatten();
            graph.map_or_else(String::new, |graph| {
                let edges = graph.all_cross_source_edges();
                if edges.is_empty() {
                    String::new()
                } else {
                    let ranges = scoped_read_ranges(&resolved_mode);
                    let relative_path =
                        lean_ctx::core::graph_index::graph_relative_key(path, &ctx.project_root);
                    let hints = lean_ctx::core::cross_source_hints::hints_for_file_matching(
                        path,
                        &edges,
                        &ctx.project_root,
                        |hint| {
                            // The far end of the edge is asked again (G04);
                            // the near end is the file this call just read.
                            graph.serves_file(&hint.source_uri)
                                && ranges.as_ref().is_none_or(|ranges| {
                                    hint_intersects_ranges(hint, ranges, &graph, &relative_path)
                                })
                        },
                    );
                    admitted_hints(&hints)
                }
            })
        } else {
            String::new()
        };
        // pz21 §1.8: a file this session downloaded through a matched
        // command is outside text, whatever its path.
        note_downloaded_read(path, &ctx.project_root);

        // Rule injection (#1325): discover and append rules scoped to this file
        // path (CLAUDE.md, AGENTS.md, .cursor/rules, .claude/rules) so the agent
        // receives the same context it would get from the native Read tool.
        let rules_suffix = {
            let client_id = ctx
                .client_name
                .as_ref()
                .map(|c| c.blocking_read().clone())
                .unwrap_or_default();
            lean_ctx_ext::core::rule_discovery::rules_suffix_for_read(
                path,
                &ctx.project_root,
                &client_id,
            )
        };
        let mut warnings: Vec<&str> = engine_warning.as_deref().into_iter().collect();
        if let Some(ref w) = budget_warning {
            warnings.push(w.as_str());
        }
        if let Some(ref w) = delta_explicit_note {
            warnings.push(w.as_str());
        }
        if let Some(ref w) = mode_override_note {
            warnings.push(w.as_str());
        }
        if let Some(ref w) = instruction_mode_note {
            warnings.push(w.as_str());
        }
        let file_summary = extract_file_summary(&output, path);
        // Decisions in scope (`.leanctx/decisions`) and hotspot hints (§39):
        // foreign content like graph hints.
        let graph_suffix = graph_hint.map(|h| format!("\n{h}")).unwrap_or_default()
            + &lean_ctx_ext::core::decisions::suffix_for_read(path)
            + &lean_ctx_ext::core::hotspots::suffix_for_read(path);
        // #977: notices (mode override, budget, delta) go BEFORE the
        // payload so client-side truncation of large outputs cannot hide them.
        let final_output = if !warnings.is_empty() {
            format!(
                "{}\n\n{output}{hints_suffix}{graph_suffix}{rules_suffix}",
                warnings.join("\n")
            )
        } else if hints_suffix.is_empty() && graph_suffix.is_empty() && rules_suffix.is_empty() {
            output
        } else {
            format!("{output}{hints_suffix}{graph_suffix}{rules_suffix}")
        };
        // Source lineage of this reply (G04). The requested file is published
        // even when the answer came from a cache or a stub. Everything the
        // reply carries from somewhere ELSE — graph neighbours, cross-source
        // hints, proactively expanded content — comes from stores whose
        // sources are not bound here: the call's source set is then not
        // complete and is recorded as such, never as "this file only".
        // Rule files are not in that list: `rule_discovery` appends a rule
        // only as the admitted rooted reader delivers it, and that reader
        // publishes the rule file into this call's source set (or marks the
        // set unbound itself when it cannot bind the file).
        crate::tools::ctx_read::publish_requested_source(path, &ctx.project_root, "ctx_read");
        let assembled_len = final_output.len();
        let foreign_content = !hints_suffix.is_empty() || !graph_suffix.is_empty();

        // Proactive context: gated by profile `proactive_context` (default off).
        // When enabled, auto-expands previously compressed content that is
        // keyword-relevant to the current read (up to 2000 tokens).
        let final_output = if lean_ctx::core::profiles::active_profile()
            .output_hints
            .proactive_context()
        {
            let proactive_query = format!(
                "ctx_read path={path} mode={resolved_mode} task={}",
                task_ref.unwrap_or_default()
            );
            if let Some(block) = lean_ctx::core::relevance_tracker::proactive_context_for_path(
                &proactive_query,
                path,
            ) {
                format!("{final_output}{block}")
            } else {
                final_output
            }
        } else {
            final_output
        };
        if foreign_content || final_output.len() != assembled_len {
            lean_ctx::core::archive::authority::mark_unbound();
        }

        // Keep paid annotations outside the pending source/relay cache payload;
        // an expired license must never recover an old paid analysis as fresh.
        let final_output = match code_hint {
            Some(note) => format!("{final_output}\n\n{note}"),
            None => final_output,
        };

        // Monotonic guard (#1326): re-count tokens on the fully assembled output
        // (including hints, warnings, proactive context) and verify the compressed
        // result is actually smaller than the original. If annotations inflated the
        // output beyond the raw baseline, report zero savings so the ledger stays
        // honest. We keep the compressed form (it may still be more useful than raw)
        // but correct the accounting.
        let final_tokens = lean_ctx::core::tokens::count_tokens(&final_output);
        let verified_saved = original.saturating_sub(final_tokens);

        let delivery = PendingReadDelivery {
            path: path.to_owned(),
            cache_delivery,
            cross_agent,
            file_ref,
            file_summary,
            resolved_mode: resolved_mode.clone(),
            original_tokens: original,
            reuse_outcome,
            is_cache_hit,
            agent_id: resolved_agent_id,
        };
        Ok(PreparedRead {
            delivery: Some(delivery),
            output: ToolOutput {
                text: final_output,
                original_tokens: original,
                saved_tokens: verified_saved,
                mode: Some(resolved_mode),
                path: Some(path.to_string()),
                changed: false,
                shell_outcome: None,
                content_blocks: None,
            },
        })
    }
}

#[path = "ctx_read_engine.rs"]
mod engine;
// #660 LOC gate: the MCP tool definition lives in its own module.
#[path = "ctx_read_image.rs"]
mod image;
#[path = "ctx_read_schema.rs"]
mod schema;
#[path = "ctx_read_symbol.rs"]
mod symbol;
use image::read_image_file;
// #660 LOC gate: leaf helpers live in their own module.
#[path = "ctx_read_helpers.rs"]
mod helpers;
pub(crate) use helpers::task_intent_steers_read;
use helpers::{extract_file_summary, record_attribution_result};

// #660 LOC gate: cache-lock deadline and the uncached fallback (#1925).
#[path = "ctx_read_uncached.rs"]
mod uncached;
use uncached::{PrepareOutcome, cache_lock_deadline, empty_file_notice, prepare_uncached};

#[path = "ctx_read_window.rs"]
mod window;
// #1993: the batch read resolves `raw=true` the same way.
pub(super) use window::resolve_explicit_mode;
#[allow(unused_imports)]
// lines_mode + resolve_line_window used in #[cfg(test)] ctx_read_inline_tests
use window::{
    apply_line_window, hint_intersects_ranges, lines_mode, resolve_instruction_file_mode,
    resolve_line_window, resolve_raw_alias, scoped_read_ranges,
};

// #660 LOC gate: inline tests split out to keep this file under the line cap.
#[cfg(test)]
#[path = "ctx_read_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ctx_read_security_tests.rs"]
mod security_tests;

#[cfg(test)]
#[path = "ctx_read_gateway_tests.rs"]
mod gateway_tests;

// #660 LOC gate: repo-param tests split out to keep this file under the line
// cap — see `ctx_read_repo_param_tests.rs`.

#[cfg(test)]
#[path = "ctx_read_repo_param_tests.rs"]
mod repo_param_tests;

#[cfg(test)]
#[path = "ctx_read_override_tests.rs"]
mod override_tests;

#[path = "ctx_read_origin.rs"]
mod origin_parts;
use origin_parts::{admitted_hints, note_downloaded_read};
