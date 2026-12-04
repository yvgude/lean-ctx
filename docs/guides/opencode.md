# OpenCode + lean-ctx Integration Guide

> **Status: local implementation reference — not a first-class LeanCTX
> integration promise.** Codex, Claude Code, and Cursor are the current
> first-class local setup paths. Verify this generic Attach wiring against the
> installed OpenCode version; compatibility alone is not a performance or
> evidence guarantee. See the [canonical positioning](../POSITIONING_CANONICAL.md)
> for current product scope and claim boundaries.

Complete guide to setting up and optimally using lean-ctx with OpenCode (open-source AI coding agent).

## Overview

| Property | Value |
| Integration mode | **Hybrid** (MCP reads + shell hooks) |
| Config file | `opencode.json` (project) or `~/.config/opencode/opencode.json` or `opencode.jsonc` (global) |
| Rules file | `~/.config/opencode/AGENTS.md` (shared, appended) |
| Setup command | `lean-ctx init --agent opencode` |
| Tool interception | None by default; native tools are set to `ask` only with `hook_mode = "replace"` — see [Tool Interception](#tool-interception-shadow_mode-and-replace-mode) |

## Quick Setup

```bash
# One command — configures MCP, rules, and shell hook
lean-ctx init --agent opencode

# Verify
lean-ctx doctor
```

lean-ctx auto-detects OpenCode by checking for `~/.config/opencode/`.

## Manual Setup

### Step 1: MCP Server Registration

lean-ctx configures OpenCode's MCP settings with the OpenCode-specific format:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "lean-ctx": {
      "type": "local",
      "command": ["lean-ctx"],
      "enabled": true,
      "codemode": false
    }
  }
}
```

> **Key differences from other agents**:
>
> - Uses `"type": "local"` instead of `"type": "stdio"`
> - `"command"` is an array `["lean-ctx"]` instead of a string
> - Uses `"environment"` instead of `"env"`
> - Has an `"enabled": true` field
> - Includes `"$schema"` for config validation
> - Has `"codemode": false` on OpenCode 2.x (see below)

If the config file already exists, lean-ctx merges the `lean-ctx` entry into the existing `mcp` object.

#### Code Mode (OpenCode 2.x)

OpenCode 2.x exposes MCP tools through Code Mode by default: the model sees
only part of a server's tools, as functions inside the `execute` tool, and
`ctx_read`, `ctx_search` and `ctx_patch` can be left out of that list. lean-ctx
therefore writes `"codemode": false` into its entry, so the `ctx_*` tools are
listed as normal tools.

- lean-ctx reads the installed version with `opencode --version` (the
  `opencode` on `PATH`, else `~/.opencode/bin/opencode`) and writes the key
  only for OpenCode 2.x or newer. OpenCode 1.x rejects the whole config when
  an MCP entry has this key. If the version cannot be read, the key is not
  written.
- An entry written by an older lean-ctx gets the key the next time you run
  `lean-ctx init --agent opencode` or `lean-ctx setup`.
- A `codemode` value you set yourself is kept. Set `"codemode": true` to
  keep the lean-ctx tools in Code Mode.

### Step 2: Rules (AGENTS.md)

OpenCode uses `~/.config/opencode/AGENTS.md` for global agent instructions. lean-ctx **appends** its rules (shared format — your existing content is preserved). The block maps OpenCode's built-in tools to the `ctx_*` tools; abridged:

```markdown
# Your existing OpenCode AGENTS.md content here

...

<!-- lean-ctx-rules -->
<!-- version: 13 -->

lean-ctx routing — the host's built-in tools map to:
• Read/cat -> ctx_read(path, mode)
• Grep -> ctx_search(pattern, path)
• Shell/bash -> ctx_shell(command)
• Glob/find -> ctx_glob(pattern)
• ls/find -> ctx_tree(path, depth)
This covers built-in file/search/shell tools only; other MCP servers keep their own jobs.

By task:
• Unfamiliar code -> ctx_compose (search + read + symbols in one call)
...
<!-- /lean-ctx-rules -->
```

The section between the markers is auto-managed. Your existing content above and below is preserved.

OpenCode gets this tool mapping even though `shadow_mode` is on by default.
The shorter shadow-mode block ("native read/search/shell calls auto-route to
ctx_*") is written only for hosts whose lean-ctx hooks do that routing, and
OpenCode has no such hooks. The lean-ctx MCP instructions follow the same rule,
so both describe the same tools.

### Step 3: Shell Hook

OpenCode has shell access. lean-ctx installs compression hooks:

```bash
lean-ctx init --global
```

## Tool Interception (`shadow_mode` and Replace mode)

OpenCode has no lean-ctx hooks, so nothing intercepts or reroutes its native
`read`, `grep`, `glob` and `bash` tools. The `ctx_*` tools come from the MCP
server, which is registered in every mode; the rules block and the MCP
instructions tell the agent to prefer them.

`shadow_mode` is on by default. For OpenCode it does not change
`opencode.json`: it only allows an explicit Replace mode to restrict the native
tools. Native tools are changed only with `hook_mode = "replace"`:

| Setting | Behaviour |
| --- | --- |
| `hook_mode` `auto` (default), `hybrid` or `mcp` | `ctx_*` tools are available via MCP; native `read`/`grep`/`glob`/`bash` are untouched. |
| `hook_mode = "replace"` (with `shadow_mode = true`, the default) | Native `read`/`grep`/`glob`/`bash` are set to **`ask`** in the `opencode.json` `permission` object. |
| `shadow_mode = false` | Every agent is capped at Hybrid: native tools are never restricted, even with `hook_mode = "replace"`. |

### What `ask` means in practice

lean-ctx writes `ask`, not `deny`: OpenCode drops a denied tool from the
request, and some providers (OpenCode Zen's free tier) reject a request whose
tool list lacks `bash` or `read` (#1864).

- **Interactive sessions:** every native `read`/`grep`/`glob`/`bash` call waits
  for your approval, so the agent tends to use the `ctx_*` tools.
- **Headless `opencode run --auto`:** `--auto` approves every permission that
  is not explicitly denied, `ask` included. Native tools stay fully usable
  there, and Replace mode changes nothing.

lean-ctx has no option to write `deny` for OpenCode instead of `ask`.

### Enabling Replace mode

```bash
lean-ctx config set hook_mode replace
lean-ctx init --agent opencode    # sets native tools to ask, registers MCP
```

This adds `"read": "ask"`, `"grep": "ask"`, `"glob": "ask"`, `"bash": "ask"`
to the `"permission"` object in `~/.config/opencode/opencode.json` (or
`opencode.jsonc`, if that is the file you have). `lean-ctx harden --hard` also
sets `hook_mode = "replace"`.

### Back to the default

```bash
lean-ctx config set hook_mode auto
lean-ctx init --agent opencode    # removes the ask entries, keeps MCP
```

Only the `ask` entries lean-ctx set on these four tools (and `deny` entries
written by releases before #1864) are removed — your other permission values
(e.g. `"edit": "allow"`, `"bash": {"rm *": "ask"}`) are preserved. The MCP
server also removes them when it starts and Replace mode is no longer chosen,
so an update through a package manager does not leave them behind.

### Rules injected in every mode

lean-ctx always injects the rules block with the tool mapping (see
[Step 2](#step-2-rules-agentsmd)). In Replace mode the native tools need
approval, so the rules are even more important.

### Permission inheritance

With `shadow_mode` on, permission inheritance skips the top-level
`read`/`grep`/`glob`/`bash` entries lean-ctx wrote, so the `ctx_*` tools are not
blocked by lean-ctx's own `ask` entries. Your own rules, such as
`"bash": {"rm *": "ask"}`, are still applied to the matching `ctx_*` calls.

## Multi-Model Workflow

OpenCode can connect to multiple providers. This guide describes the lean-ctx
integration points; available models, tokenization, context limits, caching,
usage reporting, and billing vary by provider and configuration.

### Small Context Windows (Local Models)

For a task that needs structure rather than full source, choose a narrower view:

```
# Structural views can reduce emitted source context
ctx_read("src/main.rs", "map")
ctx_read("src/lib.rs", "signatures")
```

### Large Context Windows (Cloud Models)

The same selection and cache mechanisms apply where supported:

```
# An eligible unchanged read may return a compact cache reference
ctx_read("src/main.rs", "full")

# Gather task-oriented project context
ctx_compose("implement user authentication")
```

## OpenCode-Specific Workflow

### Session Start

```
# 1. Fast project orientation
ctx_compose("your task description")

# 2. Understand project structure
ctx_tree("src/", 3)

# 3. Read key files in map mode
ctx_read("src/lib.rs", "map")
ctx_read("src/main.rs", "map")
```

### During Development

```
# Search efficiently
ctx_search("fn handle_request", "src/")
ctx_search(action="semantic", query="where is user validation?")

# Read files you'll edit
ctx_read("src/api/handler.rs", "full")

# After editing, verify changes
ctx_read("src/api/handler.rs", "diff")

# Check impact
ctx_graph("impact", "src/api/handler.rs")
```

### Session Documentation

```
# Record decisions
ctx_knowledge(action="remember", category="decision", content="Using SQLx for async database access")

# Track progress
ctx_session(action="task", value="Database layer implementation [40%]")

# Compress when context grows
ctx_compress
```

## Project-Level Configuration

### opencode.json

Each project can have its own `opencode.json` with lean-ctx MCP config:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "lean-ctx": {
      "type": "local",
      "command": ["lean-ctx"],
      "enabled": true,
      "codemode": false
    }
  }
}
```

Leave out `"codemode": false` on OpenCode 1.x, which rejects the key
(see [Code Mode](#code-mode-opencode-2x)).

### Project-Level .lean-ctx.toml

```toml
# .lean-ctx.toml (project root)
shell_activation = "always"
```

### AGENTS.md (Project-Level)

OpenCode also reads `AGENTS.md` in the project root. You can add project-specific lean-ctx instructions there manually.

## Advanced Features

### Context-Aware Tool Selection

OpenCode can use lean-ctx's full tool suite:

```
# Code intelligence
ctx_callgraph(action="callers", symbol="handle_request")  # Call graph analysis
ctx_search(action="symbol", name="User")  # Find the definition
ctx_search("User", "src/")  # Find all references

# Architecture analysis
ctx_graph(action="diagram", kind="deps")  # Dependency diagram (Mermaid)
ctx_graph(action="impact", path="src/models/user.rs")  # Blast radius analysis

# Context packages
ctx_pack("create", "feature-auth")  # Bundle context for sharing
```

### Multi-Agent Handoff

If using OpenCode in a multi-agent setup:

```
# Agent 1: research phase
ctx_knowledge(action="remember", category="insight", content="Auth module uses JWT with HS256")
ctx_agent(action="handoff", target="agent-2", context="Implement the auth refactor")

# Agent 2: implementation phase
ctx_agent(action="sync")  # Receives Agent 1's context
```

## Context measurement

`map`, `signatures`, focused search, and supported shell summaries can reduce
the context emitted for a task. The result depends on the file, mode, command,
integration, provider route, and recovery behavior.

`lean-ctx gain --live` and `lean-ctx benchmark report .` show local token and
cost estimates for activity they observe. Provider-reported usage is available
only for supported routed paths that record it; local estimates do not
establish invoice savings or answer quality.

## Troubleshooting

### MCP server not connecting

```bash
# Check config file
cat ~/.config/opencode/opencode.json | python3 -m json.tool

# Verify lean-ctx entry format
# Must have: "type": "local", "command": ["lean-ctx"], "enabled": true
# On OpenCode 2.x also: "codemode": false

# Test MCP server
echo '{"jsonrpc":"2.0","method":"initialize","params":{"capabilities":{}},"id":1}' | lean-ctx mcp

# Re-run setup
lean-ctx init --agent opencode
```

### Rules not appearing

```bash
# Check AGENTS.md
cat ~/.config/opencode/AGENTS.md

# Look for lean-ctx section
grep "lean-ctx" ~/.config/opencode/AGENTS.md

# Re-inject rules
lean-ctx setup
```

### "enabled" field missing

OpenCode requires `"enabled": true` in the MCP config. If tools aren't available:

```bash
# Re-run setup to ensure correct format
lean-ctx init --agent opencode
```

### `ctx_read` / `ctx_search` missing on OpenCode 2.x

If the system prompt lists lean-ctx under "Code Mode tools" (for example
`lean-ctx (11 tools, 8 shown)`), the entry has no `"codemode": false`:

```bash
opencode --version                  # must print 2.x
lean-ctx init --agent opencode      # adds "codemode": false
```

If `opencode` is not on `PATH` (and not at `~/.opencode/bin/opencode`),
lean-ctx cannot read the version and leaves the key out; add
`"codemode": false` to the `lean-ctx` entry yourself. Do not add it on
OpenCode 1.x, which rejects the config.

### Shell hook not active

```bash
echo $LEAN_CTX_ACTIVE  # Should show "1" or similar

# Re-install
lean-ctx init --global
exec $SHELL
```

### OpenCode not finding lean-ctx binary

```bash
# Check PATH
which lean-ctx

# If installed via cargo
export PATH="$HOME/.cargo/bin:$PATH"

# If installed via npm
export PATH="$HOME/.npm-global/bin:$PATH"

# Then re-setup
lean-ctx init --agent opencode
```

## Further Reading

- [lean-ctx Tools Reference](https://leanctx.com/docs/tools/)
- [CLI Reference](https://leanctx.com/docs/cli-reference/)
- [OpenCode Documentation](https://opencode.ai/docs)
- [MCP Protocol](https://modelcontextprotocol.io/)
