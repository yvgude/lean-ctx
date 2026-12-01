//! Legacy-path firewall — regression guard for the GH #434–#436 class.
//!
//! Building the HOME-based legacy data dir `~/.lean-ctx` directly (e.g.
//! `home.join(".lean-ctx")`) bypasses the XDG resolver in `core::paths` /
//! `core::data_dir`. That is exactly the "split-brain" those issues fixed: files
//! keep landing in `~/.lean-ctx` even though the resolver has moved everything to
//! the typed `$XDG_*` dirs. New code MUST go through `data_dir()` / `state_dir()`
//! / `config_dir()` / `cache_dir()` instead.
//!
//! This test pins the CURRENT set of files that still construct a home-based
//! legacy path and fails if a NEW one appears, so the debt can only shrink. The
//! allowlist is deliberately exhaustive (not a "src/core only" rule) because the
//! real codebase still carries historical direct writers we want to track.
//!
//! Project-local `<project>/.lean-ctx` directories (the per-repo index, sibling
//! to `.git`) are a different, legitimate concept and are intentionally NOT
//! flagged — only joins rooted at the user HOME are matched.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Files allowed to construct a home-based `~/.lean-ctx` path today.
///
/// Group 1 — resolver / migrator / uninstaller: these MUST know the legacy
/// location by definition. Group 2 — historical direct readers/writers (tracked
/// debt): permitted for now, must not grow; migrate to typed `core::paths`
/// resolvers over time and delete the entry here when done.
const ALLOWLIST: &[&str] = &[
    // Group 1: legitimate owners of the legacy path.
    "core/config_heal.rs",
    "core/data_dir.rs",
    "core/paths.rs",
    "core/xdg_migrate.rs",
    "uninstall/agents.rs",
    "uninstall/mod.rs",
    "doctor/common.rs",
    // Denies writes: enumerates every location that may hold lean-ctx state or
    // credentials — the legacy dir included — so the protected Codex session
    // cannot modify them. It never creates or reads the legacy path.
    "core/protected_store.rs",
    // Denies writes from agent shells: lists every directory that may hold
    // lean-ctx state (the legacy dir included) so a command cannot write there.
    // It never creates or reads the legacy path. Keys are root-relative; this
    // one lives under crates/lean-ctx-shell-policy/src.
    "self_config.rs",
    // Refuses reads from agent shells: the shell-policy records guard
    // recognises the legacy record locations so it can refuse reads of them.
    // It never creates or writes the legacy path (crates/lean-ctx-shell-policy/src).
    "records_guard.rs",
    // Group 2: pre-existing direct home-writers/readers (tracked debt).
    "report.rs",
    "core/providers/config_provider/discovery.rs",
    "cli/dispatch/analytics/gain.rs",
    "dashboard/routes/agents.rs",
    "tools/ctx_provider.rs",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// True when the file builds the HOME legacy dir `~/.lean-ctx` directly: some
/// `join(".lean-ctx…")` is rooted at a `home` token (`home.join(".lean-ctx")`,
/// `dirs::home_dir()…join(".lean-ctx/logs")`, `…join(".lean-ctx/agents/…")`).
///
/// Both the bare dir (`join(".lean-ctx")`) and any subpath join
/// (`join(".lean-ctx/logs")`, `join(".lean-ctx/agents/tasks.json")`) are
/// matched: the byte right after `.lean-ctx` must be `"` or `/`, so the
/// project markers `.lean-ctx.toml` / `.lean-ctx-id` (followed by `.` / `-`)
/// stay out of scope. This closes the slash-variant gap that previously let
/// `proxy_autostart` (`.lean-ctx/logs`) and `a2a/task` (`.lean-ctx/agents/…`)
/// slip past the firewall.
///
/// The scan spans lines on purpose — the join is frequently chained on its own
/// line below `dirs::home_dir()`, which a line-by-line check missed (it
/// under-counted real writers like `core::agents`). A bounded, char-boundary
/// safe look-back keeps project-local roots (`project_root`, `root`, `cwd`,
/// `dir`) — which carry no `home` token — out of scope by design.
fn builds_home_legacy_path(text: &str) -> bool {
    const PREFIX: &str = r#"join(".lean-ctx"#;
    const LOOKBACK: usize = 160;
    let bytes = text.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(PREFIX) {
        let idx = search_from + rel;
        let after = idx + PREFIX.len();
        // Legacy dir itself (`"`) or a subpath under it (`/`) — never the
        // `.lean-ctx.toml` / `.lean-ctx-id` project markers.
        if matches!(bytes.get(after), Some(b'"' | b'/')) {
            let mut start = idx.saturating_sub(LOOKBACK);
            while start > 0 && !text.is_char_boundary(start) {
                start -= 1;
            }
            if text[start..idx].contains("home") {
                return true;
            }
        }
        search_from = after;
    }
    false
}

#[test]
fn no_new_home_legacy_path_construction() {
    // The engine library, the MCP server (crates/lean-ctx-server), the shell
    // policy (crates/lean-ctx-shell-policy), the modules split above the engine
    // (crates/lean-ctx-engine-ext) and the composition root (crates/lean-ctx)
    // share one ALLOWLIST keyed by the
    // path below each crate's `src/`.
    let roots = [
        crate::engine_dir().join("src"),
        crate::engine_dir().join("crates/lean-ctx-server/src"),
        crate::engine_dir().join("crates/lean-ctx-shell-policy/src"),
        crate::engine_dir().join("crates/lean-ctx-engine-ext/src"),
        crate::engine_dir().join("crates/lean-ctx/src"),
    ];
    let mut offenders = BTreeSet::new();
    for src in &roots {
        let mut files = Vec::new();
        collect_rs_files(src, &mut files);
        assert!(!files.is_empty(), "no source files found under {src:?}");
        for file in &files {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            if builds_home_legacy_path(&text) {
                let rel = file
                    .strip_prefix(src)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                offenders.insert(rel);
            }
        }
    }

    let allow: BTreeSet<String> = ALLOWLIST.iter().map(|s| (*s).to_string()).collect();

    let added: Vec<&String> = offenders.difference(&allow).collect();
    assert!(
        added.is_empty(),
        "New home-based `~/.lean-ctx` path construction detected.\n\
         Use core::paths (data_dir/state_dir/config_dir/cache_dir) instead, or — if\n\
         this is genuinely a resolver/migrator/uninstaller — add the file to\n\
         ALLOWLIST in this test with a reason.\nOffending file(s):\n  {}",
        added
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    let removed: Vec<&String> = allow.difference(&offenders).collect();
    assert!(
        removed.is_empty(),
        "ALLOWLIST has entries that no longer construct a home `~/.lean-ctx` path.\n\
         A writer was migrated to typed dirs — remove it from ALLOWLIST to keep the\n\
         firewall honest:\n  {}",
        removed
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}
