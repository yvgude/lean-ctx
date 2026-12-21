import type {
  AgentToolResult,
  BashToolDetails,
  ExecOptions,
  ExtensionAPI,
  ReadToolDetails,
} from "@earendil-works/pi-coding-agent";
import {
  createBashToolDefinition,
  createFindToolDefinition,
  createGrepToolDefinition,
  createLsToolDefinition,
  createReadToolDefinition,
  DEFAULT_MAX_LINES,
  getLanguageFromPath,
  highlightCode,
  isEditToolResult,
  isWriteToolResult,
  truncateHead,
} from "@earendil-works/pi-coding-agent";
import { Text } from "@earendil-works/pi-tui";
import { Type } from "typebox";
import { existsSync, readFileSync } from "node:fs";
import { readFile, stat } from "node:fs/promises";
import { extname, resolve } from "node:path";
import { homedir, platform } from "node:os";
import { McpBridge } from "./mcp-bridge.js";
import {
  createMcpSchemaCacheKey,
  identifyBinary,
  identifyToolSurfaceConfiguration,
  loadMcpSchemaCache,
  MCP_ENGINE_VERSION,
  mcpSchemaCachePath,
  PI_EXTENSION_VERSION,
  toolSurfaceEnvironment,
  writeMcpSchemaCache,
} from "./mcp-cache.js";
import {
  hasRecordedLoadout,
  loadPiConfig,
  planOwnToolRestore,
  planSessionTools,
  resolvePiShellPath,
  resolveSuppressedBuiltins,
} from "./config.js";
import { posixSafeEnv } from "./env.js";
import { classifySearchExit, innerTimeoutEnv, resolveGrepProgram, sanitizeExtraEnv } from "./exec-result.js";
import { withFooter } from "./footer.js";
import { notifyLensRead } from "./lens-read-bridge.js";
import { lastReadFallback, readViaBridge } from "./bridge-read.js";
import { boundReadOutput, READ_OUTPUT_MAX_BYTES, READ_OUTPUT_MAX_LINES } from "./read-output.js";
import {
  agentsRulesBlockPresent,
  GUIDANCE_CUSTOM_TYPE,
  guidanceNote,
  hasGuidanceNote,
  preferGuidelines,
  skillsSectionFallback,
} from "./guidance.js";

const BRIDGE_STARTUP_TIMEOUT_MS = 10_000;

const CODE_EXTENSIONS = new Set([
  ".rs", ".ts", ".tsx", ".js", ".jsx", ".php", ".py", ".go",
  ".java", ".c", ".cc", ".cpp", ".cxx", ".cs", ".kt", ".swift", ".rb",
  ".vue", ".svelte", ".astro", ".html", ".css", ".scss", ".sass", ".less",
  ".lua", ".zig", ".nim", ".ex", ".exs", ".erl", ".hs", ".ml", ".mli",
  ".r", ".jl", ".dart", ".scala", ".groovy", ".pl", ".pm", ".sh", ".bash",
  ".zsh", ".fish", ".ps1", ".bat", ".cmd", ".sql", ".graphql", ".gql",
  ".proto", ".thrift", ".tf", ".hcl", ".nix", ".dhall",
]);

const FULL_READ_EXTENSIONS = new Set([
  ".md", ".txt", ".json", ".json5", ".yaml", ".yml", ".toml",
  ".env", ".ini", ".xml", ".lock",
]);

const IMAGE_EXTENSIONS = new Set([".png", ".jpg", ".jpeg", ".gif", ".webp"]);
const CODE_FULL_READ_MAX_BYTES = 8 * 1024;
const CODE_SIGNATURES_MIN_BYTES = 96 * 1024;

// Which Pi builtins to suppress is resolved by resolveSuppressedBuiltins (in
// config.ts, unit-tested). Settings resolve from (most explicit first):
// LEAN_CTX_PI_* env vars, then ~/.pi/agent/extensions/pi-lean-ctx/config.json,
// then defaults (issue #344).
//   mode "additive" (default) — keep Pi builtins, add ctx_* alongside
//   mode "replace"            — disable Pi builtins, only expose ctx_*
const PI_CONFIG = loadPiConfig();
const PI_MODE = PI_CONFIG.mode;
// Max bytes constant for truncation warnings (same as Pi's DEFAULT_MAX_BYTES)
const DEFAULT_MAX_BYTES = 8192;

const readModeSchema = Type.Union([
  Type.Literal("auto"),
  Type.Literal("full"),
  Type.Literal("full-compact"),
  Type.Literal("anchored"),
  Type.Literal("diff"),
  Type.Literal("raw"),
  Type.Literal("map"),
  Type.Literal("signatures"),
  Type.Literal("reference"),
  Type.Literal("task"),
  Type.String({ description: "lines:N-M window (e.g. lines:5-20)" }),
], { description: "Override auto-selection: full=complete(≤turn budget; raw=true beyond) anchored=full+anchors(edit via ctx_patch) diff=git-delta map=structure signatures=API raw=exact-bytes lines:N-M=window auto=smart(default)" });

// Kept field-compatible with the canonical MCP `ctx_read` schema (registry in
// rust/crates/lean-ctx-server/src/tools/registered/ctx_read.rs) so the tool looks identical across
// harnesses: Codex sees `start_line`/`fresh`, Pi must too (GH #432). `offset` is
// the historical Pi alias for `start_line`; both are accepted.
const readSchema = Type.Object({
  path: Type.String({ description: "Path to the file to read (relative or absolute)" }),
  mode: Type.Optional(readModeSchema),
  start_line: Type.Optional(Type.Number({ description: "1-based line to start reading from (alias: offset)" })),
  offset: Type.Optional(Type.Number({ description: "Alias for start_line — 1-based line to start reading from" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of lines to read" })),
  fresh: Type.Optional(Type.Boolean({ description: "Force a fresh disk re-read, bypassing the session cache" })),
});

// `path` is REQUIRED on ls/find/grep (#395): with an optional path these tools
// silently fell back to the extension's cwd — an agent working in a different
// directory got results from the wrong tree and was derailed. Forcing the
// parameter makes the scope an explicit, visible part of every call.
const lsSchema = Type.Object({
  path: Type.String({ description: "Directory to list. Pass the directory you are working in — there is no cwd fallback." }),
  limit: Type.Optional(Type.Number({ description: "Maximum number of entries to return (default: 500)" })),
});

const findSchema = Type.Object({
  pattern: Type.String({ description: "Glob pattern to match files" }),
  path: Type.String({ description: "Directory to search in. Pass the directory you are working in — there is no cwd fallback." }),
  limit: Type.Optional(Type.Number({ description: "Maximum number of results (default: 1000)" })),
});

/**
 * Per-line budget for `ctx_grep` results, in bytes.
 *
 * #1650: `limit` bounds how many matches return, not how wide each one is, and
 * the 512 KB output cap sits far above any single line — so one minified JSON
 * line answered a `limit: 1` search with ~100 KB. 400 bytes comfortably fits a
 * real source line while keeping a minified blob from filling the window; the
 * `maxLineChars` parameter raises it, and `0` removes the bound entirely.
 */
const DEFAULT_GREP_MAX_LINE_CHARS = 400;

const grepSchema = Type.Object({
  pattern: Type.String({ description: "Search pattern (regex or literal string)" }),
  path: Type.String({ description: "Directory or file to search. Pass the directory you are working in — there is no cwd fallback." }),
  glob: Type.Optional(Type.String({ description: "Filter files by glob pattern, e.g. '*.ts'" })),
  ignoreCase: Type.Optional(Type.Boolean({ description: "Case-insensitive search (default: false)" })),
  literal: Type.Optional(Type.Boolean({ description: "Treat pattern as literal string (default: false)" })),
  context: Type.Optional(Type.Number({ description: "Lines of context around each match (default: 0)" })),
  limit: Type.Optional(Type.Number({ description: "Maximum number of matches (default: 100)" })),
  maxLineChars: Type.Optional(
    Type.Number({
      description:
        "Per-line budget in bytes (default: 400, 0 = unlimited). Longer matching lines are previewed up to the budget; re-read the full line with ctx_read(path, mode=\"lines:N-N\").",
    }),
  ),
});

const leanCtxSchema = Type.Object({
  args: Type.Array(
    Type.String({
      description:
        "Arguments after 'lean-ctx'. Example: ['overview'] or ['knowledge','recall','Pi']",
    }),
  ),
});

// Host bash tools reject environment names outside the POSIX identifier
// shape, which Windows' `ProgramFiles(x86)` violates (#1799). See `env.ts`
// for why the filter sits at this boundary and not in `leanCtxEnv`.
function shellQuote(value: string): string {
  if (!value) return "''";
  if (/^[A-Za-z0-9_./=:@,+%^-]+$/.test(value)) return value;
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

// Environment for every lean-ctx subprocess: config.json `env` overrides
// (lowest precedence) < the caller's env < the flags lean-ctx must always see.
function leanCtxEnv(base: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  return {
    ...PI_CONFIG.forwardedEnv,
    ...base,
    LEAN_CTX_COMPRESS: "1",
    LEAN_CTX_SAVINGS_FOOTER: "always",
  };
}

function resolveBinary(): string {
  const envBin = process.env.LEAN_CTX_BIN;
  if (envBin && existsSync(envBin)) return envBin;
  if (PI_CONFIG.binaryOverride && existsSync(PI_CONFIG.binaryOverride)) {
    return PI_CONFIG.binaryOverride;
  }

  const home = homedir();
  const isWin = platform() === "win32";
  const candidates = isWin
    ? [
        resolve(home, ".cargo", "bin", "lean-ctx.exe"),
        resolve(home, "AppData", "Local", "lean-ctx", "lean-ctx.exe"),
      ]
    : [
        resolve(home, ".cargo", "bin", "lean-ctx"),
        resolve(home, ".local", "bin", "lean-ctx"),
        "/usr/local/bin/lean-ctx",
      ];

  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }

  return "lean-ctx";
}

function normalizePathArg(path: string): string {
  return path.startsWith("@") ? path.slice(1) : path;
}

async function chooseReadMode(path: string): Promise<"full" | "map" | "signatures"> {
  const ext = extname(path).toLowerCase();
  if (FULL_READ_EXTENSIONS.has(ext)) return "full";

  const fileStat = await stat(path);
  const size = fileStat.size;

  if (!CODE_EXTENSIONS.has(ext)) return size > 48 * 1024 ? "map" : "full";
  if (size >= CODE_SIGNATURES_MIN_BYTES) return "signatures";
  if (size >= CODE_FULL_READ_MAX_BYTES) return "map";
  return "full";
}

async function readSlice(path: string, offset?: number, limit?: number) {
  const content = await readFile(path, "utf8");
  const lines = content.split("\n");
  const startLine = offset ? Math.max(0, offset - 1) : 0;
  const endLine = limit ? startLine + limit : lines.length;
  const selected = lines.slice(startLine, endLine).join("\n");
  const truncation = truncateHead(selected, {
    maxLines: DEFAULT_MAX_LINES,
    maxBytes: DEFAULT_MAX_BYTES,
  });
  return { text: truncation.content, lines: lines.length, truncated: truncation.truncated };
}

// #2138: every successful ctx_read text result passes Pi's read limits. The
// one-shot CLI read has no turn budget, so without this a CLI-only session
// handed multi-megabyte reads to the model. Results within the limits keep
// their text and details unchanged.
function boundedReadResult(text: string, details: Record<string, unknown>, sourceText?: string) {
  const bounded = boundReadOutput(text, { sourceText });
  return {
    content: [{ type: "text" as const, text: bounded.text }],
    details: bounded.truncation ? { ...details, truncation: bounded.truncation } : details,
  };
}

function replaceTabs(text: string) {
  return text.replace(/\t/g, "    ");
}

function trimTrailingEmpty(lines: string[]) {
  let end = lines.length;
  while (end > 0 && lines[end - 1] === "") end--;
  return lines.slice(0, end);
}

function splitFooter(text: string) {
  const normalized = text.replace(/\r\n/g, "\n").trimEnd();
  const match = normalized.match(/\n\n(Compressed \d+ → \d+ tokens \((?:-?\d+|0)%\))$/);
  if (!match) return { body: normalized, footer: undefined as string | undefined };
  return { body: normalized.slice(0, -match[0].length), footer: match[1] };
}

function isMcpAdapterConfigured(): boolean {
  const home = homedir();
  const mcpConfigPaths = [
    resolve(home, ".pi", "agent", "mcp.json"),
    resolve(process.cwd(), ".pi", "mcp.json"),
  ];

  for (const configPath of mcpConfigPaths) {
    if (!existsSync(configPath)) continue;
    try {
      const content = readFileSync(configPath, "utf8");
      const json = JSON.parse(content);
      const servers = json?.mcpServers ?? {};
      if ("lean-ctx" in servers) return true;
    } catch {
      continue;
    }
  }
  return false;
}

async function execLeanCtx(pi: ExtensionAPI, args: string[], options?: ExecOptions) {
  if (options?.signal?.aborted) {
    throw new Error("lean-ctx command interrupted by host.");
  }
  const bin = resolveBinary();
  const result = await pi.exec(bin, args, options);
  if (options?.signal?.aborted || result.killed) {
    throw new Error("lean-ctx command interrupted by host.");
  }
  if (result.code !== 0) {
    const msg = (result.stderr || result.stdout || `lean-ctx failed: ${args.join(" ")}`).trim();
    throw new Error(msg);
  }
  return result.stdout;
}

export default async function (pi: ExtensionAPI) {
  // pi.exec()'s ExecOptions carries no `env`, so lean-ctx subprocesses inherit
  // THIS process's environment. Seed it once with the config.json `env` overrides
  // (issue #344) plus the flags lean-ctx must always see, so every path — pi.exec,
  // the bash spawnHook, and the MCP bridge — shares one environment. An explicitly
  // set environment variable always wins over the config file.
  for (const [key, value] of Object.entries(PI_CONFIG.forwardedEnv)) {
    if (process.env[key] === undefined) process.env[key] = value;
  }
  process.env.LEAN_CTX_COMPRESS = "1";
  process.env.LEAN_CTX_SAVINGS_FOOTER ??= "always";

  // Defer setActiveTools to session_start — runtime actions aren't available
  // during extension load. Which Pi builtins to suppress:
  //   - "replace" mode → all five (read/bash/ls/find/grep): expose only ctx_*.
  //   - "additive" + routeShell → just `bash`: route shell through ctx_shell so
  //     build/test output is compressed and metered, while the read/list/search
  //     builtins stay available next to ctx_*. Without this, an agent offered
  //     both `bash` and `ctx_shell` picks the uncompressed native `bash` (the R1
  //     finding: 102 bash / 0 ctx_shell), so the heaviest addressable surface in
  //     a fix task — make/reproducer/test logs — never reaches the compressor.
  //   - "additive" without routeShell → suppress nothing (keep Pi builtins).
  const suppressedBuiltins = resolveSuppressedBuiltins(PI_MODE, PI_CONFIG.routeShell);

  // Tools this extension actually registered: the local ctx_* tools (filled by
  // registerTool below) plus the bridge's MCP tools, read when a session starts.
  const registeredOwnTools = new Set<string>();
  // Declared up-front so the session_start and ctx_read handlers can reach the
  // embedded bridge once it exists (it is created at the end of this function).
  let mcpBridge: McpBridge | null = null;

  // Resumed sessions (#2348): Pi restores the transcript's recorded loadout, and
  // a transcript that lost every lean-ctx tool would resume without any of them
  // (and, with routeShell, without a shell). Put them back before the builtin
  // suppression below decides, so it sees the replacements as active.
  // Trade-off: a loadout without any lean-ctx tool is treated as lost, so turning
  // all of them off in Pi's tool selector lasts only until the next resume or
  // /reload. To drop tools for good, use `disableTools` / LEAN_CTX_PI_DISABLE_TOOLS.
  pi.on("session_start", (_event, ctx) => {
    try {
      const own = [...registeredOwnTools, ...(mcpBridge?.getStatus().toolNames ?? [])];
      const active = pi.getActiveTools();
      const restore = planOwnToolRestore(
        active,
        own,
        hasRecordedLoadout(ctx.sessionManager.getBranch()),
      );
      if (restore.length === 0) return;
      pi.setActiveTools([...active, ...restore]);
      // Pi ignores names outside the session's allowlist; report only real changes.
      const before = new Set(active);
      const added = pi.getActiveTools().filter((name) => !before.has(name)).length;
      if (added === 0) return;
      const message =
        `[pi-lean-ctx] Re-activated ${added} lean-ctx tools this resumed session had lost.`;
      if (ctx.hasUI) ctx.ui.notify(message, "info");
      else console.error(message);
    } catch {
      // A host without these APIs keeps its restored tool set.
    }
  });

  // Per session (#2327): a builtin leaves only when its ctx_* replacement is
  // active in that same session. A subagent whose allowlist names only Pi
  // builtins keeps its natives instead of keeping edit/write without any read.
  if (suppressedBuiltins.size > 0) {
    pi.on("session_start", (_event, ctx) => {
      const plan = planSessionTools(pi.getActiveTools(), suppressedBuiltins);
      if (plan.suppressed.length > 0) pi.setActiveTools(plan.activeTools);
      if (plan.kept.length > 0) {
        const message =
          `[pi-lean-ctx] Kept native ${plan.kept.join(", ")}: the ctx_* replacement is not active in this session.`;
        try {
          if (ctx.hasUI) ctx.ui.notify(message, "warning");
          else console.error(message);
        } catch {
          console.error(message);
        }
      }
    });
  }

  // Default guidance (additive): every builtin stays registered. Registered
  // after the suppression handler so getActiveTools() already reflects it.
  // The note goes out once per session transcript — a resumed, forked or
  // reloaded session already carries it — and waits for the next user prompt
  // instead of starting a turn.
  const prefer = (tool: Parameters<typeof preferGuidelines>[0]) =>
    preferGuidelines(tool, PI_CONFIG.guidance, suppressedBuiltins);
  if (PI_CONFIG.guidance) {
    pi.on("session_start", (_event, ctx) => {
      try {
        if (hasGuidanceNote(ctx.sessionManager.getBranch())) return;
        // One rules channel per host (A3): when `lean-ctx setup` put the rules
        // block into Pi's AGENTS.md, that block already steers the agent.
        if (agentsRulesBlockPresent(process.env, homedir())) return;
        const note = guidanceNote(pi.getActiveTools());
        if (!note) return;
        pi.sendMessage(
          { customType: GUIDANCE_CUSTOM_TYPE, content: note, display: false },
          { deliverAs: "nextTurn" },
        );
      } catch {
        // Guidance is best-effort; a host without these APIs keeps working.
      }
    });
  }

  // Pi drops its <skills> prompt section when neither `read` nor `bash` is
  // selected, which is always the case in replace mode (#2260). Put it back,
  // naming ctx_read as the loader. A no-op whenever Pi renders it itself.
  pi.on("before_agent_start", (event) => {
    try {
      const options = event.systemPromptOptions;
      if (!options?.sections) return;
      const section = skillsSectionFallback(options);
      if (section) options.sections.skills = section;
    } catch {
      // Best-effort; an older Pi without systemPromptOptions keeps working.
    }
  });

  // ── Collision-safe registration (#359) ───────────────────────────────────
  // lean-ctx must coexist with other Pi extensions (AFT, magic-context). If a
  // tool name is already claimed, skip it with a warning instead of letting the
  // whole agent crash on load. Users can also hand a name to another extension
  // via LEAN_CTX_PI_DISABLE_TOOLS / config.json `disableTools`. All ctx_* tools
  // below register through this wrapper instead of pi.registerTool directly.
  const skippedExtensionTools: string[] = [];
  const disabledExtensionTools: string[] = [];
  // The exact set of tool names this extension owns locally (CLI-first
  // replacements). Handed to the embedded bridge so it skips precisely these
  // MCP namesakes and can never suppress a tool without a local replacement —
  // the root cause of #409. Recorded for every name we manage, so the set
  // tracks the registrations automatically instead of a hand-maintained list.
  const localToolNames = new Set<string>();
  const registerTool = ((def: { name?: unknown }): void => {
    const name = typeof def.name === "string" ? def.name : String(def.name);
    localToolNames.add(name);
    if (PI_CONFIG.disabledTools.has(name.toLowerCase())) {
      disabledExtensionTools.push(name);
      return;
    }
    try {
      (pi.registerTool as (d: unknown) => void)(def);
      registeredOwnTools.add(name);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      skippedExtensionTools.push(name);
      console.error(
        `[pi-lean-ctx] Skipped tool "${name}" — already registered elsewhere? (${msg})`,
      );
    }
  }) as unknown as ExtensionAPI["registerTool"];

  const shellPath = resolvePiShellPath();
  const leanCtxSpawnHook =
    (extra: Record<string, string>, timeoutSecs?: number) =>
    ({ command, cwd, env }: { command: string; cwd: string; env: NodeJS.ProcessEnv }) => {
      const bin = resolveBinary();
      // #1833: the per-call timeout reaches Pi's bash tool only; `lean-ctx -c`
      // would stop the command at its own 120 s default without this.
      const timeoutEnv = innerTimeoutEnv(timeoutSecs, { ...PI_CONFIG.forwardedEnv, ...env });
      return {
        command: `${shellQuote(bin)} -c ${shellQuote(command)}`,
        cwd,
        // Caller-supplied `env` (#1761) sits above the inherited environment
        // and below the flags lean-ctx must always see; `lean-ctx -c` passes
        // its environment through to the command, so this is the same
        // channel the MCP `env` parameter uses. The result is filtered to
        // names the host will accept (#1799); doing it last covers every
        // source `leanCtxEnv` merges, including config-supplied `forwardedEnv`.
        env: posixSafeEnv(leanCtxEnv({ ...env, ...extra, ...timeoutEnv })),
      };
    };
  const baseBashTool = createBashToolDefinition(process.cwd(), {
    shellPath,
    spawnHook: leanCtxSpawnHook({}),
  });

  const rawBash = createBashToolDefinition(process.cwd(), { shellPath });

  // #1761: the CLI rejects inline overrides like `GIT_EDITOR=true git …` and
  // recommends `ctx_shell(command=…, env={…})`. The spawn hook of a tool
  // definition is fixed per definition and calls may interleave, so a call
  // that carries `env` or a `timeout` gets its own definition instead of a
  // shared mutable slot.
  const bashToolWithEnv = (extra: Record<string, string>, raw: boolean, timeoutSecs?: number) =>
    raw
      ? createBashToolDefinition(process.cwd(), {
          shellPath,
          // `raw` bypasses lean-ctx entirely but still spawns through the
          // host's bash tool, so it needs the same name filter (#1799).
          spawnHook: ({ command, cwd, env }) => ({
            command,
            cwd,
            env: posixSafeEnv({ ...env, ...extra }),
          }),
        })
      : createBashToolDefinition(process.cwd(), {
          shellPath,
          spawnHook: leanCtxSpawnHook(extra, timeoutSecs),
        });

  const bashSchemaWithRaw = Type.Object({
    command: Type.String({ description: "Bash command to execute" }),
    timeout: Type.Optional(Type.Number({ description: "Timeout in seconds to prevent hanging commands" })),
    raw: Type.Optional(Type.Boolean({ description: "Exact bytes, uncompressed; only for diffs to apply, hashes, encoded output. For large logs narrow the command instead." })),
    env: Type.Optional(
      Type.Record(Type.String(), Type.String(), {
        description:
          "Extra environment variables for the command, e.g. {\"GIT_EDITOR\": \"true\"}. "
          + "Use this instead of inline VAR=value prefixes, which the shell policy rejects "
          + "for binary-redirecting variables. Protected keys (PATH, LD_*, LEAN_CTX_*, …) are ignored.",
      }),
    ),
  });

  // ── ctx_shell (replaces bash) ─────────────────────────────────────────
  registerTool({
    name: "ctx_shell",
    label: "ctx_shell",
    description:
      "Run shell commands. Prefer over native Bash/shell (auto-compressed output). "
      + "Runs the system POSIX shell ($SHELL, sh/bash-compatible) non-login, non-interactive "
      + "and profile-free: no .bash_profile/.zshrc/rc files are sourced, so behavior is "
      + "deterministic regardless of user shell config. "
      + "IMPORTANT: Do NOT use ctx_shell to read files (cat/head/tail) — use ctx_read instead. "
      + "Do NOT use ctx_shell for grep/find/ls — use ctx_grep, ctx_find, ctx_ls. "
      + "Set raw=true to skip compression when exact output matters. "
      + "Use timeout (seconds) to prevent hanging commands.",
    promptSnippet: "Run shell commands (not for file reading — use ctx_read)",
    promptGuidelines: [
      "Use ctx_shell only for commands with side effects: build, test, install, git, run scripts.",
      ...prefer("ctx_shell"),
    ],
    parameters: bashSchemaWithRaw,
    renderCall(args, theme) {
      // Render with an explicit `ctx_shell` label instead of delegating to Pi's
      // bash renderer, whose bare `$` prefix made the call look like a native
      // bash shell and obscured that this is lean-ctx's profile-free shell (#451).
      const command = typeof args.command === "string" ? args.command : "";
      return new Text(
        theme.fg("toolTitle", theme.bold("ctx_shell ")) + theme.fg("text", command),
        0,
        0,
      );
    },
    renderResult(result, options, theme, context) {
      // ctx_shell wraps Pi's bash tool; its renderer is typed for BashToolDetails,
      // while our result adds compression stats on top of the same shape.
      return baseBashTool.renderResult
        ? baseBashTool.renderResult(
            result as AgentToolResult<BashToolDetails | undefined>,
            options,
            theme,
            context,
          )
        : (context.lastComponent ?? new Text("", 0, 0));
    },
    async execute(toolCallId, params, signal, onUpdate, ctx) {
      const isRaw = !!params.raw;
      const toolParams = { command: params.command, timeout: params.timeout };
      const extraEnv = sanitizeExtraEnv(params.env);
      const hasExtraEnv = Object.keys(extraEnv.accepted).length > 0;
      // `raw` never runs `lean-ctx -c`, so only Pi's own timeout applies there.
      const innerTimeout = !isRaw && params.timeout !== undefined ? params.timeout : undefined;
      const tool = hasExtraEnv || innerTimeout !== undefined
        ? bashToolWithEnv(extraEnv.accepted, isRaw, innerTimeout)
        : isRaw
          ? rawBash
          : baseBashTool;
      const ignoredNote =
        extraEnv.rejected.length > 0
          ? `\n[ctx_shell: env keys ignored (protected): ${extraEnv.rejected.join(", ")}]`
          : "";
      try {
        const result = await tool.execute(toolCallId, toolParams, signal, onUpdate, ctx);
        const text = result.content?.[0]?.type === "text" ? result.content[0].text : "";
        if (isRaw) {
          return { ...result, content: [{ type: "text", text: text + ignoredNote }], details: { raw: true } };
        }
        const decorated = withFooter(text, { always: true });
        return {
          ...result,
          content: [{ type: "text", text: decorated.text + ignoredNote }],
          details: { ...(result.details ?? {}), compression: decorated.stats },
        };
      } catch (error) {
        if (error instanceof Error) {
          if (isRaw) throw error;
          const decorated = withFooter(error.message, { always: true });
          throw new Error(decorated.text);
        }
        throw error;
      }
    },
  });

  // ── ctx_read (replaces read) ──────────────────────────────────────────
  const nativeReadTool = createReadToolDefinition(process.cwd());

  registerTool({
    name: "ctx_read",
    label: "ctx_read",
    description:
      "Read a file. Prefer over native Read/cat/head/tail (cached, compressed). "
      + "Unchanged re-reads cost ~13 tokens. "
      + "Auto-selects mode: configs (.yaml/.json/.toml/.env) are always full-read. "
      + "Code files: full (<8KB), map (8-96KB), signatures (>96KB). "
      + "Add mode=full to get complete file content. "
      + "Use offset and limit to read specific line ranges. "
      + `Output is capped at ${READ_OUTPUT_MAX_LINES} lines or ${READ_OUTPUT_MAX_BYTES / 1024}KB per result; `
      + "a truncated result says how to read the rest.",
    promptSnippet: "Read file contents (always use instead of cat)",
    promptGuidelines: [
      "Use ctx_read to inspect file contents instead of cat or less.",
      "Use mode=full if you need the complete file content.",
      ...prefer("ctx_read"),
    ],
    parameters: readSchema,
    renderCall(args, theme, context) {
      return nativeReadTool.renderCall
        ? nativeReadTool.renderCall(args, theme, context)
        : (context.lastComponent ?? new Text("", 0, 0));
    },
    renderResult(result, options, theme, context) {
      if (result.content.some((block) => block.type === "image")) {
        // Reuse Pi's read renderer for images; its detail type is ReadToolDetails.
        return nativeReadTool.renderResult
          ? nativeReadTool.renderResult(
              result as AgentToolResult<ReadToolDetails | undefined>,
              options,
              theme,
              context,
            )
          : (context.lastComponent ?? new Text("", 0, 0));
      }

      const textBlock = result.content.find((block) => block.type === "text");
      const rawText = textBlock?.type === "text" ? textBlock.text : "";
      const { body, footer } = splitFooter(rawText);
      const rawPath = typeof context.args?.path === "string" ? context.args.path : undefined;
      const lang = rawPath ? getLanguageFromPath(rawPath) : undefined;
      const renderedLines = lang ? highlightCode(replaceTabs(body), lang) : body.split("\n");
      const lines = trimTrailingEmpty(renderedLines);
      const maxLines = options.expanded ? lines.length : 10;
      const displayLines = lines.slice(0, maxLines);
      const remaining = lines.length - maxLines;

      let text = `\n${displayLines
        .map((line) => (lang ? replaceTabs(line) : theme.fg("toolOutput", replaceTabs(line))))
        .join("\n")}`;

      if (remaining > 0) {
        text += `${theme.fg("muted", `\n... (${remaining} more lines, ctrl+o to expand)`)}`;
      }

      const truncation = (result.details as Record<string, unknown> | undefined)?.truncation as
        | { truncated?: boolean; firstLineExceedsLimit?: boolean; truncatedBy?: string; outputLines?: number; totalLines?: number; maxLines?: number; maxBytes?: number }
        | undefined;
      if (truncation?.truncated) {
        if (truncation.firstLineExceedsLimit) {
          text += `\n${theme.fg("warning", `[First line exceeds ${Math.round((truncation.maxBytes ?? 8192) / 1024)}KB limit]`)}`;
        } else if (truncation.truncatedBy === "lines") {
          text += `\n${theme.fg("warning", `[Truncated: ${truncation.outputLines} of ${truncation.totalLines} lines]`)}`;
        } else {
          text += `\n${theme.fg("warning", `[Truncated: ${truncation.outputLines} lines (${Math.round((truncation.maxBytes ?? 8192) / 1024)}KB limit)]`)}`;
        }
      }

      if (footer) {
        text += `\n\n${theme.fg("muted", footer)}`;
      }

      // setText only exists on Text; lastComponent is the wider Component type.
      const component = context.lastComponent instanceof Text
        ? context.lastComponent
        : new Text("", 0, 0);
      component.setText(text);
      return component;
    },
    async execute(_toolCallId, params, signal, onUpdate, ctx) {
      const requestedPath = normalizePathArg(params.path);
      const absolutePath = resolve(ctx.cwd, requestedPath);

      // `start_line` is the canonical name; `offset` is the historical Pi alias
      // (GH #432). `fresh` forces a disk re-read past the session cache.
      const startOffset = params.offset ?? params.start_line;
      const forceFresh = params.fresh === true;

      if (startOffset !== undefined || params.limit !== undefined) {
        const startLine = startOffset ?? 1;
        const endLine = params.limit ? startLine + params.limit - 1 : 999999;
        const mode = `lines:${startLine}-${endLine}`;
        // Route line-range reads through the bridge too, so re-reading the same
        // slice hits the session cache instead of re-spawning a CLI per call (#361).
        // The file is read outside the bridge call: a missing path is the
        // tool's error for the transcript, not a bridge failure (#2256).
        const bridgedText = await readViaBridge(mcpBridge, { path: absolutePath, mode, ...(forceFresh ? { fresh: true } : {}) }, signal);
        if (bridgedText !== undefined) {
          const originalSlice = await readSlice(absolutePath, startOffset, params.limit);
          const decorated = withFooter(bridgedText, { originalText: originalSlice.text, always: true, preferEstimate: true, suppressIfNoSaving: true });
          notifyLensRead(absolutePath, startOffset, params.limit);
          return boundedReadResult(decorated.text, { path: absolutePath, lines: originalSlice.lines, source: "lean-ctx-bridge", mode, compression: decorated.stats });
        }
        const args = ["read", absolutePath, "-m", mode, ...(forceFresh ? ["--fresh"] : [])];
        try {
          const output = await execLeanCtx(pi, args, { signal });
          const originalSlice = await readSlice(absolutePath, startOffset, params.limit);
          const decorated = withFooter(output, { originalText: originalSlice.text, always: true, preferEstimate: true, suppressIfNoSaving: true });
          notifyLensRead(absolutePath, startOffset, params.limit);
          return boundedReadResult(decorated.text, { path: absolutePath, lines: originalSlice.lines, source: "lean-ctx", mode, compression: decorated.stats });
        } catch {
          const sliced = await readSlice(absolutePath, startOffset, params.limit);
          notifyLensRead(absolutePath, startOffset, params.limit);
          return {
            content: [{ type: "text", text: sliced.text }],
            details: { path: absolutePath, lines: sliced.lines, source: "local-slice-fallback", truncated: sliced.truncated },
          };
        }
      }

      if (IMAGE_EXTENSIONS.has(extname(absolutePath).toLowerCase())) {
        return nativeReadTool.execute(_toolCallId, { ...params, path: absolutePath }, signal, onUpdate, ctx);
      }

      const isExplicitFull = params.mode === "full";
      const wantsFresh = forceFresh || isExplicitFull;
      const mode = params.mode ?? await chooseReadMode(absolutePath);
      // full/raw output is the file's own text, so a truncated result can name
      // the exact start_line to continue from (checked against the file).
      const verbatimSource = mode === "full" || mode === "raw";

      // When the embedded MCP bridge is available, route the read through it so
      // the persistent session cache engages: an unchanged re-read then costs
      // ~13 tokens instead of the full file, and the read registers as a real
      // CEP session (counted by `lean-ctx gain`). The one-shot CLI path below
      // spawns a fresh `lean-ctx read` per call and therefore cannot cache
      // across calls — it is used when the bridge is unavailable or errors.
      const bridgedText = await readViaBridge(
        mcpBridge,
        { path: absolutePath, mode, ...(wantsFresh ? { fresh: true } : {}) },
        signal,
      );
      if (bridgedText !== undefined) {
        const originalText = await readFile(absolutePath, "utf8");
        const decorated = withFooter(bridgedText, { originalText, always: true, preferEstimate: true, suppressIfNoSaving: true });
        notifyLensRead(absolutePath);
        return boundedReadResult(
          decorated.text,
          { path: absolutePath, source: "lean-ctx-bridge", mode, compression: decorated.stats },
          verbatimSource ? originalText : undefined,
        );
      }

      const args = ["read", absolutePath, "-m", mode, ...(wantsFresh ? ["--fresh"] : [])];
      const output = await execLeanCtx(pi, args, { signal });
      const originalText = await readFile(absolutePath, "utf8");
      const decorated = withFooter(output, { originalText, always: true, preferEstimate: true, suppressIfNoSaving: true });
      notifyLensRead(absolutePath);

      return boundedReadResult(
        decorated.text,
        { path: absolutePath, source: "lean-ctx", mode, compression: decorated.stats },
        verbatimSource ? originalText : undefined,
      );
    },
  });

  // Native tool definitions are reused purely for their renderCall: Pi then
  // shows the invocation with its arguments ("grep /pattern/ in dir") instead
  // of a bare tool name, making the searched directory visible at a glance
  // (#395). The args shapes are supersets of the native ones.
  const nativeLsTool = createLsToolDefinition(process.cwd());
  const nativeFindTool = createFindToolDefinition(process.cwd());
  const nativeGrepTool = createGrepToolDefinition(process.cwd());

  // ── ctx_ls (replaces ls) ──────────────────────────────────────────────
  registerTool({
    name: "ctx_ls",
    label: "ctx_ls",
    description: "List a directory. Prefer over native ls (compact, summarized). `path` is required — pass the directory you are working in. Use limit to reduce output size.",
    promptSnippet: "List directory contents",
    promptGuidelines: prefer("ctx_ls"),
    parameters: lsSchema,
    renderCall(args, theme, context) {
      return nativeLsTool.renderCall
        ? nativeLsTool.renderCall(args, theme, context)
        : (context.lastComponent ?? new Text("", 0, 0));
    },
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      const requestedPath = normalizePathArg(params.path);
      const absolutePath = resolve(ctx.cwd, requestedPath);
      const output = await execLeanCtx(pi, ["ls", absolutePath], { signal });
      const decorated = withFooter(output, { limit: params.limit, always: true });
      return {
        content: [{ type: "text", text: decorated.text }],
        details: { path: absolutePath, source: "lean-ctx", truncated: decorated.truncated, compression: decorated.stats },
      };
    },
  });

  // ── ctx_find (replaces find) ──────────────────────────────────────────
  registerTool({
    name: "ctx_find",
    label: "ctx_find",
    description: "Find files by glob. Prefer over native find/fd (gitignore-aware). `path` is required — pass the directory you are working in. Use limit to reduce output size.",
    promptSnippet: "Find files by glob pattern",
    promptGuidelines: prefer("ctx_find"),
    parameters: findSchema,
    renderCall(args, theme, context) {
      return nativeFindTool.renderCall
        ? nativeFindTool.renderCall(args, theme, context)
        : (context.lastComponent ?? new Text("", 0, 0));
    },
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      if (signal?.aborted) {
        throw new Error("lean-ctx find interrupted by host.");
      }
      const requestedPath = normalizePathArg(params.path);
      const absolutePath = resolve(ctx.cwd, requestedPath);
      // #1762: `lean-ctx find` exits 1 with empty output when nothing matched
      // (the grep convention). Routing that through `execLeanCtx` turned a
      // normal empty result into "lean-ctx failed: find …".
      const bin = resolveBinary();
      const result = await pi.exec(bin, ["find", params.pattern, absolutePath], { signal });
      if (signal?.aborted || result.killed) {
        throw new Error("lean-ctx find interrupted by host.");
      }
      const exit = classifySearchExit(result, `lean-ctx failed: find ${params.pattern}`);
      if (exit.kind === "error") {
        throw new Error(exit.message);
      }
      const output = exit.kind === "empty" ? "(no matches)" : exit.stdout;
      const decorated = withFooter(output, { limit: params.limit, always: true });
      return {
        content: [{ type: "text", text: decorated.text }],
        details: { path: absolutePath, pattern: params.pattern, source: "lean-ctx", truncated: decorated.truncated, compression: decorated.stats },
      };
    },
  });

  // ── ctx_grep (replaces grep) ──────────────────────────────────────────
  registerTool({
    name: "ctx_grep",
    label: "ctx_grep",
    description: "Search code. Prefer over native Grep/ripgrep (compact, ranked). `path` is required — pass the directory you are working in. Use limit to cap matches, context for surrounding lines.",
    promptSnippet: "Search file contents for patterns",
    promptGuidelines: prefer("ctx_grep"),
    parameters: grepSchema,
    renderCall(args, theme, context) {
      return nativeGrepTool.renderCall
        ? nativeGrepTool.renderCall(args, theme, context)
        : (context.lastComponent ?? new Text("", 0, 0));
    },
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      if (signal?.aborted) {
        throw new Error("lean-ctx grep interrupted by host.");
      }
      const requestedPath = normalizePathArg(params.path);
      const absolutePath = resolve(ctx.cwd, requestedPath);
      // #2332: `LEAN_CTX_GREP=bgrep` opts into a ripgrep-compatible binary.
      const grepProgram = resolveGrepProgram(process.env);
      const searchArgs = [grepProgram, "--line-number", "--color=never"];
      if (params.ignoreCase) searchArgs.push("-i");
      if (params.literal) searchArgs.push("-F");
      if (params.context && params.context > 0) searchArgs.push(`-C${params.context}`);
      if (params.glob) searchArgs.push("--glob", params.glob);

      // #1650: `limit` caps how many matches come back, not how wide they are.
      // One minified line could therefore return ~100 KB from a `limit: 1`
      // search — the 512 KB output cap below sits far above a single long line,
      // so nothing stopped it. ripgrep bounds this natively and knows where the
      // match sits, so let it do the cutting rather than slicing the text here:
      // `--max-columns-preview` keeps the head of the line plus ripgrep's own
      // "[... N more matches]" marker, so the truncation is explicit rather
      // than a silently short answer. `path:line:` is still in the output, so
      // the full line is one `ctx_read(path, mode="lines:N-N")` away.
      const maxLineChars = params.maxLineChars ?? DEFAULT_GREP_MAX_LINE_CHARS;
      if (maxLineChars > 0) {
        searchArgs.push(`-M${maxLineChars}`, "--max-columns-preview");
      }

      const globalLimit = params.limit && params.limit > 0 ? params.limit : 100;
      searchArgs.push(params.pattern, absolutePath);

      const bin = resolveBinary();
      const result = await pi.exec(bin, ["-c", ...searchArgs], { signal });
      if (signal?.aborted || result.killed) {
        throw new Error("lean-ctx grep interrupted by host.");
      }
      // #1499: exit 1 with non-empty stderr is a real failure (e.g. "rg not
      // recognized"), exit 1 without is a clean "no matches" from ripgrep.
      const exit = classifySearchExit(result, `lean-ctx grep (${grepProgram}) failed: ${params.pattern}`);
      if (exit.kind === "error") {
        throw new Error(exit.message);
      }
      const MAX_OUTPUT_BYTES = 512 * 1024;
      let output = exit.kind === "empty" ? "(no matches)" : exit.stdout;
      if (output.length > MAX_OUTPUT_BYTES) {
        output = output.slice(0, MAX_OUTPUT_BYTES) + "\n\n[Output truncated: exceeded 512 KB byte limit]";
      }
      const decorated = withFooter(output, { limit: globalLimit, always: true });
      return {
        content: [{ type: "text", text: decorated.text }],
        details: { path: absolutePath, pattern: params.pattern, source: "lean-ctx", compression: decorated.stats },
      };
    },
  });

  // ── lean_ctx (CLI passthrough) ────────────────────────────────────────
  registerTool({
    name: "lean_ctx",
    label: "lean_ctx",
    description:
      "Run lean-ctx CLI directly (CLI-first; no MCP required). "
      + "Use this for advanced commands like session/knowledge/overview/gain/stats/index/pack.",
    promptSnippet: "Run lean-ctx CLI directly",
    parameters: leanCtxSchema,
    async execute(_toolCallId, params, signal) {
      const output = await execLeanCtx(pi, params.args, { signal });
      return {
        content: [{ type: "text", text: output.trimEnd() }],
        details: { source: "lean-ctx", args: params.args },
      };
    },
  });

  // ── ctx_edit (local wrapper with full-fidelity schema) ─────────────────
  const editSchema = Type.Object({
    path: Type.String({ description: "File path to edit" }),
    old_string: Type.Optional(
      Type.String({ description: "Text to replace (unique unless replace_all=true)" }),
    ),
    new_string: Type.String({ description: "Replacement text" }),
    replace_all: Type.Optional(
      Type.Boolean({ description: "Replace all occurrences (default false)" }),
    ),
    create: Type.Optional(
      Type.Boolean({ description: "Create file if it does not exist" }),
    ),
  });

  registerTool({
    name: "ctx_edit",
    label: "ctx_edit",
    description:
      "Search-and-replace edit with race-condition guards. "
      + "old_string must be unique unless replace_all=true. create=true writes new files. "
      + "For editing code you've read, prefer ctx_patch (hash-anchored). "
      + "Pi's native edit tool is always available — use ctx_edit when you need TOCTOU "
      + "protection or lean-ctx cache coherence.",
    promptSnippet: "Edit file (search-and-replace with TOCTOU guards)",
    promptGuidelines: [
      "Pi's native edit is preferred for most edits (better TUI diff rendering).",
      "Use ctx_edit when cache coherence matters or for race-condition protection.",
    ],
    parameters: editSchema,
    async execute(_toolCallId, params, signal) {
      if (!mcpBridge) {
        throw new Error(
          "lean-ctx MCP bridge not connected. Use Pi's native edit tool instead.",
        );
      }
      const result = await mcpBridge.callTool("ctx_edit", params as Record<string, unknown>, signal);
      const text = result.content.map((b) => b.text).join("");
      return {
        content: [{ type: "text", text }],
        details: undefined,
      };
    },
  });

  const enableMcpBridge = PI_CONFIG.enableMcp;
  const adapterConfigured = isMcpAdapterConfigured();
  // An explicit opt-in to the embedded bridge wins over mcp.json detection (#361).
  // A `lean-ctx` entry in ~/.pi/agent/mcp.json does NOT prove that pi-mcp-adapter
  // is actually serving it — pi has no native MCP support, and `lean-ctx init
  // --agent pi` writes that entry by default — so it must not silently disable the
  // bridge a user explicitly requested via LEAN_CTX_PI_ENABLE_MCP=1 / enableMcp.
  const bridgeBinary = resolveBinary();
  const cachePath = mcpSchemaCachePath(PI_CONFIG.configPath);
  const cacheKey = createMcpSchemaCacheKey({
    extensionVersion: PI_EXTENSION_VERSION,
    engineVersion: MCP_ENGINE_VERSION,
    binaryPath: bridgeBinary,
    binaryIdentity: identifyBinary(bridgeBinary),
    toolProfile: PI_CONFIG.toolProfile,
    disabledTools: [...PI_CONFIG.disabledTools],
    toolPrefix: PI_CONFIG.toolPrefix,
    forwardedEnv: toolSurfaceEnvironment(PI_CONFIG.forwardedEnv),
    localTools: [...localToolNames],
    mode: PI_CONFIG.mode,
    routeShell: PI_CONFIG.routeShell,
    toolSurfaceConfiguration: identifyToolSurfaceConfiguration(),
  });
  const cachedTools = enableMcpBridge
    ? loadMcpSchemaCache(cachePath, cacheKey)
    : undefined;

  const bridge = enableMcpBridge
    ? new McpBridge(bridgeBinary, PI_CONFIG.forwardedEnv, {
        disabledTools: PI_CONFIG.disabledTools,
        toolPrefix: PI_CONFIG.toolPrefix,
        localTools: localToolNames,
      }, {
        onSchemasDiscovered: (tools) => {
          // Discovery can run during a tool call, so no console output here
          // (#2256). The cache only speeds up the next start; a failed write
          // means that start discovers the schemas again.
          try {
            writeMcpSchemaCache(cachePath, cacheKey, tools);
          } catch {
            // ignored, see above
          }
        },
      })
    : null;
  mcpBridge = bridge;

  if (bridge) {
    pi.on("session_shutdown", async () => {
      await bridge.shutdown();
    });

    // Invalidate lean-ctx read cache when Pi's native edit/write modifies a
    // file, so subsequent ctx_read calls return fresh content.
    pi.on("tool_result", async (event) => {
      if (!bridge.isConnected()) return;
      if (!isEditToolResult(event) && !isWriteToolResult(event)) return;
      const path = event.input?.path as string | undefined;
      if (!path) return;
      try {
        await bridge.callTool("ctx_session", {
          action: "invalidate",
          path,
        });
      } catch {
        // Best-effort: cache miss on next read is harmless.
      }
    });

    let registeredFromCache = false;
    if (cachedTools) {
      // Warm metadata is enough to preserve the direct tool surface. The MCP
      // process is opened by the first bridge-backed call instead of Pi startup.
      // Contained: a throw here would escape the extension's default export and
      // take down the CLI-backed tools too, so on-disk cache content can never
      // be worse than a cache miss.
      try {
        bridge.registerCachedTools(pi, cachedTools);
        registeredFromCache = true;
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        console.error(
          `[pi-lean-ctx] Cached MCP schema registration failed: ${msg}. Falling back to eager discovery.`,
        );
      }
    }

    if (!registeredFromCache) {
      // Cache miss/incompatibility deliberately keeps the old eager discovery
      // path, including its bounded startup wait and cache refresh.
      let timeoutHandle: ReturnType<typeof setTimeout> | undefined;
      try {
        const started = await Promise.race([
          bridge.start(pi),
          new Promise<void>((_, reject) =>
            timeoutHandle = setTimeout(
              () => reject(new Error("timeout")),
              BRIDGE_STARTUP_TIMEOUT_MS,
            ),
          ),
        ]);
        if (!started || !bridge.isConnected()) {
          throw new Error(bridge.getStatus().lastError ?? "bridge did not connect");
        }
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        await bridge.shutdown();
        if (mcpBridge === bridge) mcpBridge = null;
        console.error(
          `[pi-lean-ctx] MCP bridge ${msg === "timeout" ? `startup timed out after ${BRIDGE_STARTUP_TIMEOUT_MS / 1000}s` : `startup failed: ${msg}`}. `
            + "CLI-backed tools (ctx_read, ctx_shell) remain active; "
            + "advanced MCP tools (ctx_compose, ctx_search, ctx_callgraph, ctx_patch, ctx_call) are unavailable.",
        );
      } finally {
        if (timeoutHandle) clearTimeout(timeoutHandle);
      }
    }
  }

  pi.registerCommand("lean-ctx", {
    description: "Show lean-ctx status: binary path, MCP bridge, and registered tools",
    handler: async (_args, ctx) => {
      const bin = resolveBinary();
      const found = existsSync(bin);
      const status = mcpBridge?.getStatus();

      const lines: string[] = [];
      lines.push(found ? `Binary: ${bin}` : "Binary: NOT FOUND — install: cargo install lean-ctx");
      if (PI_CONFIG.loaded) {
        lines.push(`Config: ${PI_CONFIG.configPath}`);
      }
      lines.push(`Mode: ${PI_MODE}`);
      // The bridge advertises whatever surface this profile requests from the
      // engine. The lean default includes the anchored editor ctx_patch (#1008);
      // everything else lives behind ctx_call — point users at the power switch
      // so nothing looks "missing".
      const profileHint = PI_CONFIG.toolProfile === "lean"
        ? ' (lazy core incl. ctx_patch + ctx_call gateway — set "toolProfile": "power" for ctx_edit & the full surface)'
        : "";
      lines.push(`Tool profile: ${PI_CONFIG.toolProfile}${profileHint}`);
      if (!enableMcpBridge) {
        lines.push("MCP bridge: disabled (CLI-first)");
        lines.push('  Enable: LEAN_CTX_PI_ENABLE_MCP=1 or "enableMcp": true in config.json, then restart Pi');
      } else if (status) {
        lines.push(`MCP bridge: ${status.mode} (${status.connected ? "connected" : "disconnected"})`);
        if (status.startupMode) lines.push(`MCP startup: ${status.startupMode}`);
        lines.push(`Reconnect attempts: ${status.reconnectAttempts}`);
        lines.push(`MCP tools: ${status.toolCount} registered`);
        if (status.toolNames.length > 0) {
          lines.push(`  ${status.toolNames.join(", ")}`);
        }
        if (adapterConfigured) {
          lines.push(
            "  Note: ~/.pi/agent/mcp.json also has a lean-ctx entry. The embedded bridge is serving tools; if you additionally run pi-mcp-adapter you may see duplicates.",
          );
        }
        if (status.lastHungTool) {
          lines.push(`Last hung tool: ${status.lastHungTool}`);
        }
        if (status.lastRetry) {
          lines.push(
            `Last retry: ${status.lastRetry.toolName} (${status.lastRetry.reason}) at ${status.lastRetry.timestamp}`,
          );
        }
        if (status.lastError) {
          lines.push(`Last bridge error: ${status.lastError}`);
        }
        const readFallback = lastReadFallback();
        if (readFallback) {
          lines.push(`Last read fallback: ${readFallback}`);
        }
      }

      // Coexistence diagnostics (#359): the active prefix plus which tools we
      // handed off or skipped, so a user stacking AFT / magic-context can see
      // the exact split at a glance.
      const skipped = [...(status?.skippedTools ?? []), ...skippedExtensionTools];
      const disabled = [...(status?.disabledTools ?? []), ...disabledExtensionTools];
      const prefix = status?.toolPrefix ?? PI_CONFIG.toolPrefix;
      if (prefix) {
        lines.push(`Tool prefix: "${prefix}" (bridge tools exposed as ${prefix}<name>)`);
      }
      if (disabled.length > 0) {
        lines.push(`Disabled (handed to other extensions): ${disabled.join(", ")}`);
      }
      if (skipped.length > 0) {
        lines.push(`Skipped (name already taken): ${skipped.join(", ")}`);
      }

      // Show active ctx_ tools
      const ctxTools = pi.getActiveTools().filter((n) => n.startsWith("ctx_") || n === "lean_ctx");
      if (ctxTools.length > 0) {
        lines.push(`Active tools: ${ctxTools.join(", ")}`);
      }

      const ok = found && (adapterConfigured || !enableMcpBridge || (status?.connected ?? false));
      ctx.ui.notify(lines.join("\n"), ok ? "info" : "warning");
    },
  });
}
