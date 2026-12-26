//! Core config sections (root, ide_paths, lsp, archive, search, embedding).
//! Split out of `schema/mod.rs`; `use super::*` re-imports the key-builder
//! helpers and `SectionSchema`.

#[allow(clippy::wildcard_imports)]
use super::*;
use std::collections::BTreeMap;

use crate::core::bm25_index::page_fields::TITLE_BOOST_KEYS;

pub(super) fn build(sections: &mut BTreeMap<String, SectionSchema>) {
    let cfg = crate::core::config::Config::default();
    let mut root = BTreeMap::new();
    root.insert(
        "ultra_compact".into(),
        key(
            "bool",
            serde_json::json!(false),
            "Legacy flag for maximum compression (use compression_level instead)",
        ),
    );
    root.insert(
        "tee_mode".into(),
        key_enum(
            &["never", "failures", "highcompression", "always"],
            "highcompression",
            "Controls when shell output is tee'd to disk for later retrieval",
        ),
    );
    root.insert(
        "recovery_hints".into(),
        key_enum(
            &["off", "minimal", "full"],
            "minimal",
            "Verbosity of the reactive recovery footer on compressed output (path-first, MCP-optional)",
        ),
    );
    root.insert(
        "output_density".into(),
        key_enum_with_env(
            &["normal", "terse", "ultra"],
            "normal",
            "Controls how dense/compact MCP tool output is formatted",
            "LEAN_CTX_OUTPUT_DENSITY",
        ),
    );
    root.insert(
        "checkpoint_interval".into(),
        key(
            "u32",
            serde_json::json!(cfg.checkpoint_interval),
            "Session checkpoint interval in minutes",
        ),
    );
    root.insert(
        "excluded_commands".into(),
        key(
            "string[]",
            serde_json::json!(cfg.excluded_commands),
            "Commands to exclude from shell hook interception",
        ),
    );
    root.insert(
        "passthrough_urls".into(),
        key(
            "string[]",
            serde_json::json!(cfg.passthrough_urls),
            "URLs to pass through without proxy interception",
        ),
    );
    root.insert(
            "preserve_compact_formats".into(),
            key(
                "string[]",
                serde_json::json!(cfg.preserve_compact_formats),
                "Already-compact output formats preserved verbatim instead of recompressed (e.g. [\"toon\"]). Set to [] to disable",
            ),
        );
    root.insert(
        "crush_verbatim_json".into(),
        key_with_env(
            "bool",
            serde_json::json!(cfg.crush_verbatim_json),
            "Opt-in: losslessly crush array-heavy JSON from verbatim data commands (gh api, jq, kubectl get -o json, curl). Off by default keeps them verbatim. Reshapes only when it at least halves the payload; fully reconstructible",
            "LEAN_CTX_CRUSH_VERBATIM_JSON",
        ),
    );
    root.insert("slow_command_threshold_ms".into(), key("u64", serde_json::json!(cfg.slow_command_threshold_ms), "Commands taking longer than this (ms) are recorded in the slow log. Set to 0 to disable"));
    root.insert(
        "theme".into(),
        key(
            "string",
            serde_json::json!(cfg.theme),
            "Dashboard color theme",
        ),
    );
    root.insert(
        "buddy_enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.buddy_enabled),
            "Enable the experimental local buddy helper. It does not enable a public multi-agent product or MCP surface.",
        ),
    );
    root.insert(
            "enable_wakeup_ctx".into(),
            key(
                "bool",
                serde_json::json!(cfg.enable_wakeup_ctx),
                "Append wakeup briefing (facts, session summary) to the session-start overview. Set false to reduce context bloat.",
            ),
        );
    root.insert(
        "redirect_exclude".into(),
        key(
            "string[]",
            serde_json::json!(cfg.redirect_exclude),
            "File globs lean-ctx delivers verbatim: native reads skip the hook redirect and automatic ctx_read modes return them in full (e.g. [\"docs/**\", \"*.json\"]). LEAN_CTX_HOOK_EXCLUDE (comma-separated) takes precedence.",
        ),
    );
    root.insert(
        "disabled_tools".into(),
        key(
            "string[]",
            serde_json::json!(cfg.disabled_tools),
            "Tools to exclude from the MCP tool list",
        ),
    );
    root.insert(
        "prefer_native_editor".into(),
        key(
            "bool",
            serde_json::json!(cfg.prefer_native_editor),
            "Disable lean-ctx edit tools (ctx_edit, ctx_patch) so the host's native editor handles edits (#454)",
        ),
    );
    root.insert(
            "default_tool_categories".into(),
            key(
                "string[]",
                serde_json::json!(cfg.default_tool_categories),
                "Tool categories active by default. `core` is the default; `session` enables experimental local collaboration tools only when explicitly listed. Override via LCTX_DEFAULT_CATEGORIES",
            ),
        );
    root.insert(
        "no_degrade".into(),
        key(
            "boolean",
            serde_json::json!(cfg.no_degrade),
            "Disable all automatic read-mode degradation. Override via LCTX_NO_DEGRADE=1",
        ),
    );
    root.insert(
        "delta_explicit".into(),
        key(
            "boolean",
            serde_json::json!(cfg.delta_explicit),
            "Legacy delta preference (opt-in); concrete per-call full/lines requests remain fresh and exact. Use mode=auto or mode=diff for reduced re-reads. Override via LCTX_DELTA_EXPLICIT=1",
        ),
    );
    root.insert(
        "profile".into(),
        key(
            "string",
            serde_json::json!(cfg.profile.as_deref().unwrap_or("")),
            "Persistent profile name. Checked after LEAN_CTX_PROFILE env var. Set via: lean-ctx config set profile passthrough",
        ),
    );
    root.insert(
        "config_profile".into(),
        key_with_env(
            "string",
            serde_json::json!(cfg.config_profile.as_deref().unwrap_or("")),
            "Named configuration overlay to merge from [profiles.<name>]",
            "LEAN_CTX_CONFIG_PROFILE",
        ),
    );
    root.insert(
        "profiles".into(),
        key(
            "table",
            serde_json::json!({}),
            "Named partial configuration overlays; nested tables merge recursively over base settings",
        ),
    );
    root.insert(
        "tool_profile".into(),
        key_enum(
            &["minimal", "standard", "power"],
            cfg.tool_profile.as_deref().unwrap_or(""),
            "Tool visibility profile: minimal (5 tools), standard (16), power (all). Override via LEAN_CTX_TOOL_PROFILE",
        ),
    );
    root.insert(
        "tools_enabled".into(),
        key(
            "string[]",
            serde_json::json!(cfg.tools_enabled),
            "Explicit list of enabled tool names. Used only when no tool_profile is pinned (tool_profile takes precedence); leave tool_profile unset to apply this list. The universal invoker ctx_call stays advertised so unlisted tools remain reachable — add it to disabled_tools (disabled_tools = [\"ctx_call\"]) to make this allowlist authoritative.",
        ),
    );
    root.insert(
        "rules_scope".into(),
        key_enum(
            &["both", "global", "project"],
            "both",
            "Where agent rule files are installed. Override via LEAN_CTX_RULES_SCOPE",
        ),
    );
    root.insert(
        "rules_injection".into(),
        key_enum(
            &["shared", "dedicated", "off"],
            "shared",
            "How rules load for CLAUDE.md/AGENTS.md/GEMINI.md agents: shared block, \
             dedicated (no shared-file edits; SessionStart hook / instructions[] / \
             context.fileName), or off (write no rules file — for hosts that supply \
             their own steering or phase-isolated/non-caching harnesses). Override via \
             LEAN_CTX_RULES_INJECTION",
        ),
    );
    root.insert(
        "permission_inheritance".into(),
        key_enum_with_env(
            &["off", "on"],
            "on",
            "Mirror the host IDE's permission rules onto lean-ctx tools (v1: \
             OpenCode). When on, ctx_shell honors your bash/rm * rules instead of \
             bypassing them",
            "LEAN_CTX_PERMISSION_INHERITANCE",
        ),
    );
    root.insert(
        "persona".into(),
        key_with_env(
            "string",
            serde_json::json!("coding"),
            "Active context persona (persona-spec-v1): selects the domain bundle — \
             tool surface, read-mode/compressor/chunker defaults, intent taxonomy, \
             sensitivity floor. Built-ins: coding (default), research, lead-gen, \
             support, data-analysis; or a custom <name>.toml from the personas dir. \
             Override via LEAN_CTX_PERSONA",
            "LEAN_CTX_PERSONA",
        ),
    );
    root.insert(
        "extra_ignore_patterns".into(),
        key(
            "string[]",
            serde_json::json!(cfg.extra_ignore_patterns),
            "Extra glob patterns to ignore in graph/overview/preload",
        ),
    );
    root.insert(
        "terse_agent".into(),
        key_enum_with_env(
            &["off", "lite", "full", "ultra"],
            "off",
            "Controls agent output verbosity via instructions injection",
            "LEAN_CTX_TERSE_AGENT",
        ),
    );
    root.insert(
            "compression_level".into(),
            key_enum_with_env(
                &["off", "lite", "standard", "max"],
                "lite",
                "Unified output-style level for the model's prose (not tool-output compression). lite=plain concise (default), standard/max=denser symbolic 'power modes'",
                "LEAN_CTX_COMPRESSION",
            ),
        );
    root.insert(
        "compression_aggressiveness".into(),
        key_with_env(
            "f64",
            serde_json::json!(cfg.compression_aggressiveness),
            "Global compression intensity 0.0 (lossless) – 1.0 (max), mapped onto read modes/entropy/IB. Empty = per-mode defaults",
            "LEAN_CTX_AGGRESSIVENESS",
        ),
    );
    root.insert(
        "allow_paths".into(),
        key_with_env(
            "string[]",
            serde_json::json!(cfg.allow_paths),
            "Additional paths allowed by PathJail (absolute)",
            "LEAN_CTX_ALLOW_PATH",
        ),
    );
    root.insert(
        "allow_ide_config_dirs".into(),
        key_with_env(
            "bool",
            serde_json::json!(cfg.allow_ide_config_dirs),
            "Allow jailed ctx_* tools to read home-level IDE config dirs (registry-derived; covers all editors). Off by default — exposes other agents' sessions/credentials",
            "LEAN_CTX_ALLOW_IDE_DIRS",
        ),
    );
    root.insert(
        "extra_roots".into(),
        key_with_env(
            "string[]",
            serde_json::json!(cfg.extra_roots),
            "Extra project roots for multi-root workspaces (auto-added to PathJail allow-list)",
            "LEAN_CTX_EXTRA_ROOTS",
        ),
    );
    root.insert(
        "read_only_roots".into(),
        key_with_env(
            "string[]",
            serde_json::json!(cfg.read_only_roots),
            "Read-only sibling roots: reads allowed, writes always denied (edit/refactor/export)",
            "LEAN_CTX_READ_ONLY_ROOTS",
        ),
    );
    root.insert(
        "allow_symlink_roots".into(),
        key_with_env(
            "string[]",
            serde_json::json!(cfg.allow_symlink_roots),
            "Trusted roots OUTSIDE $HOME lean-ctx may follow when an agent config is symlinked there (#596). Empty = strict $HOME-only",
            "LEAN_CTX_ALLOW_SYMLINK_ROOTS",
        ),
    );
    root.insert(
        "content_defined_chunking".into(),
        key(
            "bool",
            serde_json::json!(false),
            "Enable Rabin-Karp chunking for cache-optimal output ordering",
        ),
    );
    root.insert(
        "minimal_overhead".into(),
        key_with_env(
            "bool",
            serde_json::json!(true),
            "Skip session/knowledge/gotcha blocks in MCP instructions",
            "LEAN_CTX_MINIMAL",
        ),
    );
    root.insert(
        "symbol_map_auto".into(),
        key(
            "bool",
            serde_json::json!(false),
            "Opt-in: α-code identifier substitution in aggressive reads (>50-file projects). Off by default — abbreviated symbols hinder editing/refactoring",
        ),
    );
    root.insert(
        "structure_first".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Opt-in: bias `auto` toward structure-first reads (map) for medium code files on a cold read. Off by default — for phase-isolated harnesses with no warm-session cache payback. Override via LEAN_CTX_STRUCTURE_FIRST",
            "LEAN_CTX_STRUCTURE_FIRST",
        ),
    );
    root.insert(
        "auto_mode_learning".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "No effect (kept so existing configs load): the learned `auto` signals are retired, so `auto` is always the deterministic capability-guard and size/task cascade. Per-path bounce memory still applies. LEAN_CTX_AUTO_MODE_LEARNING is ignored as well",
            "LEAN_CTX_AUTO_MODE_LEARNING",
        ),
    );
    root.insert(
        "journal_enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.journal_enabled),
            "Write human-readable activity journal to ~/.lean-ctx/journal.md",
        ),
    );
    root.insert(
        "auto_capture".into(),
        key(
            "bool",
            serde_json::json!(cfg.auto_capture),
            "Automatic knowledge capture from tool findings",
        ),
    );
    root.insert(
        "turn_fresh_limit".into(),
        key_with_env(
            "usize",
            serde_json::json!(cfg.turn_fresh_limit),
            "Maximum fresh tokens in one tool response (turn budget); larger output is compressed further. 0 = unlimited",
            "LEAN_CTX_TURN_FRESH_LIMIT",
        ),
    );
    root.insert(
        "turn_fresh_limit_verbatim".into(),
        key_with_env(
            "usize",
            serde_json::json!(cfg.turn_fresh_limit_verbatim),
            "Turn budget for a response the caller asked to be verbatim (ctx_read raw=true or mode=\"raw\"). 0 = unlimited",
            "LEAN_CTX_TURN_FRESH_LIMIT_VERBATIM",
        ),
    );
    // #2283: keys the loader and `config init --full` know, described here so
    // `config set` accepts them and the reference lists them.
    root.insert(
        "annotation_threshold_pct".into(),
        key(
            "u8",
            serde_json::json!(cfg.annotation_threshold_pct),
            "Minimum savings in percent for a savings annotation in a tool response; below it the annotation is left out because it would cost more than it says",
        ),
    );
    root.insert(
        "compression_annotation".into(),
        key_enum_with_env(
            &["quantized", "full", "none"],
            "quantized",
            "Style of the savings annotation: quantized (default) rounds to 10 % steps, full shows the exact percentage, none leaves annotations out",
            "LEAN_CTX_COMPRESSION_ANNOTATION",
        ),
    );
    root.insert(
        "progressive_signatures_max".into(),
        key(
            "u32",
            serde_json::json!(cfg.progressive_signatures_max),
            "Progressive reads: a file longer than progressive_threshold_lines and up to this many lines is shown as signatures; a longer file is shown as a map",
        ),
    );
    root.insert(
        "proxy_allowed_hosts".into(),
        key(
            "string[]",
            serde_json::json!(cfg.proxy_allowed_hosts),
            "Host names or IPs (without port) the proxy accepts in the Host header when it listens on a non-loopback address; guards against DNS rebinding. Loopback names are always allowed. Empty with a non-loopback bind: only loopback Host headers pass",
        ),
    );
    root.insert(
        "shell_allow_inline_scripts".into(),
        key_with_env(
            "bool",
            serde_json::json!(cfg.shell_allow_inline_scripts),
            "Allow inline code such as python3 -c or node -e in ctx_shell. Off by default because inline code leaves no file to audit",
            "LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS",
        ),
    );
    root.insert(
        "shell_heavy_prefixes".into(),
        key(
            "string[]",
            serde_json::json!(cfg.shell_heavy_prefixes),
            "Extra command prefixes that get the long timeout for heavy commands, added to the built-in list. Example: [\"python3 \", \"./scripts/\"]",
        ),
    );
    root.insert(
        "progressive_disclosure".into(),
        key_with_env(
            "bool",
            serde_json::json!(cfg.progressive_disclosure),
            "First reads of large files return a compact overview (signatures or map) instead of the full content; explicit mode= or lines= always bypass it",
            "LEAN_CTX_PROGRESSIVE_DISCLOSURE",
        ),
    );
    root.insert(
        "progressive_threshold_lines".into(),
        key(
            "u32",
            serde_json::json!(cfg.progressive_threshold_lines),
            "With progressive_disclosure, files with fewer lines than this are always delivered in full",
        ),
    );
    root.insert(
        "team_share_content".into(),
        key(
            "bool",
            serde_json::json!(cfg.team_share_content),
            "Team content sharing. false: no bus post, work-graph write, knowledge entry or artifact publication leaves for the hosted Team service; presence, leases and reads continue.",
        ),
    );
    root.insert(
            "cache_policy".into(),
            key_with_env(
                "enum(aggressive|safe|off)",
                serde_json::json!("aggressive"),
                "Cache policy for ctx_read: aggressive (13-tok stubs), safe (map on hit), off (always disk)",
                "LEAN_CTX_CACHE_POLICY",
            ),
        );
    root.insert(
        "bypass_hints".into(),
        key_enum_with_env(
            &["on", "off", "aggressive"],
            "on",
            "Bypass-hint mode: when agents use native Read/Grep instead of lean-ctx \
             tools, a hint is appended to the next tool response. on (default), off, \
             aggressive (hint on every call, no cooldown). Override via \
             LEAN_CTX_BYPASS_HINTS",
            "LEAN_CTX_BYPASS_HINTS",
        ),
    );
    root.insert(
        "cache_max_tokens".into(),
        key_with_env(
            "usize",
            serde_json::json!(cfg.cache_max_tokens),
            "Token budget for the in-memory ctx_read cache (0 = built-in default 2M). When exceeded, least-valuable entries are evicted immediately via RRF (recency x frequency x size) so reads never block; eviction is not deferred to the staleness TTL",
            "LEAN_CTX_CACHE_MAX_TOKENS",
        ),
    );
    root.insert(
            "shadow_mode".into(),
            key_with_env(
                "bool",
                serde_json::json!(true),
                "Default on: lean-ctx steers agents to ctx_* MCP tools, and an explicit hook_mode = \"replace\" may deny native tools. shadow_mode = false caps every agent at Hybrid — native tools are never denied.",
                "LEAN_CTX_SHADOW_MODE",
            ),
        );
    root.insert("hook_mode".into(), hook_mode_key());
    root.insert(
        "shell_hook_mode".into(),
        key_enum_with_env(
            &["auto", "rewrite", "deny"],
            "auto",
            "How the PreToolUse shell hook treats native Bash/Shell calls (#1278). \
             rewrite: rewrite known read/search/list commands, unknown commands pass \
             through raw. deny: block native shell outright so every command goes \
             through ctx_shell (fail-opens: lean-ctx disabled, MCP daemon dead, \
             explicit shadow-only surface). auto (default): currently rewrite",
            "LEAN_CTX_SHELL_HOOK_MODE",
        ),
    );
    root.insert(
        "prompt_reinject".into(),
        key_enum_with_env(
            &["auto", "on", "off"],
            "auto",
            "Per-turn tool-routing reinjection (#1288): the UserPromptSubmit hook \
             emits a one-line additionalContext reminder of the ctx_* routing, so it \
             post-dates session-level harness instructions preferring native Bash. \
             auto (default): off — the rules channel already carries the routing \
             once (A3); on: every turn. Costs ~45 tokens per turn when active",
            "LEAN_CTX_PROMPT_REINJECT",
        ),
    );
    root.insert(
        "read_redirect".into(),
        key_enum_with_env(
            &["auto", "on", "off"],
            "auto",
            "Controls the native-Read → ctx_read redirect hook. auto (default): redirect everywhere except hosts with a native read-before-write guard (Claude Code / CodeBuddy), where rewriting Read to a temp copy breaks native Write/Edit (#637). on: always redirect. off: never redirect native Read (ctx_read MCP tool + Grep/Glob redirect stay active)",
            "LEAN_CTX_READ_REDIRECT",
        ),
    );
    root.insert(
        "read_dedup".into(),
        key_enum_with_env(
            &["auto", "on", "off"],
            "auto",
            "Controls the PostToolUse native-Read re-read dedup. auto (default): replace only re-reads of unchanged files with the compact stub, and only on guard hosts (Claude Code / CodeBuddy) where the PreToolUse redirect is off — first reads stay byte-identical and the read-before-write guard is untouched. on: dedup wherever the hook fires. off: never replace a Read result",
            "LEAN_CTX_READ_DEDUP",
        ),
    );
    root.insert(
        "shell_approval".into(),
        key_enum_with_env(
            &["ask", "off"],
            "ask",
            "Whether ctx_shell may ask you to approve a command the shell allowlist does not name. ask (default): when the MCP client supports elicitation, a command refused only for unlisted programs is put to you (allow once, for this session, always, or deny); hard blocks (eval, inline interpreter code, dangerous flags) are never asked about. off: refuse without asking. Global only",
            "LEAN_CTX_SHELL_APPROVAL",
        ),
    );
    root.insert(
        "execute_allowed_languages".into(),
        key(
            "array",
            serde_json::json!([]),
            "Languages ctx_execute runs without asking (python, javascript, ...). Written when you answer its approval prompt with always allow; shell code follows the shell allowlist instead. Global only",
        ),
    );
    root.insert(
        "debug_log".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Opt-in (default off): write a human-readable debug log of intercepted MCP tool calls and hook routing decisions (lean-ctx vs native, with the reason) to <state_dir>/logs/debug.log. View with `lean-ctx debug-log`",
            "LEAN_CTX_DEBUG_LOG",
        ),
    );
    root.insert(
        "shell_hook_disabled".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Disable shell hook injection",
            "LEAN_CTX_NO_HOOK",
        ),
    );
    root.insert(
        "shell_activation".into(),
        key_enum_with_env(
            &["always", "agents-only", "off"],
            "agents-only",
            "Controls when the shell hook auto-activates aliases (agents-only since #699: transparent in plain human terminals)",
            "LEAN_CTX_SHELL_ACTIVATION",
        ),
    );
    root.insert(
        "skip_agent_aliases".into(),
        key(
            "bool",
            serde_json::json!(cfg.skip_agent_aliases),
            "Do not install agent CLI aliases (claude, codex, gemini) into shell rc files. Existing alias blocks are removed on next setup",
        ),
    );
    root.insert(
        "update_check_disabled".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Disable the daily version check",
            "LEAN_CTX_NO_UPDATE_CHECK",
        ),
    );
    root.insert(
        "bm25_max_cache_mb".into(),
        key_with_env(
            "u64",
            serde_json::json!(cfg.bm25_max_cache_mb),
            "Maximum BM25 cache file size in MB",
            "LEAN_CTX_BM25_MAX_CACHE_MB",
        ),
    );
    root.insert(
            "graph_index_max_files".into(),
            key(
                "u64",
                serde_json::json!(cfg.graph_index_max_files),
                "Maximum files in graph index (default 15000). 0 = unlimited. Lower it to cap constrained systems",
            ),
        );
    root.insert(
            "bm25_max_files".into(),
            key(
                "u64",
                serde_json::json!(cfg.bm25_max_files),
                "Maximum files in the BM25 corpus (the semantic index chunks the same corpus). 0 = unlimited",
            ),
        );
    root.insert(
        "memory_profile".into(),
        key_enum_with_env(
            &["low", "balanced", "performance"],
            "performance",
            "Controls RAM vs feature trade-off (performance = max quality)",
            "LEAN_CTX_MEMORY_PROFILE",
        ),
    );
    root.insert(
        "semantic_mode".into(),
        key_enum_with_env(
            &["off", "auto", "eager"],
            "auto",
            "Semantic code intelligence: off, auto (use only running language servers / a live IDE), eager (may start language servers; trusted workspaces only)",
            "LEAN_CTX_SEMANTIC_MODE",
        ),
    );
    root.insert(
        "memory_cleanup".into(),
        key_enum_with_env(
            &["aggressive", "shared"],
            "shared",
            "Controls how aggressively memory is freed when idle. shared (default): cache kept for 1 hour. aggressive: cleared after 5 minutes idle, for low-memory devices",
            "LEAN_CTX_MEMORY_CLEANUP",
        ),
    );
    root.insert(
            "savings_footer".into(),
            key_enum_with_env(
                &["auto", "always", "never"],
                "never",
                "Controls visibility of token savings footers: never (default), always (show on every response), auto (context-dependent). Also: LEAN_CTX_SHOW_SAVINGS=1|0",
                "LEAN_CTX_SAVINGS_FOOTER",
            ),
        );
    root.insert(
        "behavior_nudges".into(),
        key(
            "String",
            serde_json::json!("auto"),
            "In-band behavior hints (heavy full/raw reads, search→read→search chains): auto (default, one hint per pattern per session) or off. Detections are always counted for `tools health`.",
        ),
    );
    root.insert(
        "max_ram_percent".into(),
        key_with_env(
            "u8",
            serde_json::json!(cfg.max_ram_percent),
            "Soft process-RSS target as % of system RAM (1-50, default 5); eviction/throttling policy, not an OS hard cap",
            "LEAN_CTX_MAX_RAM_PERCENT",
        ),
    );
    root.insert(
        "mcp_max_rss_mb".into(),
        key_with_env(
            "u64",
            serde_json::json!(cfg.mcp_max_rss_mb),
            "Per-process RSS target (MB) of each stdio MCP server; the guardian evicts above the lower of this and max_ram_percent (default 512, 0 = percent only)",
            "LEAN_CTX_MCP_MAX_RSS_MB",
        ),
    );
    root.insert("daemon_max_rss_mb".into(), daemon_max_rss_key(&cfg));
    root.insert(
        "mcp_idle_exit_minutes".into(),
        key_with_env(
            "u64",
            serde_json::json!(cfg.mcp_idle_exit_minutes),
            "Exit a stdio MCP server after this many minutes without a tool call (0 = never, default). Hosts that do not restart servers (Codex) lose lean-ctx in a resumed thread",
            "LEAN_CTX_MCP_IDLE_EXIT_MINUTES",
        ),
    );
    root.insert(
        "max_disk_mb".into(),
        key_with_env(
            "u64",
            serde_json::json!(cfg.max_disk_mb),
            "Simplified disk budget in MB (0 = disabled). Distributes: archive ~25%, BM25 ~10%",
            "LEAN_CTX_MAX_DISK_MB",
        ),
    );
    root.insert(
        "max_index_threads".into(),
        key_with_env(
            "usize",
            serde_json::json!(cfg.max_index_threads),
            "Cap rayon threads for the CPU-heavy index build (0 = all cores). Bounds per-instance CPU so concurrent sessions don't saturate the host on startup",
            "LEANCTX_INDEX_THREADS",
        ),
    );
    root.insert(
        "max_staleness_days".into(),
        key_with_env(
            "u32",
            serde_json::json!(cfg.max_staleness_days),
            "Auto-purge data older than N days (0 = disabled). Flows into archive.max_age_hours",
            "LEAN_CTX_MAX_STALENESS_DAYS",
        ),
    );
    root.insert(
        "session_retention_days".into(),
        key_with_env(
            "u32",
            serde_json::json!(cfg.session_retention_days),
            "Retention window for explicit session cleanup; independent from archive retention and preserves the newest session per project",
            "LEAN_CTX_SESSION_RETENTION_DAYS",
        ),
    );
    root.insert(
        "project_root".into(),
        key_with_env(
            "string?",
            serde_json::json!(null),
            "Explicit project root directory. Prevents accidental home-directory scans",
            "LEAN_CTX_PROJECT_ROOT",
        ),
    );
    root.insert(
            "proxy_enabled".into(),
            key(
                "bool?",
                serde_json::json!(null),
                "Enable/disable the proxy layer. null = auto-detect, true = force on, false = force off",
            ),
        );
    root.insert(
            "proxy_port".into(),
            key(
                "u16?",
                serde_json::json!(null),
                "Custom proxy port (default: 4444). Useful for multi-user systems. Env: LEAN_CTX_PROXY_PORT",
            ),
        );
    root.insert(
            "proxy_timeout_ms".into(),
            key(
                "u64?",
                serde_json::json!(null),
                "Proxy reachability timeout in ms (default: 200). Override via LEAN_CTX_PROXY_TIMEOUT_MS",
            ),
        );
    root.insert(
        "proxy_require_token".into(),
        key(
            "bool",
            serde_json::json!(cfg.proxy_require_token),
            "Require lean-ctx Bearer token authentication and disable provider API key fallback",
        ),
    );
    root.insert(
        "proxy_loopback_open".into(),
        key(
            "bool",
            serde_json::json!(cfg.proxy_loopback_open),
            "Skip ALL proxy authentication on loopback binds. MCP/HTTP clients work without tokens. Ignored on non-loopback (gateway mode)",
        ),
    );
    root.insert(
        "dashboard_auth".into(),
        key(
            "bool",
            serde_json::json!(cfg.dashboard_auth),
            "Require Bearer-token auth for the dashboard (default true). Set false for no-auth mode protected by Sec-Fetch-Site/Origin/Host checks. Override per-run with --no-auth or LEAN_CTX_DASHBOARD_AUTH",
        ),
    );
    root.insert(
        "response_verbosity".into(),
        key_enum_with_env(
            &["full", "headers_only"],
            "full",
            "Controls how verbose tool responses are. full (default): the whole tool output. headers_only: one header line per tool call instead of the output. Legacy values from older docs still load: normal and compact read as full, minimal as headers_only",
            "LEAN_CTX_RESPONSE_VERBOSITY",
        ),
    );
    for (name, schema) in super::signer_trust_keys() {
        root.insert(name.into(), schema);
    }
    root.insert(
        "hook_binary".into(),
        key_with_env(
            "string?",
            serde_json::json!(null),
            "Verbatim binary path/expression for generated agent-hook commands (e.g. $HOME/.local/bin/lean-ctx) — for settings files synced across machines with different usernames. Shell-expanded by the hook host at run time; doctor accepts it as current. Empty = automatic absolute-path resolution",
            "LEAN_CTX_HOOK_BINARY",
        ),
    );
    root.insert(
        "path_jail".into(),
        key(
            "bool?",
            serde_json::json!(null),
            "Filesystem path jail. null/true = enforced (what it admits is set by path_jail_scope). false = the blanket \"any path\" opt-out — every tool path is allowed (for containers/sandboxes where the boundary is external). Compression and secret redaction are unaffected. Flip both planes at once with `lean-ctx yolo` / `lean-ctx secure`",
        ),
    );
    root.insert(
        "path_jail_scope".into(),
        key_with_env(
            "string?",
            serde_json::json!(null),
            "What the enforced path jail admits. null/\"projects\" (default since 3.12.1) = every project below ~ is readable (a path counts when a folder between it and ~ holds .git, Cargo.toml, package.json, …; loose personal files do not); writes stay in the session's project + allow entries. \"home\" (the default of 3.11.3–3.12.0, reported as a jail relaxation) = everything below your home directory, read and write, except protected zones: top-level dot entries (~/.ssh, ~/.aws, ~/.config, other agents' dirs), ~/Library, ~/AppData, ~/snap. \"project\" = only the active project + allow_paths/extra_roots/read_only_roots. Open one more dir with `lean-ctx allow-path <dir>`. Falls back to \"project\" for an implausible $HOME. Global-only",
            "LEAN_CTX_PATH_JAIL_SCOPE",
        ),
    );
    root.insert(
        "sandbox_level".into(),
        key_with_env(
            "u8",
            serde_json::json!(0),
            "Sandbox strictness level (0=default, 1=strict, 2=paranoid)",
            "LEAN_CTX_SANDBOX_LEVEL",
        ),
    );
    root.insert(
        "reference_results".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Store large tool outputs as references instead of inline content",
            "LEAN_CTX_REFERENCE_RESULTS",
        ),
    );
    root.insert(
        "agent_token_budget".into(),
        key(
            "usize",
            serde_json::json!(0),
            "Default per-agent token budget. 0 = unlimited",
        ),
    );
    root.insert(
        "shell_allowlist".into(),
        key_with_env(
            "array",
            serde_json::Value::Null,
            "Shell command allowlist: only listed binaries are permitted. Unset = the built-in list of common dev tools. Setting it replaces the whole built-in list; use shell_allowlist_extra to add commands. An empty list disables the allowlist",
            "LEAN_CTX_SHELL_ALLOWLIST",
        ),
    );
    root.insert(
            "shell_allowlist_extra".into(),
            key(
                "array",
                serde_json::json!([]),
                "Commands merged on top of shell_allowlist without replacing the defaults. Managed via `lean-ctx allow <cmd>`",
            ),
        );
    root.insert(
        "shell_strict_mode".into(),
        key(
            "bool",
            serde_json::json!(false),
            "Block $(), backticks, <() in shell arguments. Default false = warn only.",
        ),
    );
    root.insert(
        "shell_allowlist_subcommand_scoping".into(),
        key(
            "bool",
            serde_json::json!(true),
            "Scope a multi-word shell_allowlist entry to the exact subcommand/prefix it names (GH #1419). Default true; set false to fall back to base-binary-only matching.",
        ),
    );
    root.insert(
        "shell_security".into(),
        key_with_env(
            "string",
            serde_json::json!("enforce"),
            "Shell command gating: enforce (default, secure), warn (log only, never block) or off (skip allowlist + hard blocks; compression stays active)",
            "LEAN_CTX_SHELL_SECURITY",
        ),
    );
    root.insert(
        "shell_timeout_secs".into(),
        key_with_env(
            "u64?",
            serde_json::json!(null),
            "Shell command timeout (seconds) for normal commands. null = built-in 2-minute default. LEAN_CTX_SHELL_TIMEOUT_MS overrides both tiers (in ms)",
            "LEAN_CTX_SHELL_TIMEOUT_SECS",
        ),
    );
    root.insert(
        "shell_heavy_timeout_secs".into(),
        key_with_env(
            "u64?",
            serde_json::json!(null),
            "Shell command timeout (seconds) for heavy commands (cargo build/test, make, docker build, git commit/push). null = built-in 10-minute ceiling",
            "LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS",
        ),
    );
    root.insert(
        "shell_max_command_bytes".into(),
        shell_max_command_bytes_schema(),
    );
    root.insert(
        "shell_allow_writes".into(),
        key_with_env(
            "bool",
            serde_json::json!(false),
            "Allow ctx_shell file-write redirects (>, >>, tee, heredoc-to-file, curl -o, wget default mode). Default false — prefer the native Write/Edit tool. The real command gating (allowlist, dangerous-pattern, interpreter-eval) still applies",
            "LEAN_CTX_SHELL_ALLOW_WRITES",
        ),
    );
    root.insert(
        "write_allow_paths".into(),
        key(
            "string[]",
            serde_json::json!(cfg.write_allow_paths),
            "Extra absolute paths for ctx_shell redirects, tee output and downloads, beyond the scratch dirs. Capture into the session's project and allow_paths/extra_roots is always allowed; empty = OS temp directories only",
        ),
    );

    sections.insert(
        "root".into(),
        SectionSchema {
            description: "Top-level configuration keys".into(),
            keys: root,
        },
    );

    sections.insert(
            "ide_paths".into(),
            SectionSchema {
                description: "Per-IDE allowed paths. Keys are agent names (cursor, codex, opencode, antigravity, etc.), values are arrays of paths to index for that agent".into(),
                keys: BTreeMap::new(),
            },
        );

    sections.insert(
            "model_context_windows".into(),
            SectionSchema {
                description: "Per-model context-window overrides in tokens. Keys are model names (case-insensitive), values override every registry layer — use for models the bundled/local registry does not know yet. Bracketed window markers in the model name itself (e.g. `claude-opus-4-8[1m]`) are parsed automatically and need no entry here. Example: `[model_context_windows]\\n\"my-custom-model\" = 500000`".into(),
                keys: BTreeMap::new(),
            },
        );

    let mut lsp_keys = BTreeMap::new();
    lsp_keys.insert(
        "rust".into(),
        key(
            "string?",
            serde_json::json!(null),
            "Custom path to rust-analyzer binary",
        ),
    );
    lsp_keys.insert(
        "typescript".into(),
        key(
            "string?",
            serde_json::json!(null),
            "Custom path to typescript-language-server binary",
        ),
    );
    lsp_keys.insert(
        "python".into(),
        key(
            "string?",
            serde_json::json!(null),
            "Custom path to pylsp binary",
        ),
    );
    lsp_keys.insert(
        "go".into(),
        key(
            "string?",
            serde_json::json!(null),
            "Custom path to gopls binary",
        ),
    );
    sections.insert(
        "lsp".into(),
        SectionSchema {
            description: "LSP server binary overrides. Map language name to custom binary path"
                .into(),
            keys: lsp_keys,
        },
    );

    let mut archive = BTreeMap::new();
    archive.insert(
        "enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.archive.enabled),
            "Enable zero-loss compression archive",
        ),
    );
    archive.insert(
        "threshold_chars".into(),
        key(
            "usize",
            serde_json::json!(cfg.archive.threshold_chars),
            "Minimum output size (chars) to trigger archiving",
        ),
    );
    archive.insert(
        "max_age_hours".into(),
        key(
            "u64",
            serde_json::json!(cfg.archive.max_age_hours),
            "Maximum age of archived entries before cleanup",
        ),
    );
    archive.insert(
        "max_disk_mb".into(),
        key(
            "u64",
            serde_json::json!(cfg.archive.max_disk_mb),
            "Maximum total disk usage for the archive",
        ),
    );
    archive.insert(
            "ephemeral".into(),
            key("bool", serde_json::json!(cfg.archive.ephemeral), "Replace large results with summary+ref (ctx_expand to retrieve). Env: LEAN_CTX_EPHEMERAL"),
        );
    archive.insert(
        "ephemeral_min_tokens".into(),
        key("usize", serde_json::json!(cfg.archive.ephemeral_min_tokens), "Minimum output tokens before the ephemeral firewall replaces inline body with summary+ref. Env: LEAN_CTX_EPHEMERAL_MIN_TOKENS"),
    );
    archive.insert(
        "verbatim_max_tokens".into(),
        key("usize", serde_json::json!(cfg.archive.verbatim_max_tokens), "Context-window cap for implicitly verbatim ctx_shell deliveries (dataset passthrough, inline=true): above this many tokens the delivery becomes a lossless head+tail digest + ctx_expand ref. Explicit raw/bypass is never capped; 0 disables. Env: LEAN_CTX_VERBATIM_MAX_TOKENS"),
    );
    archive.insert(
        "inline_max_bytes".into(),
        key("usize", serde_json::json!(cfg.archive.inline_max_bytes), "Maximum ctx_shell(inline=true) output size in bytes before archive/firewall handling. Env: LEAN_CTX_INLINE_MAX_BYTES"),
    );
    archive.insert(
        "raw_commands".into(),
        key("Vec<String>", serde_json::json!(cfg.archive.raw_commands), "Programs whose ctx_shell output is a dataset (rows/JSON) and passes through verbatim at any size, never archived or elided. `gh` is included automatically when the command uses --json/--jq. Set to [] to disable"),
    );
    sections.insert(
        "archive".into(),
        SectionSchema {
            description:
                "Settings for the zero-loss compression archive (large tool outputs saved to disk)"
                    .into(),
            keys: archive,
        },
    );

    let mut search = BTreeMap::new();
    search.insert(
        "bm25_weight".into(),
        key(
            "f64",
            serde_json::json!(cfg.search.bm25_weight),
            "BM25 lexical search weight in RRF fusion",
        ),
    );
    search.insert(
        "dense_weight".into(),
        key(
            "f64",
            serde_json::json!(cfg.search.dense_weight),
            "Dense vector search weight in RRF fusion",
        ),
    );
    search.insert(
        "bm25_candidates".into(),
        key(
            "usize",
            serde_json::json!(cfg.search.bm25_candidates),
            "Number of BM25 candidates to retrieve before fusion",
        ),
    );
    search.insert(
        "dense_candidates".into(),
        key(
            "usize",
            serde_json::json!(cfg.search.dense_candidates),
            "Number of dense candidates to retrieve before fusion",
        ),
    );
    search.insert(
        "splade_weight".into(),
        key(
            "f64",
            serde_json::json!(cfg.search.splade_weight),
            "SPLADE expansion weight (0.0 to disable)",
        ),
    );
    search.insert(
        "fusion".into(),
        key_enum(
            &["rrf", "interleave"],
            "rrf",
            "How BM25 and dense rankings merge. rrf sums reciprocal ranks, then applies SPLADE, session-graph and rerank boosts. interleave alternates the two lists (BM25 #1, dense #1, …), keeps the first chunk per file and skips those boosts; for small corpora where nearly every chunk is in both lists.",
        ),
    );
    search.insert(
        "dense_enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.search.dense_enabled),
            "Enable the dense (embedding) retrieval path. false → hybrid search ranks with BM25 + graph + rerank (+ SPLADE) only, skipping the embedding engine and the persistent embeddings.json (lighter footprint, no embed latency). An explicit mode=dense query still forces dense.",
        ),
    );
    search.insert(
        "glossary".into(),
        key_with_env(
            "string?",
            serde_json::json!(null),
            "Project glossary file (path relative to the project root, e.g. \"brains/glossar.md\") whose synonym lines expand ctx_search action=semantic queries in bm25, dense and hybrid mode, like a vault glossary page: `Urlaub = Ferien, Freitage`, table rows, or `Synonyme: …` under a heading. Read through the admitted project reader; a missing file or one outside the root expands nothing. At most 8 terms are added. The env value wins; set and empty turns it off.",
            "LEAN_CTX_GLOSSARY",
        ),
    );
    let title_boost = [cfg.search.title_boost_bm25, cfg.search.title_boost_dense];
    for ((key, env, doc), value) in TITLE_BOOST_KEYS.into_iter().zip(title_boost) {
        search.insert(
            key.into(),
            key_with_env("f64", serde_json::json!(value), doc, env),
        );
    }
    sections.insert("search".into(), SectionSchema {
            description: "Hybrid search weights for ctx_search action=semantic (BM25 + dense vector + SPLADE + graph proximity)".into(),
            keys: search,
        });

    let mut index = BTreeMap::new();
    index.insert(
        "respect_gitignore".into(),
        key(
            "bool",
            serde_json::json!(cfg.index.respect_gitignore),
            "Honor .gitignore / global gitignore / .git/info/exclude during index walks. false indexes ignored files too (the vendor-directory guard still applies). CLI override: --no-gitignore / --respect-gitignore.",
        ),
    );
    index.insert(
        "exclude".into(),
        key(
            "string[]",
            serde_json::json!(cfg.index.exclude),
            "Globs dropped from the index corpus (root-relative, forward slashes), e.g. [\"**/*.csv\", \"fixtures/**\"]. Wins over include. CLI --exclude appends per run. Excluded files produce no chunks, graph nodes, or embeddings.",
        ),
    );
    index.insert(
        "include".into(),
        key(
            "string[]",
            serde_json::json!(cfg.index.include),
            "When non-empty, ONLY matching files enter the index corpus, e.g. [\"**/*.rs\", \"**/*.ts\"]. Empty = no restriction. CLI --include replaces this set per run.",
        ),
    );
    sections.insert(
        "index".into(),
        SectionSchema {
            description:
                "Index-time file filters: declare the retrieval corpus explicitly (BM25 + graph + semantic + watch share one filter layer, #735)"
                    .into(),
            keys: index,
        },
    );

    let mut solution = BTreeMap::new();
    solution.insert(
        "enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.enabled),
            "Enable solution-efficiency guidance",
        ),
    );
    solution.insert(
        "intensity".into(),
        key_enum(
            &["off", "minimal", "balanced", "aggressive"],
            cfg.solution.intensity.label(),
            "How strongly solution-efficiency guidance is applied",
        ),
    );
    solution.insert(
        "inject_in_instructions".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.inject_in_instructions),
            "Inject solution-efficiency guidance into MCP instructions and rules files (off by default: per-turn coding advice, not routing)",
        ),
    );
    solution.insert(
        "inject_in_compose".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.inject_in_compose),
            "Inject solution-efficiency guidance into composed context",
        ),
    );
    solution.insert(
        "inject_in_subagents".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.inject_in_subagents),
            "Inject solution-efficiency guidance into subagent prompts",
        ),
    );
    solution.insert(
        "track_decisions".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.track_decisions),
            "Track solution decisions for efficiency guidance",
        ),
    );
    solution.insert(
        "track_loc".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.track_loc),
            "Track lines of code changed for solution-efficiency guidance",
        ),
    );
    solution.insert(
        "platform_hints".into(),
        key(
            "bool",
            serde_json::json!(cfg.solution.platform_hints),
            "Include platform-native solution hints",
        ),
    );
    sections.insert(
        "solution".into(),
        SectionSchema {
            description: "Solution Intelligence guidance and decision tracking".into(),
            keys: solution,
        },
    );

    let mut provenance = BTreeMap::new();
    provenance.insert(
        "enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.provenance.enabled),
            "Enable edit provenance capture",
        ),
    );
    provenance.insert(
        "retention_days".into(),
        key(
            "u64",
            serde_json::json!(cfg.provenance.retention_days),
            "Days to retain edit provenance records (0 = no age limit); a policy audit_retention_days that is longer wins",
        ),
    );
    provenance.insert(
        "capture_native_edits".into(),
        key(
            "bool",
            serde_json::json!(cfg.provenance.capture_native_edits),
            "Capture native editor changes in provenance",
        ),
    );
    provenance.insert(
        "capture_mcp_edits".into(),
        key(
            "bool",
            serde_json::json!(cfg.provenance.capture_mcp_edits),
            "Capture MCP edit tool changes in provenance",
        ),
    );
    provenance.insert(
        "checkpoint_on_commit".into(),
        key(
            "bool",
            serde_json::json!(cfg.provenance.checkpoint_on_commit),
            "Create provenance checkpoints when commits are made",
        ),
    );
    sections.insert(
        "provenance".into(),
        SectionSchema {
            description: "Edit provenance capture and retention".into(),
            keys: provenance,
        },
    );
    let mut cross_agent = BTreeMap::new();
    cross_agent.insert(
        "cross_agent_sync".into(),
        key(
            "bool",
            serde_json::json!(cfg.cross_agent.cross_agent_sync),
            "Share knowledge facts across agent sessions",
        ),
    );
    cross_agent.insert(
        "auto_extract".into(),
        key(
            "bool",
            serde_json::json!(cfg.cross_agent.auto_extract),
            "Auto-extract decisions from completed sessions",
        ),
    );
    cross_agent.insert(
        "semantic_search".into(),
        key(
            "bool",
            serde_json::json!(cfg.cross_agent.semantic_search),
            "Enable embedding-based knowledge retrieval (requires model download)",
        ),
    );
    cross_agent.insert(
        "embedding_model".into(),
        key(
            "string",
            serde_json::json!(cfg.cross_agent.embedding_model),
            "On-device embedding model for semantic retrieval",
        ),
    );
    cross_agent.insert(
        "max_facts_per_session".into(),
        key(
            "usize",
            serde_json::json!(cfg.cross_agent.max_facts_per_session),
            "Maximum knowledge facts extracted per session",
        ),
    );
    sections.insert(
        "cross_agent".into(),
        SectionSchema {
            description: "Cross-agent memory sharing and semantic retrieval (LeanCTX adaptation)"
                .into(),
            keys: cross_agent,
        },
    );

    let mut skillify = BTreeMap::new();
    skillify.insert(
        "enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.skillify.enabled),
            "Master switch for the skillify miner (codify recurring session patterns into .cursor/rules). Only acts when explicitly invoked.",
        ),
    );
    skillify.insert(
        "scope".into(),
        key_enum(
            &["project", "global"],
            "project",
            "Where generated rules are written: project (<repo>/.cursor/rules, git-committable) or global (~/.cursor/rules).",
        ),
    );
    skillify.insert(
        "min_confidence".into(),
        key(
            "f32",
            serde_json::json!(cfg.skillify.min_confidence),
            "Minimum confidence for a single curated knowledge fact to be codified without repetition (0.0..=1.0).",
        ),
    );
    skillify.insert(
        "min_recurrence".into(),
        key(
            "u32",
            serde_json::json!(cfg.skillify.min_recurrence),
            "Minimum reinforcements (confirmations / repeated mentions) before a sub-threshold-confidence pattern is codified.",
        ),
    );
    sections.insert(
        "skillify".into(),
        SectionSchema {
            description:
                "Skillify miner: distill recurring session diary + knowledge patterns into rules"
                    .into(),
            keys: skillify,
        },
    );

    let mut summaries = BTreeMap::new();
    summaries.insert(
        "enabled".into(),
        key(
            "bool",
            serde_json::json!(cfg.summaries.enabled),
            "Record periodic, semantically-recallable AI session summaries (what was done, files, decisions).",
        ),
    );
    summaries.insert(
        "every_n_turns".into(),
        key(
            "u32",
            serde_json::json!(cfg.summaries.every_n_turns),
            "Tool calls between automatic session summaries (gated by the auto-checkpoint cadence).",
        ),
    );
    summaries.insert(
        "max_kept".into(),
        key(
            "u32",
            serde_json::json!(cfg.summaries.max_kept),
            "Maximum session summaries kept per project (oldest pruned first).",
        ),
    );
    sections.insert(
        "summaries".into(),
        SectionSchema {
            description: "AI session summaries: periodic, semantically-recallable session digests"
                .into(),
            keys: summaries,
        },
    );

    let mut embedding = BTreeMap::new();
    embedding.insert(
            "model".into(),
            key_with_env(
                "string",
                serde_json::json!("minilm"),
                "Local embedding model for ctx_search action=semantic. Unset: minilm where ONNX Runtime is installed, potion-code otherwise. One of: minilm (all-MiniLM-L6-v2, 384d), potion-code (potion-code-16M, 256d static model2vec, pure Rust — no ONNX Runtime, indexes thousands of chunks per second), nomic (768d) — or any HuggingFace repo with an ONNX export via hf:org/repo[@revision] (e.g. hf:jinaai/jina-embeddings-v2-base-code for code). Switching models re-indexes once on the next search.",
                "LEAN_CTX_EMBEDDING_MODEL",
            ),
        );
    embedding.insert(
        "dimensions".into(),
        key(
            "integer",
            serde_json::json!(null),
            "Declared embedding width for hf: custom models (fallback only — the real width is probed from the ONNX graph at load time). Built-in models ignore this key.",
        ),
    );
    embedding.insert(
        "auto_download".into(),
        key_with_env(
            "bool",
            serde_json::json!(null),
            "Download the embedding model in the background on first semantic need (default: allowed). Set false for air-gapped machines; semantic features then stay off until a model is provided manually.",
            "LEAN_CTX_EMBEDDINGS_AUTO_DOWNLOAD",
        ),
    );
    embedding.insert(
        "deterministic".into(),
        key_with_env(
            "bool",
            serde_json::json!(null),
            "Pin embedding inference to a single CPU thread with no GPU provider so vectors are bit-identical across machines (default: off, multi-threaded GPU-capable path). Extractive prose ranking is already deterministic via score quantization; enable this only for cross-machine reproducibility, at a throughput cost.",
            "LEAN_CTX_EMBEDDING_DETERMINISTIC",
        ),
    );
    sections.insert(
        "embedding".into(),
        SectionSchema {
            description:
                "Semantic-embedding engine settings (model selection for ctx_search action=semantic)"
                    .into(),
            keys: embedding,
        },
    );
}
