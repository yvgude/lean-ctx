# Appendix — Configuration Keys (generated)

<!-- GENERATED FILE — do not edit by hand. Run: `cargo run --example gen_docs --features dev-tools` -->

Source of truth: `rust/src/core/config/schema/mod.rs`.

lean-ctx reads `~/.lean-ctx/config.toml` (and a project `.lean-ctx.toml` overlay). Below is every recognized key with its type, default, and environment-variable override where one exists.

## Top-level keys

Top-level configuration keys

- `a2a_accept_untrusted_signers` (bool, default `false`) — Accept A2A handoff bundles and context packages (/v1/a2a/handoff, /a2a/deliver) signed by a key that is not pinned in trusted-signers.toml. Off by default: such signatures prove integrity, not who sent them, so they are rejected with 403 untrusted_signer. Global-only
- `agent_token_budget` (usize, default `0`) — Default per-agent token budget. 0 = unlimited
- `allow_ide_config_dirs` (bool, default `null` — env `LEAN_CTX_ALLOW_IDE_DIRS`) — Allow jailed ctx_* tools to read home-level IDE config dirs (registry-derived; covers all editors). Off by default — exposes other agents' sessions/credentials
- `allow_paths` (string[], default `[]` — env `LEAN_CTX_ALLOW_PATH`) — Additional paths allowed by PathJail (absolute)
- `allow_symlink_roots` (string[], default `[]` — env `LEAN_CTX_ALLOW_SYMLINK_ROOTS`) — Trusted roots OUTSIDE $HOME lean-ctx may follow when an agent config is symlinked there (#596). Empty = strict $HOME-only
- `annotation_threshold_pct` (u8, default `5`) — Minimum savings in percent for a savings annotation in a tool response; below it the annotation is left out because it would cost more than it says
- `auto_capture` (bool, default `false`) — Automatic knowledge capture from tool findings
- `auto_mode_learning` (bool, default `false` — env `LEAN_CTX_AUTO_MODE_LEARNING`) — No effect (kept so existing configs load): the learned `auto` signals are retired, so `auto` is always the deterministic capability-guard and size/task cascade. Per-path bounce memory still applies. LEAN_CTX_AUTO_MODE_LEARNING is ignored as well
- `behavior_nudges` (String, default `auto`) — In-band behavior hints (heavy full/raw reads, search→read→search chains): auto (default, one hint per pattern per session) or off. Detections are always counted for `tools health`.
- `bm25_max_cache_mb` (u64, default `128` — env `LEAN_CTX_BM25_MAX_CACHE_MB`) — Maximum BM25 cache file size in MB
- `bm25_max_files` (u64, default `5000`) — Maximum files in the BM25 corpus (the semantic index chunks the same corpus). 0 = unlimited
- `buddy_enabled` (bool, default `true`) — Enable the experimental local buddy helper. It does not enable a public multi-agent product or MCP surface.
- `bypass_hints` (enum: on | off | aggressive, default `on` — env `LEAN_CTX_BYPASS_HINTS`) — Bypass-hint mode: when agents use native Read/Grep instead of lean-ctx tools, a hint is appended to the next tool response. on (default), off, aggressive (hint on every call, no cooldown). Override via LEAN_CTX_BYPASS_HINTS
- `cache_max_tokens` (usize, default `0` — env `LEAN_CTX_CACHE_MAX_TOKENS`) — Token budget for the in-memory ctx_read cache (0 = built-in default 2M). When exceeded, least-valuable entries are evicted immediately via RRF (recency x frequency x size) so reads never block; eviction is not deferred to the staleness TTL
- `cache_policy` (enum(aggressive|safe|off), default `aggressive` — env `LEAN_CTX_CACHE_POLICY`) — Cache policy for ctx_read: aggressive (13-tok stubs), safe (map on hit), off (always disk)
- `checkpoint_interval` (u32, default `15`) — Session checkpoint interval in minutes
- `compression_aggressiveness` (f64, default `null` — env `LEAN_CTX_AGGRESSIVENESS`) — Global compression intensity 0.0 (lossless) – 1.0 (max), mapped onto read modes/entropy/IB. Empty = per-mode defaults
- `compression_annotation` (enum: quantized | full | none, default `quantized` — env `LEAN_CTX_COMPRESSION_ANNOTATION`) — Style of the savings annotation: quantized (default) rounds to 10 % steps, full shows the exact percentage, none leaves annotations out
- `compression_level` (enum: off | lite | standard | max, default `lite` — env `LEAN_CTX_COMPRESSION`) — Unified output-style level for the model's prose (not tool-output compression). lite=plain concise (default), standard/max=denser symbolic 'power modes'
- `config_profile` (string, default `""` — env `LEAN_CTX_CONFIG_PROFILE`) — Named configuration overlay to merge from [profiles.<name>]
- `content_defined_chunking` (bool, default `false`) — Enable Rabin-Karp chunking for cache-optimal output ordering
- `crush_verbatim_json` (bool, default `false` — env `LEAN_CTX_CRUSH_VERBATIM_JSON`) — Opt-in: losslessly crush array-heavy JSON from verbatim data commands (gh api, jq, kubectl get -o json, curl). Off by default keeps them verbatim. Reshapes only when it at least halves the payload; fully reconstructible
- `custom_aliases` (array, default `[]`) — Custom command aliases (array of {command, alias} entries)
- `daemon_max_rss_mb` (u64, default `2048` — env `LEAN_CTX_DAEMON_MAX_RSS_MB`) — Process RSS target (MB) of the background daemon; the guardian evicts above the lower of this and max_ram_percent (default 2048, 0 = percent only)
- `dashboard_auth` (bool, default `true`) — Require Bearer-token auth for the dashboard (default true). Set false for no-auth mode protected by Sec-Fetch-Site/Origin/Host checks. Override per-run with --no-auth or LEAN_CTX_DASHBOARD_AUTH
- `debug_log` (bool, default `false` — env `LEAN_CTX_DEBUG_LOG`) — Opt-in (default off): write a human-readable debug log of intercepted MCP tool calls and hook routing decisions (lean-ctx vs native, with the reason) to <state_dir>/logs/debug.log. View with `lean-ctx debug-log`
- `default_tool_categories` (string[], default `[]`) — Tool categories active by default. `core` is the default; `session` enables experimental local collaboration tools only when explicitly listed. Override via LCTX_DEFAULT_CATEGORIES
- `delta_explicit` (boolean, default `false`) — Legacy delta preference (opt-in); concrete per-call full/lines requests remain fresh and exact. Use mode=auto or mode=diff for reduced re-reads. Override via LCTX_DELTA_EXPLICIT=1
- `disabled_tools` (string[], default `[]`) — Tools to exclude from the MCP tool list
- `enable_wakeup_ctx` (bool, default `true`) — Append wakeup briefing (facts, session summary) to the session-start overview. Set false to reduce context bloat.
- `excluded_commands` (string[], default `[]`) — Commands to exclude from shell hook interception
- `execute_allowed_languages` (array, default `[]`) — Languages ctx_execute runs without asking (python, javascript, ...). Written when you answer its approval prompt with always allow; shell code follows the shell allowlist instead. Global only
- `extra_ignore_patterns` (string[], default `[]`) — Extra glob patterns to ignore in graph/overview/preload
- `extra_roots` (string[], default `[]` — env `LEAN_CTX_EXTRA_ROOTS`) — Extra project roots for multi-root workspaces (auto-added to PathJail allow-list)
- `graph_index_max_files` (u64, default `15000`) — Maximum files in graph index (default 15000). 0 = unlimited. Lower it to cap constrained systems
- `hook_binary` (string?, default `null` — env `LEAN_CTX_HOOK_BINARY`) — Verbatim binary path/expression for generated agent-hook commands (e.g. $HOME/.local/bin/lean-ctx) — for settings files synced across machines with different usernames. Shell-expanded by the hook host at run time; doctor accepts it as current. Empty = automatic absolute-path resolution
- `hook_mode` (enum: auto | hybrid | replace | mcp, default `auto` — env `LEAN_CTX_HOOK_MODE`) — How lean-ctx integrates with agents. auto (default): Hybrid for every hook-capable agent — native calls are not refused, known commands are rewritten through lean-ctx; Claude Code's tool list leaves out native Grep/Glob (no refusals, searches stay compressed). hybrid: the same, with Grep/Glob back in Claude Code. replace: deny native Grep/Glob (and non-rewritable shell where the host supports it) so ctx_* MCP tools are the only path; also set by `lean-ctx harden --hard`. mcp: MCP server only, no hooks
- `journal_enabled` (bool, default `false`) — Write human-readable activity journal to ~/.lean-ctx/journal.md
- `max_disk_mb` (u64, default `0` — env `LEAN_CTX_MAX_DISK_MB`) — Simplified disk budget in MB (0 = disabled). Distributes: archive ~25%, BM25 ~10%
- `max_index_threads` (usize, default `0` — env `LEANCTX_INDEX_THREADS`) — Cap rayon threads for the CPU-heavy index build (0 = all cores). Bounds per-instance CPU so concurrent sessions don't saturate the host on startup
- `max_ram_percent` (u8, default `5` — env `LEAN_CTX_MAX_RAM_PERCENT`) — Soft process-RSS target as % of system RAM (1-50, default 5); eviction/throttling policy, not an OS hard cap
- `max_staleness_days` (u32, default `0` — env `LEAN_CTX_MAX_STALENESS_DAYS`) — Auto-purge data older than N days (0 = disabled). Flows into archive.max_age_hours
- `mcp_idle_exit_minutes` (u64, default `0` — env `LEAN_CTX_MCP_IDLE_EXIT_MINUTES`) — Exit a stdio MCP server after this many minutes without a tool call (0 = never, default). Hosts that do not restart servers (Codex) lose lean-ctx in a resumed thread
- `mcp_import_allow_unverified` (bool, default `false`) — Let MCP tools (ctx_handoff import, ctx_pack import) import bundles and packages that are unsigned or signed by a key not pinned in trusted-signers.toml. A tool argument cannot grant this (prompt injection); CLI imports keep --allow-unsigned. Global-only
- `mcp_max_rss_mb` (u64, default `512` — env `LEAN_CTX_MCP_MAX_RSS_MB`) — Per-process RSS target (MB) of each stdio MCP server; the guardian evicts above the lower of this and max_ram_percent (default 512, 0 = percent only)
- `memory_cleanup` (enum: aggressive | shared, default `shared` — env `LEAN_CTX_MEMORY_CLEANUP`) — Controls how aggressively memory is freed when idle. shared (default): cache kept for 1 hour. aggressive: cleared after 5 minutes idle, for low-memory devices
- `memory_profile` (enum: low | balanced | performance, default `performance` — env `LEAN_CTX_MEMORY_PROFILE`) — Controls RAM vs feature trade-off (performance = max quality)
- `minimal_overhead` (bool, default `true` — env `LEAN_CTX_MINIMAL`) — Skip session/knowledge/gotcha blocks in MCP instructions
- `no_degrade` (boolean, default `false`) — Disable all automatic read-mode degradation. Override via LCTX_NO_DEGRADE=1
- `output_density` (enum: normal | terse | ultra, default `normal` — env `LEAN_CTX_OUTPUT_DENSITY`) — Controls how dense/compact MCP tool output is formatted
- `passthrough_urls` (string[], default `[]`) — URLs to pass through without proxy interception
- `path_jail` (bool?, default `null`) — Filesystem path jail. null/true = enforced (what it admits is set by path_jail_scope). false = the blanket "any path" opt-out — every tool path is allowed (for containers/sandboxes where the boundary is external). Compression and secret redaction are unaffected. Flip both planes at once with `lean-ctx yolo` / `lean-ctx secure`
- `path_jail_scope` (string?, default `null` — env `LEAN_CTX_PATH_JAIL_SCOPE`) — What the enforced path jail admits. null/"projects" (default since 3.12.1) = every project below ~ is readable (a path counts when a folder between it and ~ holds .git, Cargo.toml, package.json, …; loose personal files do not); writes stay in the session's project + allow entries. "home" (the default of 3.11.3–3.12.0, reported as a jail relaxation) = everything below your home directory, read and write, except protected zones: top-level dot entries (~/.ssh, ~/.aws, ~/.config, other agents' dirs), ~/Library, ~/AppData, ~/snap. "project" = only the active project + allow_paths/extra_roots/read_only_roots. Open one more dir with `lean-ctx allow-path <dir>`. Falls back to "project" for an implausible $HOME. Global-only
- `permission_inheritance` (enum: off | on, default `on` — env `LEAN_CTX_PERMISSION_INHERITANCE`) — Mirror the host IDE's permission rules onto lean-ctx tools (v1: OpenCode). When on, ctx_shell honors your bash/rm * rules instead of bypassing them
- `persona` (string, default `coding` — env `LEAN_CTX_PERSONA`) — Active context persona (persona-spec-v1): selects the domain bundle — tool surface, read-mode/compressor/chunker defaults, intent taxonomy, sensitivity floor. Built-ins: coding (default), research, lead-gen, support, data-analysis; or a custom <name>.toml from the personas dir. Override via LEAN_CTX_PERSONA
- `prefer_native_editor` (bool, default `false`) — Disable lean-ctx edit tools (ctx_edit, ctx_patch) so the host's native editor handles edits (#454)
- `preserve_compact_formats` (string[], default `["toon"]`) — Already-compact output formats preserved verbatim instead of recompressed (e.g. ["toon"]). Set to [] to disable
- `profile` (string, default `""`) — Persistent profile name. Checked after LEAN_CTX_PROFILE env var. Set via: lean-ctx config set profile passthrough
- `profiles` (table, default `{}`) — Named partial configuration overlays; nested tables merge recursively over base settings
- `progressive_disclosure` (bool, default `true` — env `LEAN_CTX_PROGRESSIVE_DISCLOSURE`) — First reads of large files return a compact overview (signatures or map) instead of the full content; explicit mode= or lines= always bypass it
- `progressive_signatures_max` (u32, default `500`) — Progressive reads: a file longer than progressive_threshold_lines and up to this many lines is shown as signatures; a longer file is shown as a map
- `progressive_threshold_lines` (u32, default `100`) — With progressive_disclosure, files with fewer lines than this are always delivered in full
- `project_root` (string?, default `null` — env `LEAN_CTX_PROJECT_ROOT`) — Explicit project root directory. Prevents accidental home-directory scans
- `prompt_reinject` (enum: auto | on | off, default `auto` — env `LEAN_CTX_PROMPT_REINJECT`) — Per-turn tool-routing reinjection (#1288): the UserPromptSubmit hook emits a one-line additionalContext reminder of the ctx_* routing, so it post-dates session-level harness instructions preferring native Bash. auto (default): off — the rules channel already carries the routing once (A3); on: every turn. Costs ~45 tokens per turn when active
- `proxy_allowed_hosts` (string[], default `[]`) — Host names or IPs (without port) the proxy accepts in the Host header when it listens on a non-loopback address; guards against DNS rebinding. Loopback names are always allowed. Empty with a non-loopback bind: only loopback Host headers pass
- `proxy_enabled` (bool?, default `null`) — Enable/disable the proxy layer. null = auto-detect, true = force on, false = force off
- `proxy_loopback_open` (bool, default `false`) — Skip ALL proxy authentication on loopback binds. MCP/HTTP clients work without tokens. Ignored on non-loopback (gateway mode)
- `proxy_port` (u16?, default `null`) — Custom proxy port (default: 4444). Useful for multi-user systems. Env: LEAN_CTX_PROXY_PORT
- `proxy_require_token` (bool, default `false`) — Require lean-ctx Bearer token authentication and disable provider API key fallback
- `proxy_timeout_ms` (u64?, default `null`) — Proxy reachability timeout in ms (default: 200). Override via LEAN_CTX_PROXY_TIMEOUT_MS
- `read_dedup` (enum: auto | on | off, default `auto` — env `LEAN_CTX_READ_DEDUP`) — Controls the PostToolUse native-Read re-read dedup. auto (default): replace only re-reads of unchanged files with the compact stub, and only on guard hosts (Claude Code / CodeBuddy) where the PreToolUse redirect is off — first reads stay byte-identical and the read-before-write guard is untouched. on: dedup wherever the hook fires. off: never replace a Read result
- `read_only_roots` (string[], default `[]` — env `LEAN_CTX_READ_ONLY_ROOTS`) — Read-only sibling roots: reads allowed, writes always denied (edit/refactor/export)
- `read_redirect` (enum: auto | on | off, default `auto` — env `LEAN_CTX_READ_REDIRECT`) — Controls the native-Read → ctx_read redirect hook. auto (default): redirect everywhere except hosts with a native read-before-write guard (Claude Code / CodeBuddy), where rewriting Read to a temp copy breaks native Write/Edit (#637). on: always redirect. off: never redirect native Read (ctx_read MCP tool + Grep/Glob redirect stay active)
- `recovery_hints` (enum: off | minimal | full, default `minimal`) — Verbosity of the reactive recovery footer on compressed output (path-first, MCP-optional)
- `redirect_exclude` (string[], default `[]`) — File globs lean-ctx delivers verbatim: native reads skip the hook redirect and automatic ctx_read modes return them in full (e.g. ["docs/**", "*.json"]). LEAN_CTX_HOOK_EXCLUDE (comma-separated) takes precedence.
- `reference_results` (bool, default `false` — env `LEAN_CTX_REFERENCE_RESULTS`) — Store large tool outputs as references instead of inline content
- `response_verbosity` (enum: full | headers_only, default `full` — env `LEAN_CTX_RESPONSE_VERBOSITY`) — Controls how verbose tool responses are. full (default): the whole tool output. headers_only: one header line per tool call instead of the output. Legacy values from older docs still load: normal and compact read as full, minimal as headers_only
- `rules_injection` (enum: shared | dedicated | off, default `shared`) — How rules load for CLAUDE.md/AGENTS.md/GEMINI.md agents: shared block, dedicated (no shared-file edits; SessionStart hook / instructions[] / context.fileName), or off (write no rules file — for hosts that supply their own steering or phase-isolated/non-caching harnesses). Override via LEAN_CTX_RULES_INJECTION
- `rules_scope` (enum: both | global | project, default `both`) — Where agent rule files are installed. Override via LEAN_CTX_RULES_SCOPE
- `sandbox_level` (u8, default `0` — env `LEAN_CTX_SANDBOX_LEVEL`) — Sandbox strictness level (0=default, 1=strict, 2=paranoid)
- `savings_footer` (enum: auto | always | never, default `never` — env `LEAN_CTX_SAVINGS_FOOTER`) — Controls visibility of token savings footers: never (default), always (show on every response), auto (context-dependent). Also: LEAN_CTX_SHOW_SAVINGS=1|0
- `semantic_mode` (enum: off | auto | eager, default `auto` — env `LEAN_CTX_SEMANTIC_MODE`) — Semantic code intelligence: off, auto (use only running language servers / a live IDE), eager (may start language servers; trusted workspaces only)
- `session_retention_days` (u32, default `7` — env `LEAN_CTX_SESSION_RETENTION_DAYS`) — Retention window for explicit session cleanup; independent from archive retention and preserves the newest session per project
- `shadow_mode` (bool, default `true` — env `LEAN_CTX_SHADOW_MODE`) — Default on: lean-ctx steers agents to ctx_* MCP tools, and an explicit hook_mode = "replace" may deny native tools. shadow_mode = false caps every agent at Hybrid — native tools are never denied.
- `shell_activation` (enum: always | agents-only | off, default `agents-only` — env `LEAN_CTX_SHELL_ACTIVATION`) — Controls when the shell hook auto-activates aliases (agents-only since #699: transparent in plain human terminals)
- `shell_allow_inline_scripts` (bool, default `false` — env `LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS`) — Allow inline code such as python3 -c or node -e in ctx_shell. Off by default because inline code leaves no file to audit
- `shell_allow_writes` (bool, default `false` — env `LEAN_CTX_SHELL_ALLOW_WRITES`) — Allow ctx_shell file-write redirects (>, >>, tee, heredoc-to-file, curl -o, wget default mode). Default false — prefer the native Write/Edit tool. The real command gating (allowlist, dangerous-pattern, interpreter-eval) still applies
- `shell_allowlist` (array, default `null` — env `LEAN_CTX_SHELL_ALLOWLIST`) — Shell command allowlist: only listed binaries are permitted. Unset = the built-in list of common dev tools. Setting it replaces the whole built-in list; use shell_allowlist_extra to add commands. An empty list disables the allowlist
- `shell_allowlist_extra` (array, default `[]`) — Commands merged on top of shell_allowlist without replacing the defaults. Managed via `lean-ctx allow <cmd>`
- `shell_allowlist_subcommand_scoping` (bool, default `true`) — Scope a multi-word shell_allowlist entry to the exact subcommand/prefix it names (GH #1419). Default true; set false to fall back to base-binary-only matching.
- `shell_approval` (enum: ask | off, default `ask` — env `LEAN_CTX_SHELL_APPROVAL`) — Whether ctx_shell may ask you to approve a command the shell allowlist does not name. ask (default): when the MCP client supports elicitation, a command refused only for unlisted programs is put to you (allow once, for this session, always, or deny); hard blocks (eval, inline interpreter code, dangerous flags) are never asked about. off: refuse without asking. Global only
- `shell_heavy_prefixes` (string[], default `[]`) — Extra command prefixes that get the long timeout for heavy commands, added to the built-in list. Example: ["python3 ", "./scripts/"]
- `shell_heavy_timeout_secs` (u64?, default `null` — env `LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS`) — Shell command timeout (seconds) for heavy commands (cargo build/test, make, docker build, git commit/push). null = built-in 10-minute ceiling
- `shell_hook_disabled` (bool, default `false` — env `LEAN_CTX_NO_HOOK`) — Disable shell hook injection
- `shell_hook_mode` (enum: auto | rewrite | deny, default `auto` — env `LEAN_CTX_SHELL_HOOK_MODE`) — How the PreToolUse shell hook treats native Bash/Shell calls (#1278). rewrite: rewrite known read/search/list commands, unknown commands pass through raw. deny: block native shell outright so every command goes through ctx_shell (fail-opens: lean-ctx disabled, MCP daemon dead, explicit shadow-only surface). auto (default): currently rewrite
- `shell_max_command_bytes` (u64?, default `null` — env `LEAN_CTX_SHELL_MAX_COMMAND_BYTES`) — Largest command ctx_shell accepts, in bytes. Raise it for long input heredocs (python3 - <<EOF). null or 0 = 8192. Values above 65536 (24576 on Windows) count as that maximum
- `shell_security` (string, default `enforce` — env `LEAN_CTX_SHELL_SECURITY`) — Shell command gating: enforce (default, secure), warn (log only, never block) or off (skip allowlist + hard blocks; compression stays active)
- `shell_strict_mode` (bool, default `false`) — Block $(), backticks, <() in shell arguments. Default false = warn only.
- `shell_timeout_secs` (u64?, default `null` — env `LEAN_CTX_SHELL_TIMEOUT_SECS`) — Shell command timeout (seconds) for normal commands. null = built-in 2-minute default. LEAN_CTX_SHELL_TIMEOUT_MS overrides both tiers (in ms)
- `skip_agent_aliases` (bool, default `false`) — Do not install agent CLI aliases (claude, codex, gemini) into shell rc files. Existing alias blocks are removed on next setup
- `slow_command_threshold_ms` (u64, default `5000`) — Commands taking longer than this (ms) are recorded in the slow log. Set to 0 to disable
- `structure_first` (bool, default `false` — env `LEAN_CTX_STRUCTURE_FIRST`) — Opt-in: bias `auto` toward structure-first reads (map) for medium code files on a cold read. Off by default — for phase-isolated harnesses with no warm-session cache payback. Override via LEAN_CTX_STRUCTURE_FIRST
- `symbol_map_auto` (bool, default `false`) — Opt-in: α-code identifier substitution in aggressive reads (>50-file projects). Off by default — abbreviated symbols hinder editing/refactoring
- `team_share_content` (bool, default `true`) — Team content sharing. false: no bus post, work-graph write, knowledge entry or artifact publication leaves for the hosted Team service; presence, leases and reads continue.
- `tee_mode` (enum: never | failures | highcompression | always, default `highcompression`) — Controls when shell output is tee'd to disk for later retrieval
- `terse_agent` (enum: off | lite | full | ultra, default `off` — env `LEAN_CTX_TERSE_AGENT`) — Controls agent output verbosity via instructions injection
- `theme` (string, default `default`) — Dashboard color theme
- `tool_profile` (enum: minimal | standard | power, default `""`) — Tool visibility profile: minimal (5 tools), standard (16), power (all). Override via LEAN_CTX_TOOL_PROFILE
- `tools_enabled` (string[], default `[]`) — Explicit list of enabled tool names. Used only when no tool_profile is pinned (tool_profile takes precedence); leave tool_profile unset to apply this list. The universal invoker ctx_call stays advertised so unlisted tools remain reachable — add it to disabled_tools (disabled_tools = ["ctx_call"]) to make this allowlist authoritative.
- `turn_fresh_limit` (usize, default `4096` — env `LEAN_CTX_TURN_FRESH_LIMIT`) — Maximum fresh tokens in one tool response (turn budget); larger output is compressed further. 0 = unlimited
- `turn_fresh_limit_verbatim` (usize, default `32768` — env `LEAN_CTX_TURN_FRESH_LIMIT_VERBATIM`) — Turn budget for a response the caller asked to be verbatim (ctx_read raw=true or mode="raw"). 0 = unlimited
- `ultra_compact` (bool, default `false`) — Legacy flag for maximum compression (use compression_level instead)
- `update_check_disabled` (bool, default `false` — env `LEAN_CTX_NO_UPDATE_CHECK`) — Disable the daily version check
- `write_allow_paths` (string[], default `[]`) — Extra absolute paths for ctx_shell redirects, tee output and downloads, beyond the scratch dirs. Capture into the session's project and allow_paths/extra_roots is always allowed; empty = OS temp directories only

## `[agents]`

Build handling for ctx_shell in multi-agent setups. All opt-in; by default lean-ctx neither queues, throttles nor relocates your builds

- `cargo_build_jobs` (usize, default `0`) — Opt-in: CARGO_BUILD_JOBS for builds run through ctx_shell. 0 (default) leaves cargo's own setting alone
- `serialize_build_commands` (bool, default `false`) — Opt-in: run only one cargo/npm build or test at a time across all lean-ctx sessions on this machine; ctx_shell waits for the slot. Off by default
- `shared_cargo_target` (bool, default `false`) — Opt-in: builds run through ctx_shell use one machine-wide CARGO_TARGET_DIR (<data dir>/build-cache/cargo-target) instead of ./target. Off by default — when on, a binary run from ./target is stale. An explicit CARGO_TARGET_DIR always wins

## `[archive]`

Settings for the zero-loss compression archive (large tool outputs saved to disk)

- `enabled` (bool, default `true`) — Enable zero-loss compression archive
- `ephemeral` (bool, default `true`) — Replace large results with summary+ref (ctx_expand to retrieve). Env: LEAN_CTX_EPHEMERAL
- `ephemeral_min_tokens` (usize, default `2000`) — Minimum output tokens before the ephemeral firewall replaces inline body with summary+ref. Env: LEAN_CTX_EPHEMERAL_MIN_TOKENS
- `inline_max_bytes` (usize, default `32768`) — Maximum ctx_shell(inline=true) output size in bytes before archive/firewall handling. Env: LEAN_CTX_INLINE_MAX_BYTES
- `max_age_hours` (u64, default `48`) — Maximum age of archived entries before cleanup
- `max_disk_mb` (u64, default `500`) — Maximum total disk usage for the archive
- `raw_commands` (Vec<String>, default `["sqlite3","psql","duckdb","jq"]`) — Programs whose ctx_shell output is a dataset (rows/JSON) and passes through verbatim at any size, never archived or elided. `gh` is included automatically when the command uses --json/--jq. Set to [] to disable
- `threshold_chars` (usize, default `800`) — Minimum output size (chars) to trigger archiving
- `verbatim_max_tokens` (usize, default `100000`) — Context-window cap for implicitly verbatim ctx_shell deliveries (dataset passthrough, inline=true): above this many tokens the delivery becomes a lossless head+tail digest + ctx_expand ref. Explicit raw/bypass is never capped; 0 disables. Env: LEAN_CTX_VERBATIM_MAX_TOKENS

## `[autonomy]`

Controls autonomous background behaviors (preload, dedup, consolidation)

- `auto_consolidate` (bool, default `true`) — Auto-consolidate knowledge periodically
- `cognition_loop_enabled` (bool, default `false` — env `LEAN_CTX_COGNITION_LOOP_ENABLED`) — No effect (kept so existing configs load): the cognition loop is retired; scheduled consolidation runs the memory lifecycle
- `cognition_loop_interval_secs` (u64, default `3600` — env `LEAN_CTX_COGNITION_LOOP_INTERVAL_SECS`) — No effect (kept so existing configs load): the cognition loop is retired
- `cognition_loop_max_steps` (u8, default `9` — env `LEAN_CTX_COGNITION_LOOP_MAX_STEPS`) — No effect (kept so existing configs load): the cognition loop is retired
- `cognition_synthesis_min_cluster` (usize, default `3` — env `LEAN_CTX_COGNITION_SYNTHESIS_MIN_CLUSTER`) — No effect (kept so existing configs load): observation synthesis is retired with the cognition loop
- `consolidate_cooldown_secs` (u64, default `120`) — Minimum seconds between consolidation runs
- `consolidate_every_calls` (u32, default `25`) — Consolidate knowledge every N tool calls
- `enabled` (bool, default `true`) — Enable autonomous background behaviors

## `[boundary_policy]`

Cross-project boundary and access control policies

- `cross_project_import` (bool, default `false`) — Allow importing knowledge from other projects
- `cross_project_search` (bool, default `false`) — Allow searching across project boundaries
- `universal_gotchas_enabled` (bool, default `true`) — Load universal (cross-project) gotchas

## `[cloud]`

LeanCTX: workspace knowledge, policies and the shared agent bus.

- `auto_capture` (bool, default `true`) — Run the capture gate on session learnings and share what passes (renamed from auto_draft).
- `bus` (string: auto | off, default `auto`) — Relay the agent bus through LeanCTX (auto) or keep it local (off).
- `enabled` (bool, default `null`) — Pause all LeanCTX traffic with false; unset means on while this computer is connected.
- `metrics_upload` (bool, default `true`) — Send hourly instance metrics to LeanCTX (counts only, including full re-fetches and unregulated program names; never content).
- `models_anthropic_agents` (bool, default `false`) — Let Anthropic-shaped agents reach the subscription models through shape-xlat routing aliases; false means OpenAI-shaped agents only. Owner question Q3 is open: true takes effect only once it is decided.
- `models_url` (string, default `null`) — Origin of the LeanCTX models gateway for the leanctx provider; unset means https://models.<cloud host>. Only the LeanCTX host or a direct subdomain of it is honoured.
- `presence_names` (bool, default `true`) — Show your team what your agents are working on: the status line each agent sets itself, with paths and secrets removed (only through a server that shows it to your team alone); false keeps presence to role, state and this machine's short name.
- `pull_interval_minutes` (integer, default `5`) — Minutes between LeanCTX sync passes (1-60; values outside are clamped).
- `queen_identity` (string: warn | enforce, default `warn` — env `LEAN_CTX_CLOUD_QUEEN_IDENTITY`) — A bus sender presenting as the app's coordinator session that is no registered coordinator session: warn (pass, log in bus/queen-warnings.json, mark for the receiver) or enforce (refuse); any other value counts as enforce. Enforce only once queen-sessions.json lists every coordinator session.
- `receipts_upload` (bool, default `true`) — Upload context receipts to LeanCTX.
- `root_key` (string, default `null`) — Root public key (base64 Ed25519) of a self-hosted LeanCTX server.
- `runtime_consent` (bool, default `false`) — You agreed to install the proprietary Intelligence runtime your plan licenses (set by `cloud connect` or `cloud runtime install`).
- `url` (string, default `https://cloud.leanctx.com`) — LeanCTX origin (https; a self-hosted LeanCTX server may use any https URL).
- `vault_labels` (bool, default `true`) — Send checkout folder names as vault labels.
- `worker.max_tasks_per_day` (integer, default `null`) — Worker mode: at most this many claimed tasks per day on this machine; only tightens the opt-in budget set on the web.
- `worker.max_tokens_per_day` (integer, default `null`) — Worker mode: stop claiming once the day's results reported this many tokens; only tightens the opt-in budget.
- `worker.max_usd_micros_per_day` (integer, default `null`) — Worker mode: stop claiming once the day's results reported this cost (USD millionths); only tightens the opt-in budget.

## `[context]`

Fixed-context budget accounting (#964)

- `budget_tokens` (usize, default `8000` — env `LEAN_CTX_CONTEXT_BUDGET_TOKENS`) — Fixed per-session context budget (tool schemas + MCP instructions + auto-loaded rules + wakeup briefing). `doctor overhead` warns past this; `doctor overhead --gate` exits non-zero for CI. 0 disables the warning
- `proactive_expansion` (bool, default `true`) — Inject relevant CCR archives into later tool responses
- `proactive_expansion_budget_tokens` (usize, default `2000`) — Maximum proactive archive tokens per tool response
- `proactive_expansion_max_age_secs` (u64, default `3600`) — Maximum age of CCR content eligible for proactive expansion
- `proactive_expansion_threshold` (f64, default `0.6`) — Minimum normalized BM25 score for proactive expansion

## `[context_gateway]`

Context Gateway admission: built-in detectors, on by default, global-only

- `allowed_destinations` (array, default `[]`) — Optional target allow-list using DestinationV1 fields; provider/locality are required, and configured account_ref/region must be bound by trusted route metadata
- `classification` (enum: off | warn | redact | block, default `warn`) — Action for explicit markings such as CONFIDENTIAL (redact = withhold)
- `destination_constraints` (array, default `[]`) — Hard final-egress placement constraints: local_only and organization_private; independent of content scanning
- `detector_timeout_ms` (u64, default `2000`) — Per-detector time budget; a detector that runs out reports timed_out, never clean
- `enabled` (bool, default `true` — env `LEAN_CTX_CONTEXT_GATEWAY`) — Run context admission on every governed source before caching or compression
- `hud` (enum: auto | in_band | status_line, default `auto`) — Where redaction counts appear: auto keeps them out of the model's context when the Claude Code status line shows lean-ctx
- `injection` (enum: off | warn | redact | block, default `warn`) — Action for prompt-injection heuristic (OWASP LLM01)
- `max_inspected_bytes` (usize, default `8388608`) — Bytes each detector inspects per object; beyond it coverage is partial (withheld in governed/sovereign mode)
- `mode` (enum: developer | governed | sovereign, default `developer`) — Governed and sovereign treat unclassified content as internal, never public
- `pii` (enum: off | warn | redact | block, default `redact`) — Action for checksum-validated PII: payment cards
- `secrets` (enum: off | warn | redact | block, default `redact`) — Action for credentials and keys (patterns from [secret_detection])

## `[cost]`

Model declaration for measured-vs-estimated cost reporting

- `default_model` (string?, default `null`) — Fallback pricing model for MCP-only IDEs whose real model lean-ctx cannot observe (Cursor, Copilot, Windsurf, …). Unset → blended heuristic. Per-IDE overrides live in [cost.models]
- `prices` (table?, default `[]`) — Operator price overrides per model, USD per million tokens: [cost.prices."<model>"] with input_per_m / output_per_m / cache_write_per_m / cache_read_per_m. For negotiated enterprise rates (committed-use discounts, Azure PTU, zero-rated internal models); overrides embedded and live catalog rows, only a provider-measured bill beats it

## `[cross_agent]`

Cross-agent memory sharing and semantic retrieval (LeanCTX adaptation)

- `auto_extract` (bool, default `true`) — Auto-extract decisions from completed sessions
- `cross_agent_sync` (bool, default `true`) — Share knowledge facts across agent sessions
- `embedding_model` (string, default `minilm-l6`) — On-device embedding model for semantic retrieval
- `max_facts_per_session` (usize, default `50`) — Maximum knowledge facts extracted per session
- `semantic_search` (bool, default `false`) — Enable embedding-based knowledge retrieval (requires model download)

## `[custom_aliases]`

Custom command aliases (array of {command, alias} entries). Note: field names are 'command' and 'alias' (not 'name')

- `alias` (string, default `""`) — The alias definition to execute
- `command` (string, default `""`) — The command pattern to match (e.g. 'deploy')

## `[decision_loop]`

MCP decision-loop runtime settings

- `enabled` (bool, default `true`) — Enable the MCP decision-loop runtime
- `max_filter_level` (u8, default `0`) — Maximum lossy post-dispatch triage level (0 disables output filtering)

## `[decisions]`

Decision layer (.leanctx/decisions/*.toml): pre-edit check mode

- `enforce` (string, default `hint`) — Pre-edit check of .leanctx/decisions: hint (report), refuse (strict: edit not written), off

## `[embedding]`

Semantic-embedding engine settings (model selection for ctx_search action=semantic)

- `auto_download` (bool, default `null` — env `LEAN_CTX_EMBEDDINGS_AUTO_DOWNLOAD`) — Download the embedding model in the background on first semantic need (default: allowed). Set false for air-gapped machines; semantic features then stay off until a model is provided manually.
- `deterministic` (bool, default `null` — env `LEAN_CTX_EMBEDDING_DETERMINISTIC`) — Pin embedding inference to a single CPU thread with no GPU provider so vectors are bit-identical across machines (default: off, multi-threaded GPU-capable path). Extractive prose ranking is already deterministic via score quantization; enable this only for cross-machine reproducibility, at a throughput cost.
- `dimensions` (integer, default `null`) — Declared embedding width for hf: custom models (fallback only — the real width is probed from the ONNX graph at load time). Built-in models ignore this key.
- `model` (string, default `minilm` — env `LEAN_CTX_EMBEDDING_MODEL`) — Local embedding model for ctx_search action=semantic. Unset: minilm where ONNX Runtime is installed, potion-code otherwise. One of: minilm (all-MiniLM-L6-v2, 384d), potion-code (potion-code-16M, 256d static model2vec, pure Rust — no ONNX Runtime, indexes thousands of chunks per second), nomic (768d) — or any HuggingFace repo with an ONNX export via hf:org/repo[@revision] (e.g. hf:jinaai/jina-embeddings-v2-base-code for code). Switching models re-indexes once on the next search.

## `[gateway]`

MCP Tool-Catalog Gateway: aggregate + query-route downstream MCP servers (#210). Global-only.

- `cache_ttl_secs` (integer, default `300`) — Aggregated-catalog cache lifetime in seconds
- `call_timeout_secs` (integer, default `30`) — Per-operation timeout for downstream connect/list/call (seconds)
- `enabled` (bool, default `false`) — Enable the MCP Tool-Catalog Gateway (no-op when false)
- `top_n` (integer, default `5`) — How many tools `ctx_tools find` returns per query (clamped 1..=50)

## `[gateway.servers]`

Downstream MCP servers (array of tables: `[[gateway.servers]]`)

- `args` (array, default `[]`) — Arguments for the spawned command (stdio transport)
- `command` (string, default `""`) — Executable to spawn (stdio transport)
- `enabled` (bool, default `true`) — Per-server switch (default true)
- `env` (table, default `{}`) — Extra environment variables for the child process (stdio transport)
- `headers` (table, default `{}`) — Extra request headers, e.g. Authorization (http transport)
- `name` (string, default `""`) — Stable server id; becomes the catalog namespace (`name::tool`)
- `secret_env` (table, default `{}`) — Secret environment variables mapped to memento references (stdio transport)
- `secret_headers` (table, default `{}`) — Secret HTTP headers mapped to memento references (http transport)
- `transport` (string, default `stdio`) — Transport: stdio (spawn command) or http (connect to url)
- `url` (string, default `""`) — Streamable-HTTP endpoint (http transport)

## `[gateway_server.mcp_servers]`

Research-only organization gateway registry (array of tables: `[[gateway_server.mcp_servers]]`). It is inactive in the public local Runtime and must be explicitly configured for development evaluation.

- `auth_env` (string, default `""`) — Env var holding the upstream credential the gateway injects as `Authorization: Bearer <env value>` (callers never see it)
- `enabled` (bool, default `true`) — Research-only per-server switch (default true once a development configuration explicitly adds this server)
- `id` (string, default `""`) — Registry id; becomes the governed route `/mcp/{id}` on the enterprise gateway server's port, not the local proxy (lowercase alnum/-/_)
- `url` (string, default `""`) — Upstream Streamable-HTTP endpoint (HTTPS; loopback HTTP ok; plain HTTP needs [proxy] allow_insecure_http_upstream)

## `[governor]`

Claude Code governor (`hook govern`): rule modes (env LEAN_CTX_GOVERNOR_* overrides) and per-host setup pins. The governor is the default Claude Code setup.

- `pinned` (table, default `{}`) — Setup mode chosen per host, e.g. claude = "hybrid". Written by `lean-ctx init --agent <host> --mode <mode>`; a pinned host is never switched to the governor by setup or an update
- `r1_bash` (enum: on | shadow | off, default `shadow` — env `LEAN_CTX_GOVERNOR_R1_BASH`) — Governor rule r1_bash: identical re-run of a viewer command. Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r1_read` (enum: on | shadow | off, default `on` — env `LEAN_CTX_GOVERNOR_R1_READ`) — Governor rule r1_read: identical re-read of an unchanged file. Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r2` (enum: on | shadow | off, default `shadow` — env `LEAN_CTX_GOVERNOR_R2`) — Governor rule r2: lossless repeat collapse of large Bash output. Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r3` (enum: on | shadow | off, default `shadow` — env `LEAN_CTX_GOVERNOR_R3`) — Governor rule r3: output already in context (never above shadow). Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r4` (enum: on | shadow | off, default `shadow` — env `LEAN_CTX_GOVERNOR_R4`) — Governor rule r4: template collapse of large Bash output. Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r5` (enum: on | shadow | off, default `on` — env `LEAN_CTX_GOVERNOR_R5`) — Governor rule r5: outline instead of a first whole read of a large code file (Read, `cat <file>`, Code Mode script reads). Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule
- `r6` (enum: on | shadow | off, default `shadow` — env `LEAN_CTX_GOVERNOR_R6`) — Governor rule r6: large Grep content result grouped by file (ripgrep --heading layout, lossless). Unset = built-in default; a governor install writes on (r3: shadow). LEAN_CTX_GOVERNOR caps every rule

## `[ide_paths]`

Per-IDE allowed paths. Keys are agent names (cursor, codex, opencode, antigravity, etc.), values are arrays of paths to index for that agent

_No sub-keys (presence of the section toggles the feature)._

## `[index]`

Index-time file filters: declare the retrieval corpus explicitly (BM25 + graph + semantic + watch share one filter layer, #735)

- `exclude` (string[], default `[]`) — Globs dropped from the index corpus (root-relative, forward slashes), e.g. ["**/*.csv", "fixtures/**"]. Wins over include. CLI --exclude appends per run. Excluded files produce no chunks, graph nodes, or embeddings.
- `include` (string[], default `[]`) — When non-empty, ONLY matching files enter the index corpus, e.g. ["**/*.rs", "**/*.ts"]. Empty = no restriction. CLI --include replaces this set per run.
- `respect_gitignore` (bool, default `true`) — Honor .gitignore / global gitignore / .git/info/exclude during index walks. false indexes ignored files too (the vendor-directory guard still applies). CLI override: --no-gitignore / --respect-gitignore.

## `[intelligence_runtime]`

Global-only optional runtime consent and independent staging pins; project overrides never apply

- `accept_proprietary` (bool, default `false`) — Explicit user acceptance of the separately licensed runtime
- `channel_root_key_hex` (string, default `""`) — Independently provisioned catalog root; never learned from a download
- `channel_signature_url` (string, default `""`) — Detached staging catalog signature URL
- `channel_url` (string, default `""`) — Explicit staging catalog URL; fetched only after consent
- `context_policy_apply` (bool, default `false`) — No effect (kept so existing configs load): read-strategy policies are no longer learned by a runtime; planning always uses the local modes
- `enabled` (bool, default `false`) — Opt in to the verified local runtime
- `license_configuration` (string, default `""`) — Explicit user-global path to private license configuration; saved after installed device provisioning
- `manifest_sha256` (string, default `""`) — Independently selected manifest digest
- `root` (string, default `""`) — Absolute private installation root
- `staging` (bool, default `false`) — Staging-only delivery; not production release approval
- `team_artifact_projects` (array, default `[]`) — Projects that read shared team artifacts: tables of root (absolute), organization_id, project_id and repository_id. Empty: no project uses an artifact
- `trust_key_hex` (string, default `""`) — Independently provisioned Ed25519 public key, lowercase hex

## `[llm]`

Retired, no effect: query expansion and observation synthesis, the only consumers of these settings, are gone (LeanCTX calls no model itself). The keys stay accepted so existing configs keep loading; earliest removal 3.15.0.

- `backend` (enum: ollama | openrouter | anthropic, default `ollama`) — No effect (kept so existing configs load): LeanCTX calls no model itself
- `base_url` (string, default `""`) — No effect (kept so existing configs load): LeanCTX calls no model itself
- `enabled` (bool, default `false`) — No effect (kept so existing configs load): LeanCTX calls no model itself
- `model` (string, default `qwen2.5-coder:1.5b`) — No effect (kept so existing configs load): LeanCTX calls no model itself
- `timeout_secs` (u64, default `10`) — No effect (kept so existing configs load): LeanCTX calls no model itself

## `[loop_detection]`

Loop detection settings for preventing repeated identical tool calls

- `blocked_threshold` (u32, default `0`) — Repetitions before blocking. 0 = disabled
- `normal_threshold` (u32, default `2`) — Repetitions before reducing output
- `reduced_threshold` (u32, default `4`) — Repetitions before further reducing output
- `search_group_limit` (u32, default `10`) — Maximum unique searches within a loop window
- `tool_total_limits` (table, default `{"ctx_read":100,"ctx_search":80,"ctx_shell":50}`) — Per-tool total call limits within a session. Keys are tool names, values are max calls
- `window_secs` (u64, default `300`) — Time window in seconds for loop detection

## `[lsp]`

LSP server binary overrides. Map language name to custom binary path

- `go` (string?, default `null`) — Custom path to gopls binary
- `python` (string?, default `null`) — Custom path to pylsp binary
- `rust` (string?, default `null`) — Custom path to rust-analyzer binary
- `typescript` (string?, default `null`) — Custom path to typescript-language-server binary

## `[memory.embeddings]`

Embeddings memory settings for semantic search

- `max_facts` (usize, default `2000`) — Maximum number of facts with a semantic-search vector (index budget; it never removes or archives a fact, the others stay recallable by text)

## `[memory.episodic]`

Retired (no effect): episode memory budgets, accepted so existing configs keep loading

- `max_actions_per_episode` (usize, default `50`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect
- `max_episodes` (usize, default `500`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect
- `summary_max_chars` (usize, default `200`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect

## `[memory.gotcha]`

Gotcha memory settings (project-specific warnings and pitfalls)

- `max_gotchas_per_project` (usize, default `100`) — Maximum gotchas kept per project (lowest confidence dropped first)

## `[memory.knowledge]`

Knowledge memory budgets (facts, patterns, gotchas)

- `contradiction_threshold` (f32, default `0.5`) — Confidence threshold for contradiction detection
- `max_facts` (usize, default `null`) — Deprecated and ignored since 3.12.1: knowledge has no fact limit. An existing value still loads; facts are archived only by quality (decay, near-duplicate merge, low confidence, staleness), never by count
- `max_history` (usize, default `100`) — Maximum history entries retained
- `max_patterns` (usize, default `50`) — Maximum number of patterns stored
- `recall_facts_limit` (usize, default `10`) — Maximum facts returned per recall query
- `relations_limit` (usize, default `40`) — Maximum number of relations returned
- `rooms_limit` (usize, default `25`) — Maximum number of rooms returned
- `timeline_limit` (usize, default `25`) — Maximum number of timeline entries returned

## `[memory.lifecycle]`

Knowledge lifecycle policy (decay, staleness, dedup)

- `archetype_aware_decay` (bool, default `false`) — Scale Ebbinghaus stability by fact archetype so structural evidence decays slower than inference (default false)
- `base_stability_days` (f32, default `90.0`) — Characteristic memory stability (days) for the Ebbinghaus curve
- `decay_rate` (f32, default `0.01`) — Rate at which knowledge confidence decays over time
- `forgetting_model` (string, default `ebbinghaus`) — Forgetting curve: ebbinghaus (default, exponential + spacing) or linear
- `low_confidence_threshold` (f32, default `0.3`) — Threshold below which facts are considered low-confidence
- `reclaim_enabled` (bool, default `true` — env `LEAN_CTX_LIFECYCLE_RECLAIM_ENABLED`) — Master switch for the proactive capacity reclaim (#995). false trims only the overflow (escape hatch, no headroom); eviction stays lossless either way
- `reclaim_headroom_pct` (f32, default `0.25` — env `LEAN_CTX_LIFECYCLE_RECLAIM_HEADROOM_PCT`) — Proactive headroom on a capacity reclaim: settle a full store at 1 - this fraction (0.25 = 75%) instead of churning at the cap. Lossless — the reclaimed tail is archived and restorable
- `similarity_threshold` (f32, default `0.85`) — Similarity threshold for deduplication
- `stale_days` (i64, default `30`) — Days after which unused facts are considered stale

## `[memory.procedural]`

Retired (no effect): procedure memory budgets, accepted so existing configs keep loading

- `max_procedures` (usize, default `100`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect
- `max_window_size` (usize, default `10`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect
- `min_repetitions` (usize, default `3`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect
- `min_sequence_len` (usize, default `2`) — Retired since 3.13.0 with the episode and procedure memory: accepted so existing configs keep loading, no effect

## `[model_context_windows]`

Per-model context-window overrides in tokens. Keys are model names (case-insensitive), values override every registry layer — use for models the bundled/local registry does not know yet. Bracketed window markers in the model name itself (e.g. `claude-opus-4-8[1m]`) are parsed automatically and need no entry here. Example: `[model_context_windows]\n"my-custom-model" = 500000`

_No sub-keys (presence of the section toggles the feature)._

## `[protection]`

User-controlled never-lossy zones (#1570 P4)

- `file_patterns` (list<string>, default `[]`) — Glob patterns for path-like tool arguments; a hit exempts the call's output from every lossy filter (same standard as raw=true)
- `tags` (bool, default `true`) — Honor inline <protect> spans: matching output bypasses lossy line filtering and history pruning

## `[provenance]`

Edit provenance capture and retention

- `capture_mcp_edits` (bool, default `true`) — Capture MCP edit tool changes in provenance
- `capture_native_edits` (bool, default `true`) — Capture native editor changes in provenance
- `checkpoint_on_commit` (bool, default `true`) — Create provenance checkpoints when commits are made
- `enabled` (bool, default `true`) — Enable edit provenance capture
- `retention_days` (u64, default `90`) — Days to retain edit provenance records (0 = no age limit); a policy audit_retention_days that is longer wins

## `[providers]`

External context providers (GitHub, GitLab, Jira, MCP bridges, etc.). Set tokens via env vars (GITHUB_TOKEN, GITLAB_TOKEN). MCP bridges connect external MCP servers as context sources.

- `auto_index` (bool, default `true`) — Auto-ingest provider results into BM25/embedding indexes
- `cache_ttl_secs` (u64, default `120`) — Default cache TTL for provider results (seconds)
- `enabled` (bool, default `true`) — Master switch for the provider subsystem (GitHub, GitLab, etc.)
- `github.api_url` (string, default `null`) — GitHub API base URL (for GitHub Enterprise)
- `github.enabled` (bool, default `true`) — Enable/disable GitHub provider
- `gitlab.api_url` (string, default `null`) — GitLab API base URL (for self-hosted instances)
- `gitlab.enabled` (bool, default `true`) — Enable/disable GitLab provider
- `mcp_bridges.<name>.args` (array, default `[]`) — Arguments for the MCP server command
- `mcp_bridges.<name>.auth_env` (string, default `null`) — Environment variable name containing auth token for MCP server
- `mcp_bridges.<name>.command` (string, default `null`) — Command to spawn a local MCP server (stdio transport)
- `mcp_bridges.<name>.url` (string, default `null`) — HTTP/SSE URL for a remote MCP server

## `[proxy]`

Proxy upstream configuration for API routing

- `allow_custom_upstream` (bool, default `false` — env `LEAN_CTX_ALLOW_CUSTOM_UPSTREAM`) — Allow a custom (non-allowlisted) HTTPS upstream host, e.g. a corporate gateway in front of the provider API. Opt-in; default false. Unlike the env var, this config flag reaches the managed (service-spawned) proxy started by `proxy enable`/`restart` (#590)
- `allow_insecure_http_upstream` (bool, default `false` — env `LEAN_CTX_ALLOW_INSECURE_HTTP_UPSTREAM`) — Allow a non-loopback plaintext http:// upstream (trusted local network only, e.g. http://host.docker.internal:2455 in front of codex-lb). Opt-in; default false
- `anthropic_upstream` (string?, default `null`) — Custom upstream URL for Anthropic API proxy
- `cache_align_relocate` (bool, default `true` — env `LEAN_CTX_PROXY_CACHE_ALIGN_RELOCATE`) — Opt-in active cache-aligner relocate (#974). When on, the proxy rewrites an unanchored Anthropic system prompt into a stable block (volatile values - ISO dates/datetimes, UUIDs, git SHAs - replaced by constant placeholders) carrying the cache_control breakpoint, plus an uncached trailing block that re-states the relocated values. The cacheable prefix then stays byte-stable turn-to-turn and finally caches; only the small tail is reprocessed. Anthropic-only, Treatment-arm, gated on a client that anchored nothing and on Anthropic's minimum cacheable size. Deterministic (#498) and idempotent. The cache_aligner telemetry is the precursor that quantifies the saving. Default false
- `cache_aligner` (bool, default `true` — env `LEAN_CTX_PROXY_CACHE_ALIGNER`) — Cache-aligner volatile-field telemetry (#940), on by default. The proxy scans each unanchored Anthropic system prompt for volatile, cache-busting fields (ISO dates/datetimes, UUIDs, git SHAs) and reports how many it found on /status cache_safety (volatile_system_requests, volatile_fields_detected) - purely to quantify how much prompt-cache the client leaks. Measurement only: the request body is never mutated, so it is strictly cache-safe, which is why it ships on for every proxy (#986 premium defaults). The deterministic scan is the precursor to the opt-in tail-relocate below. Set false to opt out of the per-request scan. Default true
- `cache_breakpoint` (bool, default `false` — env `LEAN_CTX_PROXY_CACHE_BREAKPOINT`) — Opt-in active prompt-cache breakpoint injection for Anthropic (#939). When on and the client set no cache_control of its own, the proxy adds one cache_control: {type:ephemeral} marker to the system field so an otherwise-uncached, stable system prompt bills later turns at the cached rate (the win a raw API client leaves on the table). Anthropic-only: OpenAI/Gemini cache prefixes automatically and ignore the marker, so those paths stay byte-unchanged. Deterministic, never adds a second breakpoint, and skipped below Anthropic's minimum cacheable size. Default false
- `cache_policy` (bool, default `true` — env `LEAN_CTX_PROXY_CACHE_POLICY`) — Cache-economics (#986), on by default. Enables prompt-cache miss attribution telemetry (per turn, classify the outcome as cold start / warm reuse / TTL lapse / prefix change and report cumulative gauges on /status cache_attribution) plus a net-cost gate on the cold-prefix repack that skips re-seeding prefixes too small to be cached (below Anthropic's ~1024-token minimum). The telemetry never mutates the body and the gate only makes repacking more conservative, so it can never bust a cache that would otherwise have been kept - both halves are strictly safe, so every proxy gets them out of the box (#986 premium defaults). Set false to opt out (drops the /status attribution gauges and the per-request prefix hash). Default true
- `cache_ttl_loop` (bool, default `true` — env `LEAN_CTX_PROXY_CACHE_TTL_LOOP`) — Agent-loop cache lifetime for Anthropic. While a request ends in tool results, the conversation's cache markers are written for 5 minutes instead of 1 hour (1.25x instead of 2x the input price); the person's last prompt keeps a 1 h marker of its own, so a long pause loses at most this turn's tool steps. System and tool markers keep their lifetime; headless clients (User-Agent entrypoint sdk-…, e.g. claude -p) get 5 minutes from the first request. Measured -17.9 % cost on Claude Code -p (Haiku 5.5). Default true
- `ccr_inband` (bool, default `false` — env `LEAN_CTX_PROXY_CCR_INBAND`) — Opt-in in-band CCR retrieval for a remote proxy with no shared filesystem (#493). When on, a lossy stub advertises a compact <lc_expand:HASH> marker instead of a local tee path; when the model echoes that marker, the proxy splices the verbatim original (from its local tee store) back inline next turn — one turn of latency, no MCP/filesystem on the agent host. The splice is a strict no-op on marker-less turns, so it never perturbs the provider cache prefix unless the model asked to expand. Default false
- `chatgpt_upstream` (string?, default `null`) — Custom upstream URL for ChatGPT/Codex subscription API proxy
- `codex_chatgpt_proxy` (bool, default `false` — env `LEAN_CTX_CODEX_CHATGPT_PROXY`) — Opt-in routing of a Codex ChatGPT-subscription login through the proxy for model-turn compression (#603/#616). Default false leaves Codex native (history visible, cloud/remote intact, no #597). When true, setup pins model_provider = leanctx-chatgpt + chatgpt_base_url + a [model_providers.leanctx-chatgpt] block, so model turns route through /backend-api/codex/responses (the proxy strips the responses-lite marker so every model incl. gpt-5.5 works); pinning a provider scopes Codex history to it (#597), hence opt-in. Toggle durably with `lean-ctx proxy codex-chatgpt on|off|status`. Default false
- `cold_prefix_repack` (bool, default `true` — env `LEAN_CTX_PROXY_COLD_PREFIX_REPACK`) — Opt-in big-gap cold-prefix repack (#480): on a session-resume request the proxy may predict (from idle time vs the provider cache TTL) that the client-cached prefix has already expired, then prune that now-cold prefix to re-seed a leaner cache and keep applying the same deterministic compression on later turns so warm follow-ups hit it (sticky; baselines persist across restarts, #499). A wrong guess re-bills cache reads as writes (~12x), so default false
- `compress_protect` (string[], default `[]`) — File-path globs whose reads are never compressed (#1150): a matching path is returned verbatim (full) by the read tools, for files where exact bytes matter more than token savings (golden snapshots, byte-asserted fixtures, security-sensitive configs). Globs (*/**/?) match the path and its file name, so *.snap, **/golden/**, tests/fixtures/* all work. Empty (default) protects nothing — the lossless crushers and beneficial gate already keep compression safe; this is an explicit escape hatch
- `compression_holdout` (f64, default `0.0` — env `LEAN_CTX_PROXY_COMPRESSION_HOLDOUT`) — Fraction 0.0-1.0 of conversations placed in the input-compression control arm (#1905). 0 (default) = no holdout. When > 0, a deterministic cohort (salted independently of output_holdout) puts ~this fraction in a control arm forwarded without any of the proxy's input compression (tool-output compression, history pruning, prose rewriting, cold-prefix repack) but still metered, so the input-token reduction is measured against a real uncompressed baseline (lean-ctx output-savings). Answer quality is not measured by this holdout and is reported as unknown
- `cost_response_header` (string, default `null`) — Extra response header carrying the upstream gateway's billed USD for the turn (e.g. a corporate gateway's cost header). LiteLLM's x-litellm-response-cost is always recognized. Measured header costs beat table estimates; body-reported costs (OpenRouter usage.cost) beat headers
- `counterfactual_metering` (bool, default `false` — env `LEAN_CTX_PROXY_COUNTERFACTUAL`) — Opt-in counterfactual savings metering (#701): each rewritten Anthropic /v1/messages request fires a free count_tokens probe with the original, uncompressed body, concurrently with the real forward. The provider-counted answer is paired with the same response's billed usage — provider-authoritative savings receipts ('would have cost N, billed M') instead of local tokenizer estimates, shown as verified_savings on /status. The probe never mutates or delays the forwarded request; failures degrade to the estimate. Default false (one extra free HTTP call per compressed request)
- `effort` (enum: off | minimal | low | medium | high, default `off` — env `LEAN_CTX_PROXY_EFFORT`) — Cache-safe cross-provider reasoning-effort control (#834). off (default) = no-op. minimal|low|medium|high pins the model's reasoning depth across providers: lean-ctx translates it to OpenAI reasoning_effort / reasoning.effort, Anthropic output_config.effort, and Gemini thinkingConfig (thinkingLevel on 3.x, thinkingBudget on 2.5 pro/flash), only on models that accept it and only when the client didn't set its own value. The level is a constant, so it never breaks the provider prompt cache (unlike per-turn effort routing). Anthropic is dialed only when the client already requested adaptive thinking
- `gemini_upstream` (string?, default `null`) — Custom upstream URL for Gemini API proxy
- `history_mode` (enum: cache-aware | rolling | off, default `cache-aware` — env `LEAN_CTX_PROXY_HISTORY_MODE`) — History pruning strategy. cache-aware: frozen boundaries that keep provider prompt caches valid (default). rolling: legacy moving window (max raw savings, breaks prompt caching). off: never prune
- `live_compress` (bool, default `true` — env `LEAN_CTX_PROXY_LIVE_COMPRESS`) — Live-compress non-protected tool_result content on the wire (#481). Default true. Set false for a meter-only proxy — real billed/cache token metering with zero request rewriting (combine with history_mode = "off", long_session_elide = false (env LEAN_CTX_PROXY_LONG_SESSION_ELIDE=off, the default) and no role_aggressiveness for a byte-unchanged body)
- `live_compress_exclude` (string[], default `["serena"]`) — Tool-name patterns (case-insensitive substring) whose tool_result is never live-compressed — treated as protected, like a file read (#481). Unset protects Serena's code-reading tools; set an explicit list to narrow it, or [] to disable
- `long_session_elide` (bool, default `false` — env `LEAN_CTX_PROXY_LONG_SESSION_ELIDE`) — Long-session elision for Anthropic. Once a conversation's messages pass 180 000 characters, tool output older than the live window (at least the last 8 messages) and longer than 2 000 characters is replaced by a one-line stub; the full text is archived in a private, content-addressed file under the lean-ctx state directory that the stub names (readable with cat). The window advances in steps of 16 messages, so the cached prefix is rewritten once per step, not every turn. It applies to every turn of such a session, prompt turns included, so they send the same prefix as the tool turn before. Opt-in: on long Claude Code sessions (Haiku 5.5, three runs, 44 tasks per arm) it cut cost to x0.67-0.92 against native but solved 37 of 44 tasks against 42 of 44, when the model answered without reading back an elided early output. Default false
- `meter_openai_usage` (bool, default `true`) — Inject stream_options.include_usage into streamed OpenAI Chat Completions so the final chunk reports real token usage for the measured spend meter. Default true
- `openai_upstream` (string?, default `null`) — Custom upstream URL for OpenAI API proxy
- `output_holdout` (f64, default `0.0` — env `LEAN_CTX_PROXY_OUTPUT_HOLDOUT`) — Fraction 0.0-1.0 of conversations placed in the output-savings control arm (#895). 0 (default) = no holdout (every conversation is output-shaped). When > 0, a deterministic cohort = blake3(system + first user message) puts ~this fraction in a control arm that skips output-shaping (effort control + verbosity steer) but is still metered, yielding an honest measured output-token reduction (lean-ctx output-savings). The cohort is a pure function of conversation identity, so a conversation keeps one arm across all turns - cache-safe
- `project_root` (string, default `null` — env `LEAN_CTX_PROXY_PROJECT_ROOT`) — Absolute project root the proxy acts for: its admissions apply that project's policy pack, and sources of provider-sealed items and recovery copies are re-admitted for it. Operator-set only — no request header, tag or body field selects it. Verified at every use (exists, canonical, not a broad or unsafe root, equal to LEAN_CTX_REQUIRED_POLICY_ROOT when that is set; a mismatch refuses every request). Unset: no configured project — under a policy pack, governed or sovereign mode, sealed provider items with sources and recovery copies then need a launch-pinned root with a verified pack
- `prose_ranker` (enum: auto | extractive | truncate, default `auto` — env `LEAN_CTX_PROXY_PROSE_RANKER`) — How the proxy squeezes prose it must shrink (#895). auto (default) and extractive use embedding-based extractive ranking — keeping the most central sentences instead of just the prefix — when the local embedding engine is available, else fall back to truncation; truncate keeps the original deterministic FIFO squeeze and never loads the engine. Wire rewrites are memoized per content so the engine's cold→warm transition never changes an already-emitted frozen-region rewrite (cache-safe, #448/#498)
- `verbosity_steer` (bool, default `true` — env `LEAN_CTX_PROXY_VERBOSITY_STEER`) — Opt-in cache-safe wire verbosity steer (#895). When true, the proxy appends a single constant 'be concise' instruction to the last user turn of each request - output-shaping for raw API clients that do not load lean-ctx rules. The suffix is constant and appended strictly after the last cache_control breakpoint (a new trailing text block, never modifying a cache-anchored block), so the provider prompt-cache prefix stays byte-stable. Under an output_holdout the control arm skips it so its effect is measured. Default false

## `[proxy.role_aggressiveness]`

Opt-in per-role prose compression for the proxy's frozen request region (#710). Assistant turns are always passed through verbatim

- `system` (f64, default `null` — env `LEAN_CTX_PROXY_SYSTEM_AGGR`) — Opt-in prose compression intensity (0.0–1.0) for system prompts in the proxy's frozen request region. Unset = leave untouched. Higher = more aggressive. Cache-safe (deterministic, never touches the client-cached prefix)
- `user` (f64, default `null` — env `LEAN_CTX_PROXY_USER_AGGR`) — Opt-in prose compression intensity (0.0–1.0) for free-text user turns (never tool results) in the proxy's frozen request region. Unset = leave untouched

## `[search]`

Hybrid search weights for ctx_search action=semantic (BM25 + dense vector + SPLADE + graph proximity)

- `bm25_candidates` (usize, default `75`) — Number of BM25 candidates to retrieve before fusion
- `bm25_weight` (f64, default `1.0`) — BM25 lexical search weight in RRF fusion
- `dense_candidates` (usize, default `75`) — Number of dense candidates to retrieve before fusion
- `dense_enabled` (bool, default `true`) — Enable the dense (embedding) retrieval path. false → hybrid search ranks with BM25 + graph + rerank (+ SPLADE) only, skipping the embedding engine and the persistent embeddings.json (lighter footprint, no embed latency). An explicit mode=dense query still forces dense.
- `dense_weight` (f64, default `1.0`) — Dense vector search weight in RRF fusion
- `fusion` (enum: rrf | interleave, default `rrf`) — How BM25 and dense rankings merge. rrf sums reciprocal ranks, then applies SPLADE, session-graph and rerank boosts. interleave alternates the two lists (BM25 #1, dense #1, …), keeps the first chunk per file and skips those boosts; for small corpora where nearly every chunk is in both lists.
- `glossary` (string?, default `null` — env `LEAN_CTX_GLOSSARY`) — Project glossary file (path relative to the project root, e.g. "brains/glossar.md") whose synonym lines expand ctx_search action=semantic queries in bm25, dense and hybrid mode, like a vault glossary page: `Urlaub = Ferien, Freitage`, table rows, or `Synonyme: …` under a heading. Read through the admitted project reader; a missing file or one outside the root expands nothing. At most 8 terms are added. The env value wins; set and empty turns it off.
- `splade_weight` (f64, default `0.5`) — SPLADE expansion weight (0.0 to disable)
- `title_boost_bm25` (f64, default `0.0` — env `LEAN_CTX_SEARCH_TITLE_BOOST_BM25`) — Weight of a query match in a markdown page's frontmatter title and description in ctx_search action=semantic BM25 ranking: the page's best chunk gains weight × the BM25 score of the query terms in those two fields. 0 keeps the ranking without it. The env value (a number, on or off) wins.
- `title_boost_dense` (f64, default `1.0` — env `LEAN_CTX_SEARCH_TITLE_BOOST_DENSE`) — Weight of the similarity between the query and a markdown page's frontmatter title and description in ctx_search action=semantic dense ranking: the page's best chunk scores the larger of its own similarity and weight × that one. 0 keeps the ranking without it. The env value (a number, on or off) wins.

## `[secret_detection]`

Secret/credential detection and redaction settings

- `custom_patterns` (array, default `[]`) — Additional regex patterns to detect as secrets
- `enabled` (bool, default `true`) — Enable secret/credential detection in tool outputs
- `exclude_patterns` (array, default `[]`) — Subtractive allowlist: matches covered by these regexes are never reported or redacted (#718)
- `redact` (bool, default `true`) — Redact detected secrets from output

## `[sensitivity]`

Per-item sensitivity model with a uniform policy floor (#212)

- `action` (string, default `redact`) — How to enforce the floor: redact (mask spans) or drop (withhold item)
- `enabled` (bool, default `false`) — Enable the per-item sensitivity policy floor (no-op when false)
- `policy_floor` (string, default `secret`) — Block items at/above this level: public|internal|confidential|secret

## `[setup]`

Controls what lean-ctx injects during setup and updates. Fresh installs default to non-invasive (rules/skills off, MCP on).

- `agents` (string[], default `null`) — AI tools (agent keys, e.g. claude,cursor) that setup, onboard and updates may configure. null=no choice yet: setup offers every detected tool, updates refresh only already-connected ones. Set by the `lean-ctx setup` selection or --agents
- `auto_inject_rules` (bool?, default `null`) — Inject agent rule files during setup/update. null=auto (inject if already present), true=always, false=never
- `auto_inject_skills` (bool?, default `null`) — Install SKILL.md files during setup/update. null=auto (install if rules present), true=always, false=never
- `auto_update_mcp` (bool, default `true`) — Register lean-ctx MCP server in editor configs during setup/update
- `manage_hooks` (bool, default `true`) — Refresh already-installed agent hooks, permissions.deny and status line on MCP server start. false = only explicit setup/init/doctor --fix writes them

## `[skillify]`

Skillify miner: distill recurring session diary + knowledge patterns into rules

- `enabled` (bool, default `true`) — Master switch for the skillify miner (codify recurring session patterns into .cursor/rules). Only acts when explicitly invoked.
- `min_confidence` (f32, default `0.699999988079071`) — Minimum confidence for a single curated knowledge fact to be codified without repetition (0.0..=1.0).
- `min_recurrence` (u32, default `2`) — Minimum reinforcements (confirmations / repeated mentions) before a sub-threshold-confidence pattern is codified.
- `scope` (enum: project | global, default `project`) — Where generated rules are written: project (<repo>/.cursor/rules, git-committable) or global (~/.cursor/rules).

## `[solution]`

Solution Intelligence guidance and decision tracking

- `enabled` (bool, default `true`) — Enable solution-efficiency guidance
- `inject_in_compose` (bool, default `true`) — Inject solution-efficiency guidance into composed context
- `inject_in_instructions` (bool, default `false`) — Inject solution-efficiency guidance into MCP instructions and rules files (off by default: per-turn coding advice, not routing)
- `inject_in_subagents` (bool, default `false`) — Inject solution-efficiency guidance into subagent prompts
- `intensity` (enum: off | minimal | balanced | aggressive, default `balanced`) — How strongly solution-efficiency guidance is applied
- `platform_hints` (bool, default `true`) — Include platform-native solution hints
- `track_decisions` (bool, default `true`) — Track solution decisions for efficiency guidance
- `track_loc` (bool, default `true`) — Track lines of code changed for solution-efficiency guidance

## `[summaries]`

AI session summaries: periodic, semantically-recallable session digests

- `enabled` (bool, default `true`) — Record periodic, semantically-recallable AI session summaries (what was done, files, decisions).
- `every_n_turns` (u32, default `25`) — Tool calls between automatic session summaries (gated by the auto-checkpoint cadence).
- `max_kept` (u32, default `100`) — Maximum session summaries kept per project (oldest pruned first).

## `[telemetry]`

Privacy-safe default-on telemetry with explicit opt-out

- `enabled` (bool, default `true`) — Enable pseudonymous product telemetry (cumulative daily aggregates — no code, paths or PII)
- `preference` (enum: default_on | explicitly_enabled | explicitly_disabled, default `default_on`) — Whether telemetry is using the v4 default or an explicit user choice

## `[updates]`

Automatic update configuration

- `auto_update` (bool, default `false`) — Enable automatic updates (requires explicit opt-in)
- `check_interval_hours` (u64, default `6`) — How often to check for updates (hours)
- `notify_only` (bool, default `false`) — Only notify about updates, don't install automatically
- `pinned_version` (string|null, default `null`) — Release version used by update commands and scheduled updates; unset follows latest

## `[value_display]`

User-only value surface: status line, recaps, prompt segment, milestones. Every number is backed by `lean-ctx value`.

- `git_trailer` (bool, default `false`) — Opt-in `lean-ctx:` trailer in commit messages (default false)
- `mode` (enum: off | minimal | milestones | verbose, default `minimal` — env `LEAN_CTX_VALUE_DISPLAY`) — How lean-ctx shows its measured value to you (never to the model): off, minimal (default: status line + threshold recaps), milestones (+ OS notifications), verbose (every recap window)
- `notifications` (bool, default `true`) — OS notifications for milestones in mode milestones or verbose, at most one per day (default true)
- `recap_every_turns` (u32, default `5`) — A turn recap is considered every N agent turns (default 5)
- `recap_min_tokens` (u64, default `10000`) — Show a turn recap only when the window saved at least this many tokens or a security event happened (default 10000)

## Keys without a schema entry

The loader accepts these keys and `lean-ctx config init --full` writes them, but they have no description in the schema yet. `config set` does not know them; edit `config.toml` directly.

- `agents.active_worker_lease_seconds` (default `120`)
- `agents.gc_interval_minutes` (default `10`)
- `agents.logical_session_ttl_seconds` (default `180`)
- `agents.max_scratchpad_entries` (default `200`)
- `agents.presence_ttl_hours` (default `24`)
- `agents.scratchpad_default_ttl_hours` (default `12`)
- `cache.compose_cache_enabled` (default `true`)
- `cache.derivations_enabled` (default `false`)
- `cache.derivations_max_bytes` (default `0`)
- `cache.l1_ttl_secs` (default `300`)
- `cache.l2_max_entries` (default `10000`)
- `cache.l2_ttl_secs` (default `3600`)
- `cache.l3_max_bytes` (default `500000000`)
- `cloud.worker` (default `{}`)
- `code_health.annotate_reads` (default `true`)
- `code_health.cognitive_threshold` (default `15`)
- `code_health.gate` (default `"warn"`)
- `code_health.inject_context` (default `false`)
- `code_health.naming` (default `true`)
- `conversation.compression_enabled` (default `false`)
- `conversation.compression_threshold_tokens` (default `50000`)
- `conversation.drop_score_below` (default `0.2`)
- `conversation.min_score_to_preserve` (default `0.5`)
- `conversation.preserve_last_n_turns` (default `10`)
- `enterprise.always_inject_headers` (default `false`)
- `enterprise.disabled` (default `false`)
- `gateway.compress_output` (default `false`)
- `gateway.handle_spill` (default `false`)
- `gateway.index_output` (default `false`)
- `gateway.output_budget_tokens` (default `2000`)
- `gateway.servers` (default `[]`)
- `gateway_server` (default `{}`)
- `knowledge_routing.enabled` (default `true`)
- `knowledge_routing.hint_prefix` (default `"--- Knowledge Context ---"`)
- `knowledge_routing.max_references` (default `5`)
- `loop_detection.tool_total_limits.ctx_read` (default `100`)
- `loop_detection.tool_total_limits.ctx_search` (default `80`)
- `loop_detection.tool_total_limits.ctx_shell` (default `50`)
- `memory.admission.auto_merge_similarity` (default `0.9`)
- `memory.admission.enabled` (default `true`)
- `memory.admission.min_salience` (default `0`)
- `memory.compaction.enabled` (default `true`)
- `memory.compaction.max_confidence` (default `0.5`)
- `memory.compaction.max_confirmations` (default `1`)
- `memory.compaction.min_cluster` (default `4`)
- `memory.compaction.similarity` (default `0.5`)
- `memory.lifecycle.prune_unretrieved_after_days` (default `90`)
- `ocla.delivery.delivery_for_subagents` (default `true`)
- `ocla.delivery.enabled` (default `true`)
- `ocla.delivery.max_entries` (default `4096`)
- `ocla.delivery.ttl_minutes` (default `30`)
- `providers.mcp_bridges` (default `{}`)
- `proxy.baseline` (default `{}`)
- `proxy.cache_share.open_model_patterns` (default `[]`)
- `proxy.cache_share.open_model_providers` (default `[]`)
- `proxy.pipeline.enable_dedup` (default `true`)
- `proxy.pipeline.enable_knowledge_routing` (default `true`)
- `proxy.pipeline.enable_prose` (default `true`)
- `proxy.pipeline.min_savings_pct` (default `5`)
- `proxy.providers` (default `[]`)
- `proxy.routing.aliases` (default `{}`)
- `response_shaping.enabled` (default `true`)
- `response_shaping.mode` (default `"gentle"`)
- `shadow.enabled` (default `false`)
- `shadow.report_dir` (default `""`)
- `shadow.report_interval` (default `10`)
- `value_display.statusline` (default `"brand"`)

