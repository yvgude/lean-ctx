<div align="center">

<a href="https://leanctx.com">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.svg">
    <img src="assets/readme/hero-light.svg" width="100%" alt="LeanCTX, the Context Gateway for AI Systems. Less context. More intelligence.">
  </picture>
</a>

<h1>LeanCTX</h1>

**Less context. More intelligence.** The Context Gateway for AI Systems.

<p>
  <a href="https://github.com/yvgude/lean-ctx/releases/latest"><img src="https://img.shields.io/github/v/release/yvgude/lean-ctx?label=release&color=4b68e6" alt="Latest release"></a>
  <a href="https://github.com/yvgude/lean-ctx/actions/workflows/ci.yml"><img src="https://github.com/yvgude/lean-ctx/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE.md"><img src="https://img.shields.io/badge/engine-Apache--2.0-4b68e6" alt="Engine license: Apache-2.0"></a>
  <a href="https://discord.gg/6qUJ3QmDyP"><img src="https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white" alt="Join the Discord"></a>
</p>

<a href="#get-started">Get started</a> ·
<a href="#what-changes-for-your-agent">Example</a> ·
<a href="#select--control--learn--prove">What it does</a> ·
<a href="#supported-tools">Supported tools</a> ·
<a href="#privacy-and-security">Security</a> ·
<a href="https://leanctx.com/docs/getting-started">Docs</a>

</div>

---

**LeanCTX sits between your AI tools and everything they read.** When Claude Code,
Cursor or Codex opens a file, runs a command or searches your code, LeanCTX hands
over the part the task needs, applies your access rules, and records what was
delivered.

It is an open-source engine written in Rust. It runs on your machine and needs no
account. Your agent, your model and your workflow stay yours.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/flow-dark.svg">
  <img src="assets/readme/flow-light.svg" width="100%" alt="Files, shell output, search results and other sources pass through LeanCTX on your machine, then reach your AI tool and its model.">
</picture>

## Get started

**1. Install**

```bash
curl -fsSL https://leanctx.com/install.sh | sh     # macOS and Linux
```

<details>
<summary>Homebrew, npm, Cargo, AUR and Windows</summary>

<br>

```bash
brew tap yvgude/lean-ctx && brew install lean-ctx  # Homebrew
npm install -g lean-ctx-bin                        # npm, also on Windows
cargo install lean-ctx --locked                    # Cargo
yay -S lean-ctx-bin                                # Arch Linux
```

To build from source on Windows, clone the repository and run `./install.ps1` in
PowerShell. Windows release binaries are signed as Thinkery AG; see
[Windows signing](docs/windows-signing.md) if a security policy blocks one.

</details>

**2. Connect your agent**

```bash
lean-ctx wrap claude     # or: cursor, codex, windsurf, cline, copilot, grok, aider
lean-ctx doctor          # checks that everything is wired up
```

**3. Restart your AI tool and work as usual.** After a few tasks, look at what
LeanCTX did:

```bash
lean-ctx cockpit         # opens the local dashboard in your browser
```

To connect every AI tool found on your machine at once, run `lean-ctx onboard`.
To undo a connection, run `lean-ctx unwrap claude`.

## What changes for your agent

An agent that wants to know what a file offers usually reads all of it. With
LeanCTX it can ask for the outline first. This is real output for
[`config_io.rs`](rust/src/config_io.rs), a 770-line file in this repository:

```text
$ lean-ctx read rust/src/config_io.rs -m signatures

config_io.rs [770L]
fn pub write_atomic_with_backup(path:&Path, content:&str) → Result<(), String> @L83-89
fn pub read_existing_config(path:&Path) → Result<Option<String>, String> @L117-126
fn pub write_toml_preserving(path:&Path, new_content:&str) → Result<(), String> @L140-152
…
```

Every entry carries its line range, so the next step is the one function that
matters instead of the whole file:

```bash
lean-ctx read rust/src/config_io.rs -m lines:117-126
```

The same idea applies to the rest of a session. An unchanged file read again comes
back as a short reference, `git`, `cargo` or `npm` output arrives without the
noise, and a search returns ranked places in the code. Commands whose output must
stay as it is are left alone: 250+ passthrough rules cover them. When the agent
needs the full original, it asks for it: `full` and `raw` reads and `--raw`
commands are always there.

## Select → Control → Learn → Prove

| | What it means | What you get |
|---|---|---|
| **Select** | Give AI the context the task needs. | Outlines, line ranges and full reads · hybrid search across text, meaning and the code graph · compact shell output |
| **Control** | Decide what AI may read. | Writes limited to the active project · secret-like files and folders such as `.env` or `~/.ssh` denied by default · shell allowlist · content filters and budgets |
| **Learn** | Keep what earlier sessions found out. | Tasks, findings and decisions that survive a new chat · project knowledge linked to the code. This does not train a model. |
| **Prove** | See what was delivered, and why. | A receipt for observed deliveries with `lean-ctx inspect` · usage and cost in the local Cockpit |

These controls cover calls that go through LeanCTX. They do not cover data an
application reads or sends another way, and a file boundary is not an operating
system sandbox.

## Real-world scenarios

| You want to… | Start with |
|---|---|
| Stop your agent from reading the same files again and again | `lean-ctx wrap claude`, then [daily use](docs/reference/02-daily-use.md) |
| Continue in a new chat without explaining everything again | `lean-ctx overview` · [memory and knowledge](docs/reference/03-memory-and-knowledge.md) |
| Know what a change will affect before you make it | `lean-ctx graph impact src/auth.rs` · [code intelligence](docs/reference/04-code-intelligence.md) |
| Bring in GitHub issues, a Postgres schema or a second repository | `lean-ctx provider list` · [integrations](docs/reference/05-advanced.md) |
| Prepare the context for reviewing a pull request | `lean-ctx pack --pr` |
| Set the rules your agents work under | `lean-ctx harden` · [governance](docs/reference/10-customization-and-governance.md) |
| Check why something was delivered, changed or withheld | `lean-ctx inspect` |
| See tokens and estimated cost | `lean-ctx cockpit` or `lean-ctx gain` · [analytics](docs/reference/11-analytics-and-insights.md) |

## Supported tools

**Claude Code, Cursor and Codex** are the first-class setups. LeanCTX also ships
setup for 30 more tools and works as an MCP server for other clients.

<details>
<summary><strong>All tools and their setup names</strong></summary>

<br>

Run `lean-ctx init --agent <name>`. Check a setup with `lean-ctx doctor`; the
[installation matrix](docs/integrations/installation-matrix.md) and the
[client constraints](docs/integrations/client-constraints-matrix-v1.md) state what
each host supports.

**MCP tools and shell hooks**

| Tool | Name |
|---|---|
| Cursor | `cursor` |
| Claude Code | `claude` |
| CodeBuddy | `codebuddy` |
| Augment CLI / VS Code | `augment` |
| Codex CLI | `codex` |
| Grok | `grok` |
| Gemini CLI | `gemini` |
| Windsurf | `windsurf` |
| GitHub Copilot | `copilot` |
| CRUSH | `crush` |
| Hermes | `hermes` |
| OpenCode | `opencode` |
| Pi | `pi` |
| Qoder | `qoder` |
| Amp | `amp` |
| Cline | `cline` |
| Roo Code | `roo` |
| Kiro | `kiro` |
| Antigravity | `antigravity` |
| Amazon Q | `amazonq` |
| Qwen | `qwen` |
| Trae | `trae` |
| Verdent | `verdent` |

**MCP tools only**

| Tool | Name |
|---|---|
| Aider | `aider` |
| Mistral Vibe | `vibe` |
| Continue | `continue` |
| JetBrains IDEs | `jetbrains` |
| QoderWork | `qoderwork` |
| VS Code | `vscode` |
| Zed | `zed` |
| Neovim | `neovim` |
| Emacs | `emacs` |
| Sublime Text | `sublime` |

</details>

### How it connects

- **MCP server:** gives your agent the `ctx_*` tools for reading, searching,
  editing and remembering.
- **Shell hooks:** shorten the output of common commands before the agent sees it.
- **Local request proxy:** also prepares supported requests on their way to the
  model provider. `lean-ctx wrap` turns it on where the tool supports it;
  `lean-ctx onboard` and `lean-ctx init` leave it off until you run
  `lean-ctx proxy enable`. With a Claude Pro or Max login, requests go directly to
  Anthropic; the tools and shell hooks still work. See
  [advanced setup](docs/reference/05-advanced.md).

## Is it for you?

**A good fit** if you use AI coding tools every day, work in medium or large
repositories, or need to say what an agent may read.

**Probably not worth it** if your repositories are tiny, your agent rarely uses the
shell, or you always want unfiltered output.

Whether it lowers your bill depends on session length, provider pricing and how
much of your context runs through LeanCTX. The
[win or break-even matrix](docs/reference/14-performance-tuning.md#win-vs-break-even-at-a-glance)
shows both sides.

## Measured honestly

LeanCTX publishes no general savings percentage. Less context is what the engine
does; whether it makes the answers better on your work is for you to measure. Our
main claim is a stance, not a measured promise, until a study on cost per accepted
outcome is published.

```bash
lean-ctx benchmark report .     # how your own repository compresses, per read mode
lean-ctx savings                # the local ledger of recorded operations
```

[BENCHMARKS.md](BENCHMARKS.md) holds the current snapshot and
[measurement scope](docs/concepts/measurement-scope.md) explains what each number
can and cannot show.

## Privacy and security

- **Local processing.** Files, indexes and memory are processed and stored on your
  machine.
- **Network paths you can see.** Configured sources, the request proxy, update
  checks, the Cloud if you connect it, and telemetry use the network.
- **Telemetry is on by default** and sends installation and aggregate usage data.
  `lean-ctx telemetry show` prints exactly what is sent; `lean-ctx telemetry off`
  stops it.
- **Clear file boundary.** By default, agents can read your other projects below
  your home folder but write only in the active one. `lean-ctx config set
  path_jail_scope project` limits reading to the active project too.
- **Filters have limits.** Secret detection covers configured patterns, not every
  possible secret.

Defaults, limits and how to report a problem: [SECURITY.md](SECURITY.md).

## Use it alone, in a team or in your product

| Product | What it is for |
|---|---|
| **LeanCTX \| OSS** | The engine in this repository. Free, local, no account. |
| **[Cloud](https://leanctx.com/pricing/)** | Shared knowledge and rules for your own machines, your team or your organization. Connect with `lean-ctx cloud connect`. |
| **[LeanCTX \| SDK](https://github.com/Thinkery-AG/leanctx-sdk)** | Build context selection and control into your own application. Separate license terms. |

## Everyday commands

```bash
lean-ctx update                  # get the latest version
lean-ctx doctor --fix            # find and repair setup problems
lean-ctx-off                     # switch it off in this shell
lean-ctx -c --raw "git status"   # run one command without compression
lean-ctx uninstall --dry-run     # preview a full removal, then run it without the flag
```

More help: [troubleshooting](docs/reference/12-troubleshooting.md) ·
[lifecycle](docs/reference/06-lifecycle.md) ·
[settings](docs/reference/appendix-paths-and-config.md)

## Documentation

| Learn | Look up | Go deeper |
|---|---|---|
| [What is LeanCTX?](docs/what-is-leanctx.md) | [Reference by task](docs/reference/README.md) | [Architecture](ARCHITECTURE.md) |
| [Where it fits](docs/where-leanctx-fits.md) | [Every command](docs/reference/appendix-cli-map.md) | [Semantic code intelligence](docs/guides/semantic-intelligence.md) |
| [Guides per tool](docs/guides/README.md) | [Every MCP tool](docs/reference/appendix-mcp-tools.md) | [Monorepos](docs/guides/monorepo.md) |
| [FAQ](discord-faq.md) | [Changelog](CHANGELOG.md) | [Cookbook](cookbook/README.md) |

For AI agents: [llms.txt](llms.txt). Experimental work, such as addons, context
packages and snapshots, is marked as Research in the reference; the direction is in
[VISION.md](VISION.md).

## Contributing

Bug reports, ideas and pull requests are welcome. Start with
[CONTRIBUTING.md](CONTRIBUTING.md); a new
[compression pattern](.github/ISSUE_TEMPLATE/compression_pattern.md) is a good first
contribution. Questions are welcome on [Discord](https://discord.gg/6qUJ3QmDyP).

If LeanCTX helps you, a star helps other people find it.

## License

The engine and its open interfaces (`rust/`, `packages/`, `docs/`, `scripts/`) are
[Apache-2.0](LICENSE.md). [LICENSE_MATRIX.toml](LICENSE_MATRIX.toml) states the
license of every path. `sdk/` and `ee/`, where present in a development checkout,
keep their own terms and are not Apache-2.0; [SOURCE_LAYOUT.md](SOURCE_LAYOUT.md)
lists them.
