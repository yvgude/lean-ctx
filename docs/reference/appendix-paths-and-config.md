# Appendix — Paths, Env Vars & Config

Where lean-ctx stores everything, every environment variable that changes its
behavior, and every config section. Source: `rust/src/core/data_dir.rs`,
`rust/src/core/config/`.

---

## 1. Directories (XDG Base Directory layout)

Since GH #408 lean-ctx separates its files into the standard XDG categories so
the **config dir can be mounted read-only**. Typed resolvers live in
`rust/src/core/paths.rs` (`config_dir()`, `data_dir()`, `state_dir()`,
`cache_dir()`, `runtime_dir()`).

| Category | Default | Override | Contents |
|----------|---------|----------|----------|
| **Config** | `$XDG_CONFIG_HOME/lean-ctx` (`~/.config/lean-ctx`) | `LEAN_CTX_CONFIG_DIR` | `config.toml`, `env.sh`, `shell-hook.*` — **RO-safe** |
| **Data** | `$XDG_DATA_HOME/lean-ctx` (`~/.local/share/lean-ctx`) | `LEAN_CTX_DATA_DIR` | `sessions/`, `vectors/`, `graphs/`, `knowledge/`, `archives/`, `memory/`, `packages/`, `agents/`, `stats.json`, `client-id.json` |
| **State** | `$XDG_STATE_HOME/lean-ctx` (`~/.local/state/lean-ctx`) | `LEAN_CTX_STATE_DIR` | `events.jsonl`, `journal.md`, `*.log`, `mcp-live.json`, `heatmap.json`, `pipeline_stats.json`, `cost_attribution.json`, `context_ledger.json`, `cooccurrence/`, `tee/`, `dashboard.token`, `agent_runtime_env.json` (`0600`) |
| **Cache** | `$XDG_CACHE_HOME/lean-ctx` (`~/.cache/lean-ctx`) | `LEAN_CTX_CACHE_DIR` | `semantic_cache/`, `models/`, `*_learned.json`, `context_ir_v1.json`, `latest-version.json`, `.first_run_wow_done` |
| **Runtime** | the **Data** dir | `LEAN_CTX_DATA_DIR` | `daemon.pid`, `daemon.sock`, `daemon-*.log`, `daemon.start.lock` |

Unix dir permissions: `0700`. The daemon's endpoint files live in the data dir,
so every data dir (`LEAN_CTX_DATA_DIR`, the XDG layout, a legacy `~/.lean-ctx`)
gets its own daemon; on Windows the pipe name is derived from it. Releases up to
3.12.0 kept them in the OS data-local dir (`~/Library/Application Support/lean-ctx`
on macOS); a daemon started there is stopped when a new one starts.

### Resolution order (per category)

Each resolver applies the same three steps:

1. **Explicit override** — `LEAN_CTX_<CATEGORY>_DIR` set & non-empty → wins.
2. **Single-dir backward-compat** — existing installs never split silently. If
   `LEAN_CTX_DATA_DIR` points at a **non-standard** path, **or** legacy
   `~/.lean-ctx` holds data, **or** mixed `$XDG_CONFIG_HOME/lean-ctx` holds data
   (the pre-#408 layout), then **all** categories collapse onto that one
   directory — byte-for-byte the old behavior.
3. **XDG split default** — a fresh install uses the per-category default above.

"Holds data" = contains a data marker (`stats.json`, `sessions/`, `vectors/`,
`graphs/`, `knowledge/`). `config.toml`/hooks alone do **not** count, so a
config-only dir does not pin the other categories back onto it.

> **Data-only pin (GH #594).** A `LEAN_CTX_DATA_DIR` equal to the *standard*
> data dir (`$XDG_DATA_HOME/lean-ctx`) is treated as a data pin only and does
> **not** collapse config/state/cache. Older versions baked exactly that value
> into editor MCP `env` blocks; honoring it as single-dir made the MCP server
> read `config.toml` from the data dir while the CLI read it from the config dir.
> Now both keep the XDG split, so they always read the same config.

> **Don't hardcode `LEAN_CTX_DATA_DIR`** in editor MCP configs — a *custom* path
> still forces the legacy single-dir layout. Leave it unset for the clean XDG
> split; existing installs are auto-detected and keep working, and `setup` /
> `update` strip any stale pin a previous version may have written.

### Migrate an existing install to the split (opt-in)

Legacy/mixed installs keep working in single-dir mode. To adopt the four-dir
layout on demand:

| Command | Effect |
|---------|--------|
| `lean-ctx doctor` | Reports `XDG layout: N item(s) in single dir` when a split is available |
| `lean-ctx doctor --fix` | Moves data/state/cache out of the config dir into their XDG homes |

The migration is **all-or-nothing** (partial moves would re-collapse via
back-compat), **idempotent/resumable** (existing destinations are skipped, never
clobbered) and **crash-safe** (atomic `rename`, copy+remove fallback across
filesystems; the source is removed only after a successful copy). An explicit
`LEAN_CTX_DATA_DIR` is treated as a deliberate single-dir choice and is never
auto-split; runtime files are left in place.

### Read-only config sandbox (the #408 goal)

Once split, the config dir holds only `config.toml` + hooks, so it can be mounted
read-only while the writable categories live elsewhere:

```
--ro    $XDG_CONFIG_HOME/lean-ctx     # config.toml, shell hooks
--rw    $XDG_DATA_HOME/lean-ctx       # sessions, vectors, graphs, knowledge
--rw    $XDG_STATE_HOME/lean-ctx      # events, journals, logs, ledgers
--tmpfs $XDG_CACHE_HOME/lean-ctx      # semantic cache, models (regenerable)
#       runtime (daemon.pid/sock) lives in the data dir
```

Project-local lean-ctx data (in the repo, not these dirs): `.lean-ctx.toml`
(project config override), `.lean-ctx-id`, `.lean-ctx/`.

---

## 2. Environment variables

There are ~120 env vars; the ones you'll actually touch are below. The full list
is in `rust/src/core/config/`. Most have a matching `config.toml` key — the env
var always wins.

### The ones you'll use

| Variable | Purpose | Default |
|----------|---------|---------|
| `LEAN_CTX_DISABLED=1` | Bypass ALL compression + disable shell hook | unset |
| `LEAN_CTX_RAW=1` | Uncompressed output for one command | unset |
| `LEAN_CTX_COMPRESS_FILE_STDOUT=1` | `lean-ctx -c` also compresses when its stdout is a regular file. For agents whose shell tool captures output into a file (Claude Code's Bash tool); a redirect inside the command stays verbatim. Set it yourself, only in the environment of an agent's shell tool (e.g. the `env` block of Claude Code's `settings.json`), never globally: with it set, every regular file on stdout is compressed, so `lean-ctx -c "git diff" > patch.diff` writes lossy output. Only a redirect inside the command string stays verbatim. `lean-ctx setup` does not set it | unset (file output stays byte-faithful) |
| `LEAN_CTX_DATA_DIR` | Explicit data dir; a *custom* path also forces legacy single-dir mode (a standard-path pin is **data-only**, see §1) | `$XDG_DATA_HOME/lean-ctx` |
| `LEAN_CTX_CONFIG_DIR` | Explicit config dir (`config.toml`, hooks) | `$XDG_CONFIG_HOME/lean-ctx` |
| `LEAN_CTX_STATE_DIR` | Explicit state dir (events, logs, ledgers) | `$XDG_STATE_HOME/lean-ctx` |
| `LEAN_CTX_CACHE_DIR` | Explicit cache dir (semantic cache, models) | `$XDG_CACHE_HOME/lean-ctx` |
| `LEAN_CTX_PROJECT_ROOT` | Explicit project root | auto-detected |
| `LEAN_CTX_TOOL_PROFILE` | `minimal\|standard\|power` | config / power |
| `LEAN_CTX_PROFILE` | Active context profile | config / `coder` |
| `LEAN_CTX_COMPRESSION` | `off\|lite\|standard\|max` | config / `lite` |
| `LEAN_CTX_RESEARCH_PROSE_CAP` | Proxy research prose squeeze cap in bytes | `20000` |
| `LEAN_CTX_MEMORY_PROFILE` | `low\|balanced\|performance` | `performance` |
| `LEAN_CTX_PROXY_PORT` | Proxy port | `4444` |
| `LEAN_CTX_NO_UPDATE_CHECK=1` | Disable update check | unset |
| `LEAN_CTX_TELEMETRY=0` | Disable all telemetry collection and sending (`0`, `false`, `off`, `no`; case-insensitive). Wins over `[telemetry]` in `config.toml`; a value such as `1` never re-enables a config opt-out. Recommended for hosts that embed lean-ctx as an MCP subprocess | unset (config decides) |
| `DO_NOT_TRACK=1` | Same as `LEAN_CTX_TELEMETRY=0` | unset |
| `LEAN_CTX_SEARCH_SESSION_BOOST=0` | Turn off the session-graph boost in semantic search (`0`, `false`, `off`, `no`). The boost ranks files near those the session read recently higher. Set it when one long-lived MCP session serves several people, so one person's reads do not reorder another person's results | unset (boost on) |
| `LEAN_CTX_ALLOW_PATH` | Extra PathJail roots (path list; see §5) | unset |
| `LEAN_CTX_EXTRA_ROOTS` | Multi-root workspace roots (path list; see §5) | unset |

### Provider tokens (for `ctx_provider`)

`GITHUB_TOKEN` / `GH_TOKEN`, `GITLAB_TOKEN` / `CI_JOB_TOKEN`, `JIRA_URL` +
`JIRA_EMAIL` + `JIRA_TOKEN`, `DATABASE_URL`.

### Internal (set by lean-ctx itself — don't set these)

`LEAN_CTX_MCP_SERVER`, `LEAN_CTX_ACTIVE`, `LEAN_CTX_HOOK_CHILD`,
`LEAN_CTX_HEADLESS`, `LEAN_CTX_PLUGIN_DIR`, etc.

---

## 3. Config file (`config.toml`)

Global at `<CONFIG_DIR>/config.toml` (`$XDG_CONFIG_HOME/lean-ctx/config.toml`,
or the single dir for legacy/mixed installs — see §1); per-project override at
`<repo>/.lean-ctx.toml`. The project file speaks for its repository, never for
the user or the machine:

- **Project keys** (how lean-ctx treats this repo: compression, read/search
  behaviour, memory and archive tuning, conversation and response shaping, code
  health, timeouts; list in `rust/src/core/config/merge.rs` `PROJECT_KEYS`): the
  project value wins wherever the file — or its selected `[profiles.*]` — sets it,
  also back to the default.
- **Trusted only** (shell allowlist, paths and roots incl. `write_allow_paths` and
  `read_only_roots`, proxy upstreams, tool surface, rules, `read_redirect = "off"`):
  applied only after `lean-ctx trust`.
- **Tighten only** (autonomy opt-outs, archive, wakeup, gitignore respect): a project
  may switch them towards caution, not away from it.
- **Global** (consent, accounts, updates, hooks, theme, machine resources, the proxy
  itself): never taken from a repository.

A key the merge does not apply is named in the log ("key(s) not applied"). Manage with `lean-ctx config` (`set`, `schema`, `validate`, `show`).

Keys retired on 2026-10-16 because they never had an effect are listed in
`rust/src/core/config/retired.rs`. An older config that still sets them keeps
loading; a writable global `config.toml` has them removed automatically, and
`lean-ctx doctor` names any that remain.

### Sections

| Section | What it controls |
|---------|------------------|
| (root keys) | compression, cache, shell hook, profiles, memory caps, savings footer, proxy tri-state |
| `[tools]` | `profile` (minimal/standard/power), explicit `enabled` list |
| `[setup]` | `auto_inject_rules`, `auto_inject_skills`, `auto_update_mcp`, `manage_hooks` |
| `[archive]` | Zero-loss tool-output archive: `enabled`, `threshold_chars` (800), `max_age_hours` (48), `max_disk_mb` (500) |
| `[search]` | BM25/dense/splade weights + candidate counts |
| `[autonomy]` | Auto preload/dedup/consolidate, cognition loop |
| `[decision_loop]` | MCP decision loop plus optional lossy output triage (`enabled = true`, `max_filter_level = 0` by default) |
| `[shadow]` | Counterfactual baseline comparisons: `enabled`, `report_interval` (`baseline_model` is deprecated and ignored) |
| `[knowledge_routing]` | Add focused cross-source knowledge hints: `enabled`, `max_references` |
| `[providers]` | GitHub/GitLab/Jira/Postgres + MCP bridges |
| `[loop_detection]` | Per-tool call limits to prevent agent loops |
| `[updates]` | `auto_update`, `check_interval_hours` (6), `notify_only`, `pinned_version` |
| `[boundary_policy]` | Cross-project search/import + universal gotchas |
| `[secret_detection]` | Secret redaction in output |
| `[cloud]` | `contribute_enabled` + sync timestamps |
| `[proxy]` | Upstream URLs for Anthropic/OpenAI/Gemini |
| `[memory.*]` | Knowledge/lifecycle/gotcha/embeddings caps (`episodic`/`procedural`: retired, no effect) |
| `[llm]` | Retired, no effect (LeanCTX calls no model itself) |
| `[value_display]` | How lean-ctx shows its value outside the model's context: `mode` (`off`/`minimal`/`milestones`/`verbose`), recap cadence, notifications, git trailer |

Key defaults worth knowing:
- `compression_level = "lite"` (root) — light compression on by default.
- `savings_footer = "never"` — no inline footer tokens are emitted unless
  enabled. The value surface (`[value_display]`, `lean-ctx value`) shows the
  savings without spending model context.
- `memory_profile = "performance"`, `memory_cleanup = "aggressive"`.
- Knowledge has no fact limit. `[memory.knowledge] max_facts` is deprecated
  and ignored since 3.12.1: an existing value still loads, but facts are
  archived only by quality (decay, near-duplicate merge, low confidence,
  staleness), never by count. `doctor` checks capacity only for the stores
  that keep a cap (such as patterns, history and the embedding index), never
  for facts.

### AI Value Gate configuration

```toml
[decision_loop]
enabled = true
max_filter_level = 0

[shadow]
enabled = false
report_interval = 10

[knowledge_routing]
enabled = true
max_references = 5
```

- `[decision_loop].enabled` enables outcome-aware decision-loop runtime; default `true`.
- `[decision_loop].max_filter_level` caps lossy output triage: `0` preserves output
  unchanged (default), `1` removes low-value comments, and `2` permits aggressive
  task-profile filtering. `ctx_read` always trusts its selected read mode and
  bypasses this second-stage filter; explicit lossless modes on other tools do too.
- `[shadow].enabled` records counterfactual comparisons; default `false`.
- `[shadow].report_interval` creates a report after this many measurements; default `10`.
- `[shadow].baseline_model` is deprecated and ignored since 3.11.0. Each task is compared with
  the model the host chose for it, so only context changes count as savings; a different model's
  price is never reported as a LeanCTX saving. The key still loads, so existing files keep working.
- `[knowledge_routing].enabled` adds relevant cross-source knowledge hints; default `true`.
- `[knowledge_routing].max_references` caps references per routed hint; default `5`.

---

## 4. Files written outside the lean-ctx dirs

| Category | Examples | Written by |
|----------|----------|-----------|
| Shell hook | `~/.zshenv`, `~/.bashenv`, fish, PowerShell profile | `setup` step 1 / `init --global` |
| Agent aliases | `~/.zshrc`, `~/.bashrc` (lean-ctx-on/off/mode/status) | `setup` / `init --global` |
| MCP configs | `~/.cursor/mcp.json`, `~/.claude.json`, ~30 editors | `setup` step 3 / `init --agent` |
| Agent rules (opt-in) | `~/.cursor/rules/lean-ctx.mdc`, `AGENTS.md` blocks | `setup` step 4 |
| Skills (opt-in) | `~/.claude/skills/lean-ctx/`, … | `setup` step 6 |
| Proxy env (opt-in) | RC exports, `~/.claude/settings.json`, Codex `config.toml` | `proxy enable` |
| Autostart | `~/Library/LaunchAgents/com.leanctx.{proxy,daemon,autoupdate}.plist`; systemd user units on Linux | setup steps 5/9 |
| Binary | `~/.local/bin/lean-ctx` | installer / `dev-install` |

Before lean-ctx edits an existing config or rules file, it copies it to
`config-backups/` in its data directory: `….original.bak` (before the first edit)
and `….latest.bak` (before the most recent one). Rules injection only rewrites content
between `<!-- lean-ctx -->` markers — your own content is preserved.
`lean-ctx uninstall` reverses all of the above.

---

## 5. Filesystem boundary — `path_jail`, `allow_paths`, `extra_roots` (GH #392)

Without an explicit path, multi-root tools such as `ctx_search` use the active
engine's project root and configured extra roots, not the daemon's process
working directory. With neither an explicit path nor an absolute active project
root, the default search fails instead of scanning an unrelated directory;
configured extra roots do not bypass this check.

All tool file access (`ctx_read`, `ctx_edit`, `ctx_tree`, …) is checked by
**PathJail**. What it admits is set by `path_jail_scope` (since v3.11.1):

- **`projects` (default):** the default of v3.11.1–v3.11.2 and again since
  v3.12.1. Only paths inside a *project*
  below `~` are readable — a folder between it and `~` holds a project marker
  (`.git`, `Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml`,
  `Makefile`, …); loose personal files (`~/Documents/taxes.pdf`, `~/Downloads`,
  `~/Desktop`) stay jailed, and *writes* stay limited to the session's project,
  host-declared roots and allow entries.
- **`home`:** the default of v3.11.3–v3.12.0, reported as a jail relaxation.
  Everything below your home directory is readable and writable — so all your
  projects and files work at once. Excepted
  are the protected zones: every
  top-level dot entry (`~/.ssh`, `~/.aws`, `~/.config`, `~/.zshrc`, other
  agents' `~/.claude` / `~/.codex` / `~/.cursor`, …) plus `~/Library` (macOS),
  `~/AppData` / `NTUSER.DAT*` (Windows) and `~/snap` (Linux).
  Paths outside `~` stay jailed. The home directory itself is not admitted as a
  root, so a tree walk never starts there. Zones stay closed even when a root
  or allow entry contains them; only an entry inside a zone opens it. With an
  implausible `$HOME` (`/`, `/root`, `/tmp`, not owned by you) the scope falls
  back to `project`.
- **`project`:** only the session's `project_root` plus the knobs below — the
  pre-3.11.1 behaviour.

`path_jail_scope` is global-only (a project-local `.lean-ctx.toml` cannot set
it); env override `LEAN_CTX_PATH_JAIL_SCOPE`.

The quickest way to admit one more directory — outside `~`, a sibling project
to edit, or a single protected one — is `lean-ctx allow-path <dir>` (appends to
`allow_paths`, read + write, effective immediately; `--list`, `--remove`). It
refuses `/`, `~` and any directory containing `~`.
Further knobs widen or remove the boundary — they overlap, so here is exactly
what each one does:

| Knob | Effect | Use when |
|------|--------|----------|
| `allow_paths = ["…"]` (root key) | **Adds** directories to PathJail's whitelist. Tools may read/edit under them, but `ctx_tree`/`ctx_search` do **not** scan them. | One extra directory needs to be readable/editable (e.g. a shared skills folder). |
| `extra_roots = ["…"]` (root key) | Same whitelist effect as `allow_paths` **plus** multi-root scanning: `ctx_tree`, `ctx_search`, overview treat them as additional project roots. | Multi-repo workspaces; additional agent-harness state dirs beyond the built-in Claude/CodeBuddy auto-memory allow (see below). |
| `path_jail = false` (root key) | **Disables PathJail entirely** — every absolute path is allowed. | Sandboxed environments (bwrap, containers, VMs) where the OS is the boundary. |
| `allow_ide_config_dirs = true` (root key) | **Adds every supported editor's config dir** to the read whitelist — registry-derived (`~/.cursor`, VS Code, Cline/Roo, JetBrains, …). Opt-in; exposes other agents' sessions/credentials. | Letting the agent manage MCP setup across editors. |

Env equivalents (path-list syntax, `:` on Unix / `;` on Windows):
`LEAN_CTX_ALLOW_PATH` (= `allow_paths`), `LEAN_CTX_EXTRA_ROOTS` (= `extra_roots`).
Env vars are read when the MCP server starts, so prefer the config keys: they
apply on the next tool call.

**Project binding is per session.** The active `project_root` comes from the
host (MCP roots, `CLAUDE_PROJECT_DIR` / `CURSOR_PROJECT_DIR` / workspace
folders) or the server's working directory. Do not put `LEAN_CTX_PROJECT_ROOT`
into an agent's *global* MCP config (`~/.codex/config.toml`, `~/.grok/config.toml`,
a global `mcp.json`): that pins one project for every session of the agent.
lean-ctx versions before 3.11.1 wrote such pins during `setup`; current versions
remove them on the next agent refresh, `lean-ctx doctor` lists any that remain
("Project binding") and `lean-ctx doctor --fix` removes them — line by line, so
JSON key order and comments survive; a `LEAN_CTX_EXTRA_ROOTS` value moves into
`extra_roots`. Per-project entries (`projects.*` in `~/.claude.json`) are left
alone. A session started inside a different real project ignores a stale pin.

Notes that save debugging time:

- **Built-in (GH #1228):** Claude Code / CodeBuddy auto memory under
  `~/.claude/projects/<slug>/memory/` (and the CodeBuddy twin) is allowed by
  PathJail without config. Session transcripts next to that folder stay jailed.
  Replace mode also keeps native `Read` available so auto memory and the edit
  gate work; do not use MCP `resources/read` with `file://` URIs for those files.
- **`~`, `$VAR` and `${VAR}` are expanded** in `allow_paths` / `extra_roots` /
  the env vars (since v3.8.1). On older versions `"$HOME/code"` was matched
  literally and silently never applied.
- `allow_paths = ["/"]` technically whitelists everything; prefer the explicit
  `path_jail = false` — `lean-ctx doctor` flags the `"/"` pattern.
- Config changes are picked up on the next tool call (mtime-based reload); no
  MCP server restart needed. If a change appears to do nothing, run
  `lean-ctx doctor`: it reports config parse errors (a broken `config.toml`
  silently falls back to defaults) and dead `allow_paths` entries (unset
  `$VAR`, missing directory), plus the effective jail state.
- **Compile-time off-switch:** building with the `no-jail` cargo feature
  removes the jail (for trusted single-user builds).
- **Not covered by either off-switch:** the output path of
  `checkpoint-seal --session … --output=…`. That command writes a signed,
  unredacted session checkpoint package; its destination must lie under the
  project root or an explicit allow root (`allow_paths`, `extra_roots`,
  `LEAN_CTX_ALLOW_PATH`) in every build and with `path_jail = false` as well.
- **Removed:** the `LEAN_CTX_NO_JAIL=1` env var (≤ 3.7.3). It was replaced by
  the `path_jail = false` config key and the `no-jail` compile feature; setting
  the old env var has no effect on current versions.
- Home-level IDE config dirs are excluded from the jail's whitelist by default.
  Opt in with `allow_ide_config_dirs = true` (or `LEAN_CTX_ALLOW_IDE_DIRS=1`):
  the allow-list is **derived from the editor registry**, so it covers every
  supported editor — including non-dotfile layouts like VS Code
  (`~/Library/Application Support/Code/User`), Cline/Roo and JetBrains — and
  never drifts as editors are added. `~/.lean-ctx` is always allowed, and a
  config file that lives directly in `$HOME` never widens the jail to the whole
  home directory. `lean-ctx setup` asks once (informed consent) and the
  relaxation is audited by `lean-ctx doctor`. These dirs expose other agents'
  sessions and credentials.
