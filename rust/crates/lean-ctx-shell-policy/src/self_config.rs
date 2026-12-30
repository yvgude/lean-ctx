// SPDX-License-Identifier: Apache-2.0
//! Agent shells must not loosen lean-ctx's own guardrails.
//!
//! `lean-ctx` is on the default allowlist (agents legitimately run `read`,
//! `gain`, `doctor`, …), so without this check a prompt-injected agent could
//! run `lean-ctx yolo --yes`, `lean-ctx allow curl` or `lean-ctx config set
//! shell_security off` through its shell and then do what the allowlist had
//! just refused. Rejection messages even name those commands — for the user
//! to run.
//!
//! A lean-ctx call from an agent shell (the hooks, inside `lean-ctx -c`,
//! `ctx_shell`) may run only the subcommands listed here: views, reads and
//! searches, the `-c`/`-t` wrapper (whose inner command is checked like any
//! other line), the read actions of `config`/`knowledge`/`session`, `config
//! set` of a presentation/compression key, and the forms that tighten. Every
//! other subcommand — config, policy, hooks, trust, allowlist, addons, daemon
//! and proxy state, install/setup/wrap/migrate/import — is refused. The words
//! that select what runs must be literal: a `$`, a backtick, or an unquoted
//! brace, glob or `~` could turn into another subcommand after this check.
//! The user runs the refused commands in their own terminal, where no gating
//! applies.

use std::cell::Cell;

use lean_ctx::core::error::ShellError;

#[path = "download_targets.rs"]
mod download_targets;
use download_targets::is_relative_operand;
pub use download_targets::{UNKNOWN_DOWNLOAD_TARGET, download_targets};

/// Subcommands that only read or show, whatever their arguments; only the
/// subcommand word itself must be literal.
const VIEW_SUBCOMMANDS: &[&str] = &[
    "read",
    "grep",
    "glob",
    "find",
    "ls",
    "diff",
    "deps",
    "search",
    "semantic-search",
    "search-code",
    "explore",
    "repomap",
    "repo-map",
    "overview",
    // `compress` prints the session checkpoint and `compress diff` previews
    // what a compressor would emit for an admitted file or piped text (#984);
    // neither writes anything (#2305).
    "compress",
    "summary",
    "graph",
    "smells",
    "heatmap",
    "hotspots",
    "index",
    "gain",
    "spend",
    "savings",
    "stats",
    "status",
    "health",
    "roi",
    "value-report",
    "value_report",
    "output-savings",
    "output_savings",
    "token-report",
    "report-tokens",
    "inspect",
    "introspect",
    "gotchas",
    "bugs",
    "cheat",
    "cheatsheet",
    "cheat-sheet",
    "safety-levels",
    "safety",
    "instructions",
    "discover",
    "ledger",
    "evidence",
    "proof",
    "verify",
    "audit",
    "compliance",
    "doctor",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
    "-v",
    "version",
];

/// The wrapper forms whose inner command is itself a shell line.
const WRAPPER_SUBCOMMANDS: &[&str] = &["-c", "exec", "-t", "--track"];

/// Programs that would hand lean-ctx arguments the check cannot see.
const ARGUMENT_FEEDERS: &[&str] = &["xargs", "parallel", "find", "rush"];

/// Keys an agent shell may change with `config set`: how lean-ctx presents
/// and compresses output. The [`lean_ctx::core::config`] project-key class plus
/// the theme; none of them can loosen security, destinations, redaction,
/// tools, hooks, rules, policy or upstreams.
#[must_use]
pub(crate) fn agent_settable_config_key(key: &str) -> bool {
    key == "theme" || key == "tee_on_error" || lean_ctx::core::config::is_project_key(key)
}

/// True when `word` (as written, quotes kept) reaches the program as itself:
/// no `$` or backtick outside single quotes, and no brace, glob or `~`
/// outside quotes.
fn is_literal(word: &str) -> bool {
    let mut single = false;
    let mut double = false;
    let mut chars = word.chars().peekable();
    let mut first = true;
    while let Some(c) = chars.next() {
        let at_start = std::mem::replace(&mut first, false);
        match c {
            '\\' if !single => {
                chars.next();
            }
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '$' | '`' if !single => return false,
            '{' | '}' | '*' | '?' | '[' if !single && !double => return false,
            '~' if !single && !double && at_start => return false,
            _ => {}
        }
    }
    true
}

/// The arguments after the lean-ctx program word in `segment`, as written
/// (quotes kept), or `None` when no word is lean-ctx.
fn raw_leanctx_args(segment: &str) -> Option<Vec<&str>> {
    let mut rest = segment.trim();
    let mut words = Vec::new();
    while !rest.is_empty() {
        let end = match super::tokenizer::quote_aware_token_end(rest) {
            0 => rest.chars().next().map_or(rest.len(), char::len_utf8),
            n => n.min(rest.len()),
        };
        words.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    let at = words.iter().position(|w| is_leanctx_word(w))?;
    Some(words.split_off(at + 1))
}

fn is_leanctx_word(word: &str) -> bool {
    let bare: String = word.chars().filter(|c| !matches!(c, '"' | '\'')).collect();
    matches!(
        bare.rsplit(['/', '\\']).next(),
        Some("lean-ctx" | "lean-ctx.exe")
    ) || super::tokenizer::exec_name(&bare) == "lean-ctx"
}

fn is_help(args: &[String]) -> bool {
    matches!(args, [only] if matches!(only.as_str(), "-h" | "--help" | "help"))
}

/// How a permitted lean-ctx call is checked further.
enum Verdict {
    /// Runs as written; only the subcommand word must be literal.
    View,
    /// Runs as written; every argument must be literal.
    Literal,
    /// A wrapper: its inner command (`args[skip..]`) is checked as a line.
    Wrapper(usize),
}

/// What an agent shell may run of `lean-ctx args…`; `Err` names the call.
fn classify(args: &[String]) -> Result<Verdict, String> {
    let sub = args[0].as_str();
    let rest = &args[1..];
    let next = rest.first().map(String::as_str);
    let third = rest.get(1).map(String::as_str);
    let refused = |what: String| Err(what);
    if WRAPPER_SUBCOMMANDS.contains(&sub) {
        let timeout = matches!(sub, "-c" | "exec")
            && next.is_some_and(|a| lean_ctx::shell::call_timeout_arg(a).is_some());
        let raw = if timeout { third } else { next } == Some("--raw");
        return Ok(Verdict::Wrapper(
            1 + usize::from(timeout) + usize::from(raw),
        ));
    }
    if sub == "doctor" && rest.iter().any(|a| matches!(a.as_str(), "--fix" | "fix")) {
        return refused("lean-ctx doctor --fix".to_string());
    }
    if sub == "gain"
        && rest
            .iter()
            .any(|a| matches!(a.as_str(), "--web" | "--live"))
    {
        return refused(format!("lean-ctx gain {}", rest.join(" ")));
    }
    // A view whose flags can be refused takes literal arguments only: the
    // check above reads the flags as written (`f=--fix; lean-ctx doctor $f`).
    if matches!(sub, "doctor" | "gain") {
        return Ok(Verdict::Literal);
    }
    // Only the reads take words the shell expands (`lean-ctx read "$f"`);
    // a view can write a file it is given (`graph export-html --out "$D"`).
    if VIEW_SUBCOMMANDS.contains(&sub) {
        return Ok(if LEANCTX_READ_SUBCOMMANDS.contains(&sub) {
            Verdict::View
        } else {
            Verdict::Literal
        });
    }
    // §37: releasing a plan update or team decision to agents is the
    // person's confirmed "Send to agents" in LeanCTX Code, and the release
    // ids are the app's read. An agent never releases, nor reads them;
    // checked before `--help`, which would otherwise pass any words.
    if sub == "cloud" && matches!(next, Some("plan" | "decision")) {
        let shown: Vec<&str> = args.iter().take(3).map(String::as_str).collect();
        return refused(format!("lean-ctx {}", shown.join(" ")));
    }
    if is_help(rest) {
        return Ok(Verdict::Literal);
    }
    let allowed = match sub {
        // Tightening.
        "secure" | "lockdown" | "untrust" => true,
        "allow" | "allow-path" => matches!(
            next,
            None | Some("--list" | "list" | "ls" | "--remove" | "-r" | "remove" | "rm")
        ),
        "security" => matches!(
            (next, third),
            (None | Some("status"), _)
                | (
                    Some("secrets" | "secret"),
                    Some("on" | "enable" | "true" | "status")
                )
        ),
        "config" => match next {
            None | Some("show" | "effective" | "path" | "which" | "schema" | "validate") => true,
            Some("set") => third.is_some_and(agent_settable_config_key),
            _ => false,
        },
        // `new` writes a record: the person's (or a reviewed agent's) call.
        "decisions" => matches!(next, Some("list" | "ls" | "show" | "check")),
        "knowledge" => match next {
            Some(
                "recall" | "search" | "status" | "health" | "export" | "stale" | "outdated"
                | "conflicts",
            ) => true,
            // A dry run only; merging is the person's (or the Queen's) call.
            Some("dedupe") => !rest.iter().any(|a| a == "--apply"),
            // Cloud's reviewed knowledge reaches AGENTS.md only when a person
            // exports it (owner decision 22.10.).
            Some("export-agents-md") => !rest.iter().any(|a| a == "--include-cloud"),
            _ => false,
        },
        "session" => matches!(next, Some("status")),
        // A Workspace bounds the agent itself (#2120): `remove` narrows,
        // `show`/`diagnose` only read.
        "workspace" => lean_ctx_ext::core::workspace_args::agent_shell_may_run(rest),
        "addon" | "addons" => matches!(next, None | Some("list" | "ls")),
        "policy" => matches!(
            (next, third),
            (None | Some("show" | "status" | "list"), _)
                | (Some("org"), Some("verify" | "status" | "show" | "list"))
        ),
        "agent" => matches!(next, Some("presence" | "list" | "status")),
        // Cloud: an agent may work (tasks, commons, bus), pause or stop itself;
        // never connect, link, grant, consent or lift the person's pause.
        "cloud" => matches!(
            (next, third),
            (
                Some("status" | "replica" | "tasks" | "commons" | "bus" | "sync" | "review"),
                _
            ) | (Some("worker"), Some("pause" | "stop" | "status" | "list"))
                | (Some("metrics"), Some("preview"))
        ),
        "uninstall" => next == Some("--dry-run"),
        _ => false,
    };
    if allowed {
        Ok(Verdict::Literal)
    } else {
        let shown: Vec<&str> = args.iter().take(3).map(String::as_str).collect();
        refused(format!("lean-ctx {}", shown.join(" ")))
    }
}

thread_local! {
    /// How many `lean-ctx -c` layers the current check is inside.
    static WRAP_DEPTH: Cell<u8> = const { Cell::new(0) };
}

/// Deeper `lean-ctx -c 'lean-ctx -c …'` nesting is refused, not followed.
const MAX_WRAP_DEPTH: u8 = 4;

fn blocked(reason: &str) -> ShellError {
    format!("[BLOCKED — DO NOT RETRY] {reason}").into()
}

/// Checks the inner command of `lean-ctx -c`/`-t` like any other line. A
/// non-literal inner command cannot be known here; the gate inside that
/// lean-ctx checks what it receives, under the same policy.
fn check_wrapped(inner: &[String], raw: &[&str]) -> Result<(), ShellError> {
    if inner.is_empty() || raw.len() < inner.len() || !raw.iter().all(|w| is_literal(w)) {
        return Ok(());
    }
    let line = if inner.len() == 1 {
        inner[0].clone()
    } else {
        inner.join(" ")
    };
    let depth = WRAP_DEPTH.with(Cell::get);
    if depth >= MAX_WRAP_DEPTH {
        return Err(blocked(
            "`lean-ctx -c` is nested too deeply to validate. Run the inner command directly.",
        ));
    }
    WRAP_DEPTH.with(|d| d.set(depth + 1));
    let verdict = super::enforcement::enforce_shell_allowlist(&line);
    WRAP_DEPTH.with(|d| d.set(depth));
    verdict
}

/// Rejects a lean-ctx invocation (`tokens[0]` already basename-normalized)
/// that an agent shell may not run. `segment` is the command as written: the
/// words that select what runs must be literal, since the shell expands them
/// after this check (`k=yolo; lean-ctx $k --yes`, `lean-ctx {yolo,} --yes`).
pub(super) fn check_self_reconfiguration(
    segment: &str,
    tokens: &[String],
) -> Result<(), ShellError> {
    let Some(base) = tokens.first() else {
        return Ok(());
    };
    if ARGUMENT_FEEDERS.contains(&base.as_str()) && tokens[1..].iter().any(|t| is_leanctx_word(t)) {
        return Err(blocked(&format!(
            "lean-ctx cannot run as a `{base}` target from an agent shell: its subcommand \
             and arguments would come from input the check cannot see. Call `lean-ctx \
             <subcommand> …` directly with literal arguments."
        )));
    }
    if base != "lean-ctx" && base != "lean-ctx.exe" {
        return Ok(());
    }
    let args = &tokens[1..];
    if args.is_empty() {
        return Err(blocked(
            "A bare `lean-ctx` from an agent shell starts the MCP server on the shell's \
             stdin, which runs tools this check cannot see. Call a subcommand directly.",
        ));
    }
    let raw = raw_leanctx_args(segment).unwrap_or_default();
    let sub_literal = raw.first().is_none_or(|w| is_literal(w));
    if !sub_literal || args[0].starts_with("__") {
        return Err(blocked(
            "A lean-ctx subcommand must be written literally from an agent shell (no `$`, \
             backtick, brace, glob or `~`), and its internal `__` modes cannot be started: \
             the shell would decide what runs after this check.",
        ));
    }
    match classify(args) {
        Ok(Verdict::View) => Ok(()),
        Ok(Verdict::Literal) => {
            if raw.iter().all(|w| is_literal(w)) {
                Ok(())
            } else {
                Err(blocked(&format!(
                    "`lean-ctx {}` takes only literal arguments from an agent shell (no `$`, \
                     backtick, brace, glob or `~`): the shell would expand them into other \
                     words after this check. Write them out.",
                    args[0]
                )))
            }
        }
        Ok(Verdict::Wrapper(skip)) => {
            let inner = args.get(skip..).unwrap_or_default();
            check_wrapped(inner, raw.get(skip..).unwrap_or_default())
        }
        Err(cmd) => Err(blocked(&format!(
            "`{cmd}` is not one of the lean-ctx commands an agent shell may run (reads, \
             views, searches, `-c`, and settings that only tighten or change presentation); \
             it can change lean-ctx's own settings, policy or state. Ask the user to run it \
             in their own terminal if they want it."
        ))),
    }
}

/// Commands that only read; anything else touching lean-ctx's own state is
/// refused from an agent shell. `rg` is not one (`--pre` runs a command on
/// every file it searches; see `rg_reads_only`), nor is `xdg-open`, which
/// opens or runs a file through the desktop's handler for it.
pub(super) const READ_ONLY_COMMANDS: &[&str] = &[
    "cat",
    "less",
    "more",
    "head",
    "tail",
    "ls",
    "stat",
    "file",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "du",
    "md5sum",
    "sha256sum",
    "shasum",
    "jq",
    "diff",
    "cmp",
    "test",
    "[",
    "[[",
    "df",
    "eza",
    "exa",
    "lsd",
    "realpath",
    "readlink",
    "echo",
    "printf",
    // Text filters that only print what they read.
    "cut",
    "tac",
    "rev",
    "nl",
    "od",
    "paste",
    "comm",
    "join",
    "fold",
    "expand",
    "unexpand",
    "column",
    "cksum",
    "sha1sum",
    "sha512sum",
    "b2sum",
];

/// `sort` and `uniq` print what they read unless they are told to write a
/// file: `sort -o FILE`, a temporary directory (`-T DIR`) or a compressor
/// program it runs; `uniq INPUT OUTPUT`.
fn filter_reads_only(tokens: &[String]) -> bool {
    let args = &tokens[1..];
    match tokens[0].as_str() {
        "sort" => !args.iter().any(|a| {
            if let Some(long) = a.strip_prefix("--") {
                let name = long.split('=').next().unwrap_or(long);
                name.len() >= 2
                    && ["output", "temporary-directory", "compress-program"]
                        .iter()
                        .any(|o| o.starts_with(name))
            } else {
                a.strip_prefix('-')
                    .is_some_and(|cluster| cluster.contains(['o', 'T']))
            }
        }),
        "uniq" => {
            let mut operands = 0;
            let mut skip = false;
            for a in args {
                if skip {
                    skip = false;
                } else if matches!(a.as_str(), "-f" | "-s" | "-w") {
                    skip = true;
                } else if a == "-" || !a.starts_with('-') {
                    operands += 1;
                }
            }
            operands <= 1
        }
        _ => false,
    }
}

/// lean-ctx subcommands that only read the paths they are given; every
/// other lean-ctx call that names lean-ctx's state may write it
/// (`graph export-html --out …`, `knowledge export --output …`).
const LEANCTX_READ_SUBCOMMANDS: &[&str] = &[
    "read", "grep", "glob", "find", "ls", "diff", "deps", "search",
];

/// Wrappers that only run the command after their own words, judged by that
/// command (`timeout 120 find ~ -name x` reads like `find ~ -name x`). Not
/// here: wrappers that change who runs it (`sudo`, `doas`), take the
/// command from input (`xargs`) or write a file of their own (`flock`,
/// `strace -o`).
const PEELED_WRAPPERS: &[&str] = &[
    "timeout", "nice", "nohup", "env", "command", "builtin", "stdbuf", "setsid",
];

/// Reserved words that introduce the command after them.
const COMMAND_KEYWORDS: &[&str] = &["do", "then", "else", "elif", "if", "while", "until", "!"];

/// Most keywords and wrappers peeled off one command; deeper nesting is
/// judged as written.
const MAX_PEEL: usize = 8;

/// Programs that carry a script in an argument: a state path anywhere in
/// such a word (`sed -n '1w ~/.config/lean-ctx/x'`) names that state. For
/// every other program only a whole word counts, so a commit message that
/// mentions the config path names nothing.
pub(super) const SCRIPT_PROGRAMS: &[&str] = &[
    "sed",
    "gsed",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "perl",
    "python",
    "python3",
    "node",
    "ruby",
    "php",
    "lua",
    "deno",
    "bun",
    "pwsh",
    "powershell",
];

/// Programs known to write the paths they name. Only for these does a
/// directory ABOVE lean-ctx's state count (`cp -r x ~/.config/`,
/// `rm -rf ~/.config`, `tar xf e.tar -C ~`); any other program is refused
/// only for a path inside the state.
pub(super) const WRITE_PROGRAMS: &[&str] = &[
    "cp", "mv", "rsync", "install", "ditto", "scp", "tar", "bsdtar", "gtar", "cpio", "pax", "7z",
    "7za", "unzip", "ln", "rm", "rmdir", "tee", "truncate", "touch", "chmod", "chown", "shred",
    "unlink", "mkdir", "dd", "curl", "wget",
];

/// `git` subcommands that only read the repository.
const GIT_READ_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "rev-parse",
    "ls-files",
    "blame",
    "grep",
];

/// The shell's working directory as the line has moved it so far.
#[derive(Clone, Debug)]
enum LineCwd {
    /// This process's working directory (no `cd` yet).
    Process,
    /// Moved by literal `cd`s: every directory the shell may be in. A `cd`
    /// may fail (`cd ~; cd /missing; rm …` stays in `~`), so a directory
    /// change adds its target and keeps the earlier ones (GHSA-cfmv).
    At(Vec<std::path::PathBuf>),
    /// Moved somewhere this check cannot tell (`cd "$d"`, `cd -`, `popd`);
    /// holds that directory change as written, for the refusal.
    Unknown(String),
}

/// Most directories [`LineCwd::At`] follows before it gives up (unknown).
const MAX_LINE_CWDS: usize = 64;

thread_local! {
    static LINE_CWD: std::cell::RefCell<LineCwd> = const { std::cell::RefCell::new(LineCwd::Process) };
    /// Variables the line binds, with the words each may stand for: loop
    /// variables (`for d in ~ /tmp`), assignments (`d=~/x`, `x=$d`), the
    /// arguments a local function is called with (`$1`, `$@`), and every
    /// variable set in a way this check cannot follow (`read`, `mapfile`,
    /// `printf -v`, arrays), which stands for lean-ctx's own state.
    static LINE_VARS: std::cell::RefCell<Vec<(String, Vec<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Why no `cd` of the line can be followed, when one cannot: a `cd` run
    /// again and again (in a loop, a function, a trap), or a line that sets
    /// `CDPATH`, `HOME` or `OLDPWD`.
    static LINE_CD_HAZARD: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// The variables the top-level line opens with, each assigned one
    /// literal directory and never set again ([`fixed_directories`]).
    static LINE_FIXED_DIRS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The `cd` word of a line that is one leading literal `cd DIR`
    /// followed by `&&` and git commands only ([`git_chain_cd_word`]),
    /// set when the line is bound (gh-2276).
    static LINE_CD_ANCHOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// Where the git commands of such a line run, once its `cd` has been
    /// followed: only there, since `&&` runs them only after that `cd`
    /// succeeded. `None` on every other line and after any other directory
    /// change.
    static LINE_GIT_CWD: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> =
        const { std::cell::RefCell::new(None) };
    /// Git's location variables (`GIT_DIR`, `GIT_WORK_TREE`, …) that may
    /// apply to the segment being checked: its prefix, `env` words and the
    /// line's assignments.
    static SEGMENT_GIT_ENV: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The readings of the top-level command line being enforced. Only a
    /// line equal to one of them may anchor its git chain: a nested script
    /// (`git submodule foreach`, `rebase -x`, `bisect run`, a `!` alias, a
    /// `sh -c` body) runs where git or the shell puts it — a submodule, the
    /// top level of the work tree — not where its own `cd` is read from.
    static TOP_LEVEL_LINES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Restores the enclosing top-level readings when dropped.
pub(super) struct TopLevelLines(Option<Vec<String>>);

/// Marks `readings` as the top-level command line for the checks run until
/// the guard drops (see [`git_chain_cd_word`]): every other line judged
/// meanwhile is nested and keeps its run directory as conservative as
/// without the git-chain anchor. A line enforced while another one is
/// (the inner command of `lean-ctx -c '…'`) is nested too: it anchors
/// nothing.
#[must_use]
pub(super) fn enter_top_level_line(readings: &[&str]) -> TopLevelLines {
    let saved = TOP_LEVEL_LINES.with(|t| {
        let mut lines = t.borrow_mut();
        let nested = !lines.is_empty() || WRAP_DEPTH.with(Cell::get) > 0;
        let now = if nested {
            // An empty entry matches no line, but keeps marking the scope
            // as entered for the lines enforced inside it.
            vec![String::new()]
        } else {
            readings.iter().map(|r| (*r).to_string()).collect()
        };
        std::mem::replace(&mut *lines, now)
    });
    TopLevelLines(Some(saved))
}

impl Drop for TopLevelLines {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            TOP_LEVEL_LINES.with(|t| *t.borrow_mut() = saved);
        }
    }
}

/// Whether `command` is the top-level line being enforced, not a script
/// nested in it.
fn is_top_level_line(command: &str) -> bool {
    !command.is_empty() && TOP_LEVEL_LINES.with(|t| t.borrow().iter().any(|line| line == command))
}

/// Restores the enclosing line's working directory and loop variables when
/// dropped.
pub(super) struct LineScope(Option<SavedLine>);

/// The working directory, bound variables and git-chain directory of a line,
/// as saved.
type SavedLine = (
    LineCwd,
    Vec<(String, Vec<String>)>,
    Option<Vec<std::path::PathBuf>>,
);

/// Scopes the `cd` tracking and the loop variables to one command line: a
/// nested line (`cd x && lean-ctx -c '…'`) starts where the outer one is,
/// and whatever it moves to or binds is undone when it ends.
pub(super) fn enter_line() -> LineScope {
    LineScope(Some((
        LINE_CWD.with(|c| c.borrow().clone()),
        LINE_VARS.with(|v| v.borrow().clone()),
        LINE_GIT_CWD.with(|g| g.borrow().clone()),
    )))
}

impl Drop for LineScope {
    fn drop(&mut self) {
        if let Some((cwd, vars, git_cwd)) = self.0.take() {
            LINE_CWD.with(|c| *c.borrow_mut() = cwd);
            LINE_VARS.with(|v| *v.borrow_mut() = vars);
            LINE_GIT_CWD.with(|g| *g.borrow_mut() = git_cwd);
        }
    }
}

/// Most words one loop variable is followed through; a line binding more
/// is judged with every variable it cannot follow refused (fail closed).
const MAX_BOUND_VALUES: usize = 256;

/// Most command variants one segment is judged in (one per combination of
/// the values of the loop variables it names).
const MAX_VARIANTS: usize = 1024;

/// A shell variable name.
fn is_identifier(word: &str) -> bool {
    word.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `word` with every expansion of variable `name` (`$name`, `${name}`, and
/// `${name…}` forms such as `${name%/}`, read as the whole value) replaced
/// by `value`. A prefix or suffix removal (`${name#pat}`, `${name%%pat}`)
/// that [`trim_expansion`] can work out on `value` is replaced by its result.
fn substitute(word: &str, name: &str, value: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(braced) = after.strip_prefix('{')
            && let Some(tail) = braced.strip_prefix(name)
            && !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && let Some(close) = tail.find('}')
        {
            match trim_expansion(value, &tail[..close]) {
                Some(trimmed) => out.push_str(&trimmed),
                None => out.push_str(value),
            }
            rest = &tail[close + 1..];
            continue;
        }
        if let Some(tail) = after.strip_prefix(name)
            && !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        {
            out.push_str(value);
            rest = tail;
            continue;
        }
        out.push('$');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The result of the prefix or suffix removal `op` (`#pat`, `##pat`,
/// `%pat`, `%%pat`) on the literal `value`, as the shell computes it (#2320);
/// `None` for any other operator, for a value that is not plain literal
/// text (a run-time value, a `$`, a quote, a tilde, a glob, a space) and for
/// a pattern this reading does not follow (quoting, a nested expansion, a
/// character class, an extended glob).
fn trim_expansion(value: &str, op: &str) -> Option<String> {
    let (pattern, suffix, longest) = if let Some(p) = op.strip_prefix("##") {
        (p, false, true)
    } else if let Some(p) = op.strip_prefix('#') {
        (p, false, false)
    } else if let Some(p) = op.strip_prefix("%%") {
        (p, true, true)
    } else {
        (op.strip_prefix('%')?, true, false)
    };
    let plain_value = value
        .chars()
        .all(|c| !c.is_whitespace() && !c.is_control() && !"$`'\"\\~*?[]{}()|&;<>".contains(c));
    if !plain_value || !plain_pattern(pattern) {
        return None;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let chars: Vec<char> = value.chars().collect();
    let n = chars.len();
    let cut = if longest {
        // The longest match: the most characters taken away.
        if suffix {
            (0..=n).find(|&k| glob_matches(&pattern, &chars[k..]))
        } else {
            (0..=n).rev().find(|&k| glob_matches(&pattern, &chars[..k]))
        }
    } else if suffix {
        (0..=n).rev().find(|&k| glob_matches(&pattern, &chars[k..]))
    } else {
        (0..=n).find(|&k| glob_matches(&pattern, &chars[..k]))
    };
    let kept: String = match cut {
        Some(k) if suffix => chars[..k].iter().collect(),
        Some(k) => chars[k..].iter().collect(),
        None => value.to_string(),
    };
    Some(kept)
}

/// Most `*` a removal pattern may hold for [`trim_expansion`] to work it out.
const MAX_PATTERN_STARS: usize = 8;

/// Whether [`glob_matches`] reads `pattern` as the shell does: only plain
/// characters, `*`, `?` and closed bracket expressions without classes.
fn plain_pattern(pattern: &str) -> bool {
    if pattern.matches('*').count() > MAX_PATTERN_STARS {
        return false;
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() || c.is_control() || "$`'\"\\{}()|&;<>~#^".contains(c) {
            return false;
        }
        match c {
            ']' => return false,
            '[' => match bracket_len(&chars[i + 1..]) {
                Some(len) => i += len + 1,
                None => return false,
            },
            _ => i += 1,
        }
    }
    true
}

/// The length of the bracket expression after an opening `[`, its closing
/// `]` included; `None` when it does not close or holds a class (`[:`,
/// `[=`, `[.`) or anything [`plain_pattern`] refuses.
fn bracket_len(rest: &[char]) -> Option<usize> {
    let skip = usize::from(matches!(rest.first(), Some('!' | '^')));
    let lead = usize::from(rest.get(skip) == Some(&']'));
    let mut j = skip + lead;
    while let Some(&c) = rest.get(j) {
        match c {
            ']' => return Some(j + 1),
            '[' => return None,
            c if c.is_whitespace() || c.is_control() || "$`'\"\\{}()|&;<>".contains(c) => {
                return None;
            }
            _ => j += 1,
        }
    }
    None
}

/// Whether `text` matches the shell pattern `pattern`, checked by
/// [`plain_pattern`] (`*` matches any run of characters, `/` included).
/// Iterative, with a return to the last `*` on a mismatch, so the time is
/// bounded by `pattern.len() * text.len()` whatever the stars (#2320).
fn glob_matches(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    // The pattern position after the last `*` and the text position it
    // was tried at.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if pattern.get(p) == Some(&'*') {
            p += 1;
            star = Some((p, t));
            continue;
        }
        if let Some(step) = pattern_char_step(&pattern[p..], text[t]) {
            p += step;
            t += 1;
            continue;
        }
        match star {
            Some((after, tried)) => {
                p = after;
                t = tried + 1;
                star = Some((after, tried + 1));
            }
            None => return false,
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// How many pattern characters the first element of `pattern` takes when it
/// matches `c`: 1 for a plain character or `?`, the bracket expression's
/// length for one; `None` when it does not match or `pattern` is empty.
fn pattern_char_step(pattern: &[char], c: char) -> Option<usize> {
    match *pattern.first()? {
        '?' => Some(1),
        '[' => {
            let rest = &pattern[1..];
            let len = bracket_len(rest)?;
            let body = &rest[..len - 1];
            let negate = matches!(body.first(), Some('!' | '^'));
            let members = &body[usize::from(negate)..];
            let mut hit = false;
            let mut j = 0;
            while j < members.len() {
                if members.get(j + 1) == Some(&'-') && j + 2 < members.len() {
                    hit |= members[j] <= c && c <= members[j + 2];
                    j += 3;
                } else {
                    hit |= members[j] == c;
                    j += 1;
                }
            }
            (hit != negate).then_some(len + 1)
        }
        '*' => None,
        first => (first == c).then_some(1),
    }
}

/// Whether `word` expands variable `name`.
fn expands(word: &str, name: &str) -> bool {
    substitute(word, name, "\u{0}") != word
}

/// Binds the loop variables of `command` for the state check of its
/// segments: `for d in ~ /tmp; do rm -rf "$d/.config/lean-ctx"; done` writes
/// lean-ctx's state through `$d`, although no single segment names it. A
/// `for`/`select` header only lists its words; the commands of the body are
/// judged once for every word the variable stands for. A variable assigned
/// from a bound one (`x=$d`) is followed the same way. The scan is
/// flow-insensitive and reads the whole line, so it holds for both the
/// segment and the leaf walk (`( for … )`, `{ for …; }`). The bindings hold
/// until the returned guard drops.
#[must_use]
pub(super) fn bind_loop_variables(command: &str) -> LoopVars {
    let guard = LoopVars(Some((
        LINE_VARS.with(|v| v.borrow().clone()),
        LINE_CD_HAZARD.with(|h| h.borrow().clone()),
        LINE_CD_ANCHOR.with(|a| a.borrow().clone()),
        LINE_GIT_CWD.with(|g| g.borrow().clone()),
        LINE_FIXED_DIRS.with(|f| f.borrow().clone()),
    )));
    bind_into_line(command);
    // A nested script (`sh -c 'cd $D'`) need not see the line's variables.
    let fixed = if is_top_level_line(command) {
        fixed_directories(command)
    } else {
        Vec::new()
    };
    LINE_FIXED_DIRS.with(|f| *f.borrow_mut() = fixed);
    // A nested line (a group judged on its own) never inherits the git-chain
    // directory of the line around it, and only the top-level line anchors
    // one: git runs a nested script elsewhere (a submodule, the top level).
    let anchor = is_top_level_line(command)
        .then(|| git_chain_cd_word(command))
        .flatten();
    LINE_CD_ANCHOR.with(|a| *a.borrow_mut() = anchor);
    LINE_GIT_CWD.with(|g| *g.borrow_mut() = None);
    guard
}

/// The bound variables, the pending directory-change hazard, the git
/// chain's `cd` word and directory and the fixed directories, as saved.
type SavedLoopState = (
    Vec<(String, Vec<String>)>,
    Option<String>,
    Option<String>,
    Option<Vec<std::path::PathBuf>>,
    Vec<(String, String)>,
);

/// Restores the enclosing check's loop variables when dropped.
pub(super) struct LoopVars(Option<SavedLoopState>);

impl Drop for LoopVars {
    fn drop(&mut self) {
        if let Some((vars, hazard, anchor, git_cwd, fixed)) = self.0.take() {
            LINE_VARS.with(|v| *v.borrow_mut() = vars);
            LINE_CD_HAZARD.with(|h| *h.borrow_mut() = hazard);
            LINE_CD_ANCHOR.with(|a| *a.borrow_mut() = anchor);
            LINE_FIXED_DIRS.with(|f| *f.borrow_mut() = fixed);
            LINE_GIT_CWD.with(|g| *g.borrow_mut() = git_cwd);
        }
    }
}

/// What a variable set in a way this check cannot follow stands for: every
/// directory of lean-ctx's own state, so a command that would change the
/// state through it is refused (fail closed).
fn opaque_values() -> Vec<String> {
    protected_dirs()
        .iter()
        .map(|d| format!("{OPAQUE_MARK}{}", d.display()))
        .collect()
}

/// Marks a word that stands for a value this check could not follow, so
/// only a command that writes through it is refused: a read-only or
/// unknown-effect program (`gh issue view "$line"`) given a run-time value
/// is not assumed to name lean-ctx's state. Never in a real command.
const OPAQUE_MARK: char = '\u{1}';

/// A `$` or backtick written inside single quotes, as [`literal_tokens`]
/// spells it: text the shell never expands, so no variable or command
/// substitution stands for it (#2261). Never in a real command.
const LITERAL_DOLLAR: char = '\u{2}';
const LITERAL_BACKTICK: char = '\u{3}';

/// Programs that may run a word of their command line as shell code later
/// (`trap 'rm $d' EXIT`, `watch`, `ssh`, a shell or a wrapper running one,
/// `git -c alias.x='!…'`): there a single-quoted `$d` may still expand, so
/// such a segment keeps every `$` live (fail closed).
const CODE_RUNNERS: &[&str] = &[
    "trap",
    "eval",
    "exec",
    "source",
    ".",
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "ash",
    "mksh",
    "busybox",
    "su",
    "sudo",
    "doas",
    "ssh",
    "watch",
    "script",
    "xargs",
    "parallel",
    "rush",
    "find",
    "flock",
    "env",
    "timeout",
    "nice",
    "nohup",
    "command",
    "builtin",
    "setsid",
    "stdbuf",
    "strace",
    "unshare",
    "nsenter",
    "fakeroot",
    "chrt",
    "ionice",
    "taskset",
    "caffeinate",
    "arch",
    "time",
    "coproc",
    "git",
    "make",
    "lean-ctx",
    "lean-ctx.exe",
];

/// The words of `segment` with every `$` and backtick that single quotes
/// make literal spelled as [`LITERAL_DOLLAR`] / [`LITERAL_BACKTICK`], so the
/// loop-variable and substitution passes leave them alone (#2261:
/// `-f q='($c)'` is the text `($c)`, whatever `c` holds). The quote state
/// follows `shell_tokenize` exactly, so the words split where it splits.
/// `None` where that reading may differ from the shell's: a `$'…'` string
/// (whose `\'` ends no quote), a here-document (whose body expands `'$d'`),
/// or a program in [`CODE_RUNNERS`].
fn literal_tokens(segment: &str) -> Option<Vec<String>> {
    if segment.contains("$'") || segment.contains("<<") {
        return None;
    }
    let mut marked = String::with_capacity(segment.len());
    let mut chars = segment.chars();
    let (mut in_single, mut in_double) = (false, false);
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => {
                // Outside single quotes the escaped character never opens or
                // closes a quote the tokenizer tracks.
                marked.push(c);
                if let Some(next) = chars.next() {
                    marked.push(next);
                }
                continue;
            }
            '$' if in_single => {
                marked.push(LITERAL_DOLLAR);
                continue;
            }
            '`' if in_single => {
                marked.push(LITERAL_BACKTICK);
                continue;
            }
            _ => {}
        }
        marked.push(c);
    }
    let words = crate::shell_tokenize(&marked);
    let runs_code = words.iter().any(|w| {
        let program = basename(w.trim_start_matches(['(', '{', ';']).trim_end_matches(';'));
        CODE_RUNNERS.contains(&program.as_str())
    });
    (!runs_code).then_some(words)
}

/// `word` with the literal marks of [`literal_tokens`] spelled as written.
fn unmark_literals(word: &str) -> String {
    word.replace(LITERAL_DOLLAR, "$")
        .replace(LITERAL_BACKTICK, "`")
}

/// A word that separates commands, as the tokenizer leaves it.
fn ends_command(word: &str) -> bool {
    matches!(
        word,
        ";" | "&&" | "||" | "|" | "&" | "}" | ")" | "do" | "done" | "then"
    ) || word.ends_with(';')
        || word.contains('\n')
}

/// The function names `tokens` defines (`f() { …; }`, `function f { …; }`).
fn defined_functions(tokens: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let name = if let Some(name) = token.strip_suffix("()") {
            name.trim_start_matches(['(', '{', ';'])
        } else if token == "function" {
            tokens.get(i + 1).map_or("", |n| n.trim_end_matches("()"))
        } else if tokens.get(i + 1).is_some_and(|n| n == "()") {
            token.as_str()
        } else {
            continue;
        };
        if is_identifier(name) && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Variables the words after `tokens[i]` (a `read`, `mapfile`, `readarray`,
/// `getopts` or `printf -v`) fill from input this check never sees.
fn opaque_targets(tokens: &[String], i: usize) -> Vec<String> {
    let program = tokens[i].trim_start_matches(['(', '{']);
    let rest = tokens[i + 1..]
        .iter()
        .take_while(|w| !ends_command(w) && !w.starts_with(['<', '>']))
        .chain(tokens[i + 1..].iter().find(|w| w.ends_with(';')))
        .map(|w| w.trim_end_matches(';').to_string());
    let mut names: Vec<String> = match program {
        "printf" => {
            let words: Vec<String> = rest.collect();
            words
                .iter()
                .enumerate()
                .find_map(|(k, w)| {
                    if w == "-v" {
                        words.get(k + 1).cloned()
                    } else {
                        w.strip_prefix("-v").map(str::to_string)
                    }
                })
                .into_iter()
                .collect()
        }
        "mapfile" | "readarray" => {
            let mut names: Vec<String> = rest.filter(|w| is_identifier(w)).collect();
            names.push("MAPFILE".to_string());
            names
        }
        _ => {
            let mut names: Vec<String> = rest.filter(|w| is_identifier(w)).collect();
            names.push("REPLY".to_string());
            names
        }
    };
    names.retain(|n| is_identifier(n));
    names
}

/// Whether `tokens[i]` stands where the shell reads a command word: first on
/// the line, after a separator or after a keyword that opens a command list.
fn in_command_position(tokens: &[String], i: usize) -> bool {
    let token = &tokens[i];
    if token.starts_with(['(', ';', '{']) {
        return true;
    }
    let Some(prev) = i.checked_sub(1).map(|k| tokens[k].as_str()) else {
        return true;
    };
    prev.ends_with([';', '&', '|'])
        || matches!(
            prev,
            "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "("
        )
}

/// Whether the `cd` at `tokens[i]` is the one directory change this check
/// follows in a loop body (gh-2329): `cd` with one literal absolute word
/// (`/…`, `~`, `~/…`; no expansion, glob, quote or option) that opens the
/// body of the only enclosing loop, a `for NAME [in WORDS]` loop. Every pass
/// then lands in the same directory before anything else of the body runs,
/// so the body runs where it runs after one pass, and a later command where
/// it may run after the loop: where the line started or there. A relative or
/// expanded word may land elsewhere on each pass; a `while`/`until`
/// condition, a C-style `for`'s expressions and an outer body run again
/// after the `cd`.
fn loop_cd_is_literal(tokens: &[String], i: usize, loops: &[bool]) -> bool {
    if tokens[i] != "cd" || i == 0 || tokens[i - 1] != "do" || loops != [true] {
        return false;
    }
    let Some(word) = tokens.get(i + 1) else {
        return false;
    };
    let word = word.trim_end_matches(';');
    let plain = |text: &str| {
        !text.contains("..")
            && text.chars().all(|c| {
                c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | ':' | ',')
            })
    };
    let shaped = word.starts_with('/') || word == "~" || word.starts_with("~/");
    let separated = tokens.get(i + 2).is_none_or(|next| {
        tokens[i + 1].ends_with(';') || matches!(next.as_str(), "&&" | "||" | ";" | "done")
    });
    shaped && plain(word.strip_prefix('~').unwrap_or(word)) && separated
}

/// The reason no `cd` of `tokens` can be followed, if there is one: a `cd`, `pushd` or `popd` in a
/// loop or function body or a trap (it runs an unknown number of times), or
/// a line that sets `CDPATH`, `HOME` or `OLDPWD` (which move `cd`'s target).
/// A literal absolute `cd` that opens a `for` body is no hazard
/// ([`loop_cd_is_literal`]).
fn cd_hazard(tokens: &[String]) -> Option<String> {
    let is_cd = |w: &str| {
        let w = w.trim_start_matches(['(', '{', ';']);
        matches!(w, "cd" | "chdir" | "pushd" | "popd")
            || ["cd ", "chdir ", "pushd ", "popd "]
                .iter()
                .any(|p| w.starts_with(p))
            || w.contains(";cd ")
            || w.contains("; cd ")
    };
    let mut hazard = None;
    let mut stack: Vec<u8> = Vec::new();
    let mut function_pending = false;
    // The loop keywords whose `do` is still to come: `true` for a
    // `for NAME` in command position, `false` for any other.
    let mut loop_heads: Vec<bool> = Vec::new();
    // For each open `do` body, whether it belongs to such a `for` loop.
    let mut loops: Vec<bool> = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let word = token.trim_start_matches(['(', ';']).trim_end_matches(';');
        if let Some((name, _)) = token.split_once('=')
            && matches!(
                name.trim_start_matches(['(', '{', ';']),
                "CDPATH" | "HOME" | "OLDPWD"
            )
        {
            hazard = Some(format!("the `{token}` the line sets"));
            break;
        }
        if word == "trap" && tokens[i + 1..].iter().take(1).any(|a| is_cd(a)) {
            hazard = Some("the `cd` in a trap".to_string());
            break;
        }
        if token.ends_with("()") || token == "()" || word == "function" {
            function_pending = true;
        }
        match word {
            "for" => loop_heads.push(
                in_command_position(tokens, i)
                    && tokens
                        .get(i + 1)
                        .is_some_and(|name| is_identifier(name.trim_end_matches(';'))),
            ),
            "while" | "until" | "select" => loop_heads.push(false),
            _ => {}
        }
        if word == "do" {
            stack.push(b'd');
            loops.push(loop_heads.pop().unwrap_or(false));
        } else if word == "done" || word == "}" {
            if stack.pop() == Some(b'd') {
                loops.pop();
            }
        } else if word.starts_with('{') {
            stack.push(if function_pending { b'f' } else { b'b' });
            function_pending = false;
        }
        if stack.iter().any(|&k| k != b'b')
            && is_cd(token)
            && !(stack.iter().all(|&k| k != b'f') && loop_cd_is_literal(tokens, i, &loops))
        {
            hazard = Some("the `cd` in a loop or function body".to_string());
            break;
        }
    }
    if hazard.is_none()
        && tokens
            .iter()
            .any(|t| t.contains("(){") && is_cd(t.split_once("(){").map_or("", |(_, b)| b)))
    {
        // A function body written as one word (`f(){ cd ..;}`).
        hazard = Some("the `cd` in a function body".to_string());
    }
    hazard
}

/// Programs that neither set a variable of the shell nor leave it a command
/// to run later. Named one by one: whatever is not here, or is not written
/// out (`re""ad`, `$c`), may do either.
const PLAIN_PROGRAMS: &[&str] = &[
    "awk", "cargo", "cat", "cd", "cp", "date", "diff", "echo", "find", "git", "go", "grep", "head",
    "ls", "make", "mkdir", "mv", "node", "npm", "pnpm", "pwd", "python", "python3", "rg", "rm",
    "sed", "sort", "tail", "touch", "true", "uniq", "wc", "yarn",
];

/// Whether `text` is a list of [`PLAIN_PROGRAMS`] and assignments of plain
/// text, joined by `;`, `&&`, `||`, `|` or a newline: no group, definition,
/// substitution, escape, here-document, subscript or background job, and no
/// expansion but `$NAME` and `${NAME}`.
fn runs_plain_programs(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut quote: Option<u8> = None;
    let mut commands: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            match text[i + 2..].split_once('}') {
                Some((name, _)) if is_identifier(name) => i += name.len() + 3,
                _ => return false,
            }
            continue;
        }
        if matches!(b, b'(' | b')' | b'{' | b'}' | b'[' | b'`' | b'\\')
            || bytes[i..].starts_with(b"<<")
        {
            return false;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if matches!(b, b'\'' | b'"') {
            quote = Some(b);
        } else if matches!(b, b';' | b'\n' | b'|') {
            commands.push(&text[start..i]);
            start = i + 1;
        } else if b == b'&' {
            if bytes.get(i + 1) == Some(&b'&') {
                commands.push(&text[start..i]);
                i += 1;
                start = i + 1;
            } else if i == 0 || bytes[i - 1] != b'>' {
                // `2>&1` is a redirection, any other `&` a background job.
                return false;
            }
        }
        i += 1;
        while !text.is_char_boundary(i) {
            i += 1;
        }
    }
    commands.push(&text[start..]);
    quote.is_none()
        && commands.iter().all(|command| {
            let mut words = command.split([' ', '\t']).filter(|w| !w.is_empty());
            match words.next() {
                None => true,
                Some(word) => match word.split_once('=') {
                    Some((name, value)) => {
                        is_identifier(name)
                            && !is_shell_owned(name)
                            && is_plain_path(value.strip_prefix('~').unwrap_or(value))
                            && words.next().is_none()
                    }
                    None => PLAIN_PROGRAMS.contains(&word),
                },
            }
        })
}

/// The part of `line` before its first top-level loop, when the shell runs
/// that part once, from start to end, before the loop: see
/// [`runs_plain_programs`].
fn straight_line_before_loop(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'(' | b')' | b'{' | b'}' | b'`' | b'\\') || bytes[i..].starts_with(b"<<") {
            return None;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        let separator = match b {
            b'\'' | b'"' => {
                quote = Some(b);
                0
            }
            b';' | b'\n' => 1,
            b'&' if bytes.get(i + 1) == Some(&b'&') => 2,
            // `2>&1` is a redirection, any other `&` a background job.
            b'&' if i > 0 && bytes[i - 1] == b'>' => 0,
            b'&' => return None,
            _ => 0,
        };
        if separator == 0 {
            i += 1;
            continue;
        }
        let next = line[i + separator..].split_whitespace().next();
        if next.is_some_and(|w| matches!(w, "for" | "while" | "until" | "select")) {
            let before = &line[..i];
            return runs_plain_programs(before).then_some(before);
        }
        i += separator;
    }
    None
}

/// A directory-change hazard that starts with a loop, held back while the
/// commands before that loop are judged (#2371).
pub(super) struct LoopHazard {
    /// The first command the hazard applies to, and its reason.
    pending: Option<(usize, String)>,
}

impl LoopHazard {
    /// Call before judging command `index` of the line.
    pub(super) fn reach(&mut self, index: usize) {
        if self.pending.as_ref().is_some_and(|(at, _)| index >= *at)
            && let Some((_, cause)) = self.pending.take()
        {
            LINE_CD_HAZARD.with(|h| *h.borrow_mut() = Some(cause));
        }
    }
}

/// Holds back the hazard of the top-level line `command` until its first
/// loop: `cd /tmp/x && git remote add …; for d in a; do cd /tmp/x/$d; done`
/// runs its first two commands once, in a directory the loop cannot change.
/// `commands` are the commands the caller judges in order, `split` how it
/// got them; the hazard applies to the whole line unless the commands of the
/// text before the loop are exactly the first ones. Call it right after
/// [`bind_loop_variables`], whose guard restores the enclosing hazard.
pub(super) fn hold_loop_hazard(
    command: &str,
    commands: &[String],
    split: impl Fn(&str) -> Option<Vec<String>>,
) -> LoopHazard {
    let at = is_top_level_line(command)
        .then(|| straight_line_before_loop(command))
        .flatten()
        .filter(|before| cd_hazard(&crate::shell_tokenize(before)).is_none())
        .and_then(split)
        .filter(|before| commands.starts_with(before))
        .map_or(0, |before| before.len());
    let pending = if at == 0 {
        None
    } else {
        LINE_CD_HAZARD
            .with(|h| h.borrow_mut().take())
            .map(|cause| (at, cause))
    };
    LoopHazard { pending }
}

/// Characters of a directory that no shell expands, splits or unquotes.
fn is_plain_path(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | ','))
}

/// Whether the shell itself gives variable `name` its value or changes it, so
/// that an assignment does not settle what it holds.
fn is_shell_owned(name: &str) -> bool {
    const OWNED: &[&str] = &[
        "_",
        "IFS",
        "PWD",
        "OLDPWD",
        "HOME",
        "CDPATH",
        "RANDOM",
        "SRANDOM",
        "SECONDS",
        "LINENO",
        "UID",
        "EUID",
        "GID",
        "EGID",
        "PPID",
        "GROUPS",
        "FUNCNAME",
        "DIRSTACK",
        "PIPESTATUS",
        "OPTARG",
        "OPTIND",
        "REPLY",
        "MAPFILE",
        "COPROC",
        "HISTCMD",
        "KEYBOARD_HACK",
        "SHLVL",
        "SHELLOPTS",
        "COLUMNS",
        "LINES",
        "TTYIDLE",
        "USERNAME",
        "path",
        "cdpath",
        "fpath",
        "argv",
        "status",
        "pipestatus",
        "dirstack",
        "reply",
        "match",
        "mbegin",
        "mend",
        // zsh keeps two names for one value: setting one sets the other.
        "MANPATH",
        "manpath",
        "MAILPATH",
        "mailpath",
        "MODULE_PATH",
        "module_path",
        "FIGNORE",
        "fignore",
        "PSVAR",
        "psvar",
        "HISTCHARS",
        "histchars",
        "WATCH",
        "watch",
        "prompt",
        "PS1",
        "PS2",
        "PS3",
        "PS4",
    ];
    OWNED.contains(&name)
        || ["BASH", "EPOCH", "COMP_", "ZSH", "PROMPT"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// The variables `line` opens with (`D=/tmp/x; cd $D`), each with its one
/// literal absolute value. Only assignments that run before everything else
/// on the line count, only of a variable the rest of the line does nothing
/// with but read it as `$D` or `${D}`, and only when nothing up to the last
/// `cd` can set a variable ([`runs_plain_programs`]).
fn fixed_directories(line: &str) -> Vec<(String, String)> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut fixed: Vec<(String, String)> = Vec::new();
    // Only what the shell skips too: after any other space (U+00A0, a form
    // feed) `D=/tmp/x` is the name of a command.
    let blank = [' ', '\t', '\n'];
    let mut rest = line.trim_start_matches(blank);
    while let Some((name, tail)) = rest.split_once('=')
        && is_identifier(name)
    {
        let (value, tail) = match tail.strip_prefix('"') {
            Some(quoted) => match quoted.split_once('"') {
                Some((value, tail)) if value.starts_with('/') => (value, tail),
                _ => break,
            },
            None => tail.split_at(
                tail.find(|c: char| c.is_whitespace() || matches!(c, ';' | '&'))
                    .unwrap_or(tail.len()),
            ),
        };
        // Anything else than plain text may fail or hold more commands
        // (`A=$(false) && D=/tmp/x`), so nothing after it surely runs.
        if !is_plain_path(value.strip_prefix('~').unwrap_or(value)) {
            break;
        }
        let absolute = value.starts_with('/') || value == "~" || value.starts_with("~/");
        let tail = tail.trim_start_matches([' ', '\t']);
        let Some(next) = tail
            .strip_prefix("&&")
            .or_else(|| tail.strip_prefix([';', '\n']))
        else {
            break;
        };
        // The shell may refuse to set its own variable (`UID=1`) and then
        // skip the rest of the input line, or give words another meaning.
        if is_shell_owned(name) {
            return Vec::new();
        }
        if absolute {
            fixed.push((name.to_string(), value.to_string()));
        }
        rest = next.trim_start_matches(blank);
    }
    let Some(last_cd) = rest
        .match_indices("cd")
        .filter(|(at, _)| !rest[..*at].ends_with(is_word) && !rest[at + 2..].starts_with(is_word))
        .last()
        .map(|(at, _)| at)
    else {
        return Vec::new();
    };
    if !runs_plain_programs(&rest[..last_cd]) {
        return Vec::new();
    }
    fixed.retain(|(name, _)| {
        let mentions = line
            .match_indices(name.as_str())
            .filter(|(at, _)| {
                !line[..*at].ends_with(is_word) && !line[at + name.len()..].starts_with(is_word)
            })
            .filter(|(at, _)| {
                let (before, after) = (&line[..*at], &line[at + name.len()..]);
                !(before.ends_with('$') || (before.ends_with("${") && after.starts_with('}')))
            })
            .count();
        // The assignment itself is the one mention that is no read.
        mentions == 1
    });
    fixed
}

/// The directory of a segment that is exactly `cd $D`, `cd "${D}/sub"` or
/// the like, with `D` one of the line's [`fixed_directories`] (#2375).
fn fixed_cd_word(segment: &str) -> Option<String> {
    let word = segment
        .trim()
        .strip_prefix("cd")?
        .strip_prefix([' ', '\t'])?
        .trim();
    let word = word
        .strip_prefix('"')
        .map_or(Some(word), |quoted| quoted.strip_suffix('"'))?;
    let name = word.strip_prefix('$')?;
    let (name, rest) = match name.strip_prefix('{') {
        Some(braced) => braced.split_once('}')?,
        None => name.split_at(name.find('/').unwrap_or(name.len())),
    };
    if !(rest.is_empty() || rest.starts_with('/')) || !is_plain_path(rest) {
        return None;
    }
    LINE_FIXED_DIRS.with(|f| {
        f.borrow()
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| format!("{value}{rest}"))
    })
}

/// The values a function's positional parameters may stand for: every word
/// any call of a local function passes it (`f() { rm -rf "$1"; }; f ~/x`).
fn positional_values(tokens: &[String], functions: &[String]) -> Vec<String> {
    let mut values = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let word = token.trim_start_matches(['(', '{', ';']);
        let call = word.trim_end_matches(';');
        if !functions.iter().any(|f| f == call) || word.ends_with("()") {
            continue;
        }
        if tokens.get(i + 1).is_some_and(|n| n == "()") || word.ends_with(';') {
            continue;
        }
        for arg in &tokens[i + 1..] {
            if matches!(arg.as_str(), ";" | "&&" | "||" | "|" | "&" | "}" | ")") {
                break;
            }
            let last = arg.ends_with(';');
            let arg = arg.trim_end_matches(';');
            if !arg.is_empty() {
                values.push(arg.to_string());
            }
            if last {
                break;
            }
        }
    }
    values
}

/// Brace expansion of one word (`lean-{ctx,x}` → `lean-ctx`, `lean-x`).
/// A list this check does not expand (a sequence, too many words) is
/// replaced from its `{` by `*`, which the path checks read as a glob.
fn expand_braces(word: &str) -> Vec<String> {
    const MAX_WORDS: usize = 64;
    let bytes = word.as_bytes();
    let mut open = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'{' if i == 0 || bytes[i - 1] != b'$' => {
                open = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let Some(open) = open else {
        return vec![word.to_string()];
    };
    let mut depth = 0usize;
    let mut close = None;
    let mut commas = Vec::new();
    for (k, &c) in bytes.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(k);
                    break;
                }
            }
            b',' if depth == 1 => commas.push(k),
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![word.to_string()];
    };
    let (head, tail) = (&word[..open], &word[close + 1..]);
    let inner = &word[open + 1..close];
    if commas.is_empty() {
        if inner.contains("..") {
            return vec![format!("{head}*")];
        }
        // `{x}` is no list: keep it and expand what follows.
        return expand_braces(tail)
            .into_iter()
            .map(|t| format!("{head}{{{inner}}}{t}"))
            .collect();
    }
    let mut parts = Vec::new();
    let mut start = open + 1;
    for &c in commas.iter().chain(std::iter::once(&close)) {
        parts.push(&word[start..c]);
        start = c + 1;
    }
    let mut out = Vec::new();
    for part in parts {
        for expanded in expand_braces(&format!("{head}{part}{tail}")) {
            if out.len() >= MAX_WORDS {
                return vec![format!("{head}*")];
            }
            out.push(expanded);
        }
    }
    out
}

/// `date` format conversions whose output is digits only (or a sign and
/// digits), in every locale: no `/`, `.`, `\` or space.
const BOUNDED_DATE_CONVERSIONS: &str = "YymdHIMSsjuwVGgCz%";

/// Whether `inner` (the text of a `$(…)`) is a `date` call whose output
/// cannot hold a `/`, `.` or `\`: `date`, optional `-u`/`--utc`, and one
/// `+FORMAT` of letters, digits, `-`, `_` and the conversions in
/// [`BOUNDED_DATE_CONVERSIONS`]. Anything else is a run-time value this
/// check cannot bound.
fn bounded_date(inner: &str) -> bool {
    let mut words = inner.split([' ', '\t']).filter(|w| !w.is_empty());
    if words.next() != Some("date") {
        return false;
    }
    let mut format = None;
    for word in words {
        match word {
            "-u" | "--utc" | "--universal" => {}
            _ if format.is_none() && word.starts_with('+') => format = Some(&word[1..]),
            _ => return false,
        }
    }
    let Some(format) = format else {
        return false;
    };
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        let ok = match c {
            '%' => chars
                .next()
                .is_some_and(|k| BOUNDED_DATE_CONVERSIONS.contains(k)),
            c => c.is_ascii_alphanumeric() || c == '-' || c == '_',
        };
        if !ok {
            return false;
        }
    }
    true
}

/// #2267: an assigned value that keeps its literal text when every command
/// substitution in it has bounded output (see [`bounded_date`]): the value
/// with each substitution spelled as `*`, so the later checks judge it as a
/// relative glob (`.git/backups/x.$(date +%s).bak` → `.git/backups/x.*.bak`).
/// `None` (the value stays opaque, fail closed) unless the literal text
/// before the first substitution is a relative path that cannot leave the
/// working directory: not empty, no leading `/`, `~`, `\`, `-` or drive, no
/// `..`, no quote, escape, glob, `${…}` or `$NAME` (only `$$`), and the line
/// redefines no `date` (a function, an alias, `PATH`). A PowerShell host
/// reads `$(…)` differently and is not followed.
fn literal_binding(value: &str, tokens: &[String]) -> Option<String> {
    use crate::ps_statements::{Mode, host_mode};
    if host_mode() == Mode::PowerShell
        || !value.contains("$(")
        || value.starts_with(['/', '~', '\\', '-', '$', '('])
        || value.as_bytes().get(1) == Some(&b':')
        || value.contains(['`', '\'', '"', '\\', '*', '?', '[', '{', '\n'])
        || value.contains("..")
        || defined_functions(tokens).iter().any(|f| f == "date")
        || tokens.iter().any(|t| {
            let t = t.trim_start_matches(['(', '{', ';']);
            matches!(t, "alias" | "hash" | "enable" | "unalias")
                || t.split_once('=').is_some_and(|(n, _)| n == "PATH")
        })
    {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let next = value[i..].find('$').map_or(value.len(), |k| i + k);
            out.push_str(&value[i..next]);
            i = next;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'$') => {
                out.push_str("$$");
                i += 2;
            }
            Some(b'(') if bytes.get(i + 2) != Some(&b'(') => {
                let close = matching_paren(bytes, i + 1)?;
                if !bounded_date(&value[i + 2..close]) {
                    return None;
                }
                out.push('*');
                i = close + 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

pub(super) fn bind_into_line(command: &str) {
    let tokens = crate::shell_tokenize(command);
    if let Some(hazard) = cd_hazard(&tokens) {
        LINE_CD_HAZARD.with(|h| *h.borrow_mut() = Some(hazard));
    }
    let mut bound: Vec<(String, Vec<String>)> = Vec::new();
    let functions = defined_functions(&tokens);
    let positional = positional_values(&tokens, &functions);
    if !positional.is_empty() {
        for name in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "@", "*"] {
            bound.push((name.to_string(), positional.clone()));
        }
    }
    let opaque = opaque_values();
    let bind_opaque = |bound: &mut Vec<(String, Vec<String>)>, name: &str| {
        if let Some((_, values)) = bound.iter_mut().find(|(n, _)| n == name) {
            for v in &opaque {
                if !values.contains(v) {
                    values.push(v.clone());
                }
            }
        } else {
            bound.push((name.to_string(), opaque.clone()));
        }
    };
    for (i, token) in tokens.iter().enumerate() {
        let program = token.trim_start_matches(['(', '{', ';']);
        if matches!(
            program,
            "read" | "mapfile" | "readarray" | "getopts" | "printf"
        ) {
            for name in opaque_targets(&tokens, i) {
                bind_opaque(&mut bound, &name);
            }
        }
        // `set -- a b` / `set a b`: new positional parameters.
        if program == "set"
            && tokens
                .get(i + 1)
                .is_some_and(|w| w == "--" || !w.starts_with(['-', '+']))
        {
            for name in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "@", "*"] {
                bind_opaque(&mut bound, name);
            }
        }
        // An array or a value built at run time (`a=(x ~/s)`, `d=$(…)`,
        // `d+=x`): this check does not follow it.
        if let Some((name, value)) = token.split_once('=') {
            let name = name.trim_start_matches(['(', '{', ';']);
            let appended = name.strip_suffix('+');
            let name = appended.unwrap_or(name);
            if is_identifier(name)
                && (appended.is_some()
                    || value.starts_with('(')
                    || value.contains("$(")
                    || value.contains('`')
                    || value.contains("${!"))
                && (appended.is_some()
                    || literal_binding(value.trim_end_matches(';'), &tokens).is_none())
            {
                bind_opaque(&mut bound, name);
            }
        }
        // `${d:=value}` / `${d=value}` assigns `d` where it expands.
        let mut rest = token.as_str();
        while let Some(at) = rest.find("${") {
            let body = &rest[at + 2..];
            let name_len = body
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(body.len());
            let (name, op) = body.split_at(name_len);
            if is_identifier(name) && (op.starts_with(":=") || op.starts_with('=')) {
                bind_opaque(&mut bound, name);
            }
            rest = body;
        }
    }
    for (i, token) in tokens.iter().enumerate() {
        if !matches!(token.trim_start_matches(['(', '{']), "for" | "select") {
            continue;
        }
        let Some(name) = tokens.get(i + 1).map(|n| n.trim_end_matches(';')) else {
            continue;
        };
        if !is_identifier(name) {
            continue;
        }
        if tokens.get(i + 2).map(String::as_str) != Some("in") {
            // `for x; do` / `for x do`: the positional parameters.
            if tokens[i + 1].ends_with(';') || tokens.get(i + 2).is_some_and(|w| w == "do") {
                bound.push((name.to_string(), positional.clone()));
            }
            continue;
        }
        let mut words = Vec::new();
        for word in &tokens[i + 3..] {
            if word == "do" || word.starts_with(';') {
                break;
            }
            if let Some(last) = word.strip_suffix(';') {
                if !last.is_empty() {
                    words.push(last.to_string());
                }
                break;
            }
            words.push(word.clone());
        }
        bound.push((name.to_string(), words));
    }
    // GHSA-cfmv-qg29-3rvp: `NAME=value` anywhere on the line (a prefix,
    // `export`, `local`, a group): NAME may stand for that value. A variable
    // the environment gives a meaning to (`HOME`, `XDG_CONFIG_HOME`) may
    // also still stand for it (the scan is flow-insensitive).
    let homes = homes();
    for token in &tokens {
        let Some((name, value)) = token.split_once('=') else {
            continue;
        };
        let name = name.trim_start_matches(['(', '{', ';']);
        let value = value.trim_end_matches(';');
        if !is_identifier(name) || value.starts_with('(') {
            continue;
        }
        // #2267: literal text around a bounded substitution stays literal.
        let literal = literal_binding(value, &tokens);
        let value = literal.as_deref().unwrap_or(value);
        if let Some((_, values)) = bound.iter_mut().find(|(n, _)| n == name) {
            if !values.iter().any(|v| v == value) {
                values.push(value.to_string());
            }
        } else {
            let mut values = vec![value.to_string()];
            if homes.iter().any(|h| variable_base(name, h).is_some()) {
                values.push(format!("${{{name}}}"));
            }
            bound.push((name.to_string(), values));
        }
    }
    if bound.is_empty() {
        return;
    }
    // `e=$d/x`: e stands for what `$d/x` does, for every value of `d`.
    for _ in 0..4 {
        let snapshot = bound.clone();
        let mut changed = false;
        for (name, values) in &mut bound {
            let mut next: Vec<String> = Vec::new();
            for value in values.iter() {
                let mut expanded = vec![value.clone()];
                for (var, words) in &snapshot {
                    if var == name || !expanded.iter().any(|e| expands(e, var)) {
                        continue;
                    }
                    expanded = expanded
                        .iter()
                        .flat_map(|e| words.iter().map(move |w| substitute(e, var, w)))
                        .collect();
                    if expanded.len() > MAX_BOUND_VALUES {
                        break;
                    }
                }
                for e in expanded {
                    if !next.contains(&e) {
                        next.push(e);
                    }
                }
            }
            if next.len() > MAX_BOUND_VALUES {
                // Too many to follow: it may stand for anything.
                next.clone_from(&opaque);
            }
            if next != *values {
                *values = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    LINE_VARS.with(|v| v.borrow_mut().extend(bound));
}

/// `word` with a leading directory-stack tilde spelled as the variable it
/// stands for: `~+` as `${PWD}`, `~-` as `${OLDPWD}`, and `~N`/`~+N`/`~-N`
/// (a `pushd` stack entry, not tracked) as the opaque value.
fn directory_stack_tilde(word: &str, opaque: &str) -> String {
    let Some(rest) = word.strip_prefix('~') else {
        return word.to_string();
    };
    let sign_len = usize::from(rest.starts_with(['+', '-']));
    let digits = rest[sign_len..]
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len() - sign_len);
    let end = sign_len + digits;
    if end == 0 || !(rest.len() == end || rest[end..].starts_with('/')) {
        return word.to_string();
    }
    let head = match (&rest[..sign_len], digits) {
        ("+", 0) => "${PWD}",
        ("-", 0) => "${OLDPWD}",
        _ => opaque,
    };
    format!("{head}{}", &rest[end..])
}

/// `token` with every command substitution (`$(…)`, `` `…` ``) replaced by
/// lean-ctx's state directory (fail closed): its output is a run-time value
/// this check cannot know. Arithmetic (`$((…))`) is left as it is.
fn opaque_substitutions(token: &str, opaque: &str) -> String {
    if !token.contains("$(") && !token.contains('`') {
        return token.to_string();
    }
    let bytes = token.as_bytes();
    let mut out = String::with_capacity(token.len());
    let (mut i, mut last) = (0, 0);
    while i < bytes.len() {
        let end = if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'(') {
            let close = matching_paren(bytes, i + 1);
            // `$((…))` is arithmetic only when the inner group closes right
            // before the outer one; `$((cmd) )` is a subshell substitution.
            if bytes.get(i + 2) == Some(&b'(')
                && let (Some(inner), Some(outer)) = (matching_paren(bytes, i + 2), close)
                && inner + 1 == outer
            {
                i = outer + 1;
                continue;
            }
            close.map_or(bytes.len(), |c| c + 1)
        } else if bytes[i] == b'`' {
            token[i + 1..].find('`').map_or(bytes.len(), |k| i + k + 2)
        } else {
            i += 1;
            continue;
        };
        out.push_str(&token[last..i]);
        out.push_str(opaque);
        i = end;
        last = end;
    }
    out.push_str(&token[last..]);
    out
}

/// The index of the `)` closing the `(` at `open`, if any.
fn matching_paren(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, b) in bytes.iter().enumerate().skip(open) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// The length of a `${…}` body starting right after `${`, nested braces
/// included; `None` when it is not closed.
fn expansion_body_len(inner: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return Some(i),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The words `token` may stand for, with every expansion this check cannot
/// evaluate replaced by lean-ctx's state directory (fail closed): an
/// indirection (`${!r}`), an operator on a bound variable (`${d/x/y}`,
/// `${d%/*}`, `${@:1}`) and a value-changing operator on any other variable
/// (`${HOME%/}`). A default or alternative (`${d:-w}`, `${d=w}`,
/// `${d:+w}`) is judged both ways: as the variable and as the word.
fn opaque_expansions(token: &str, bound: &[(String, Vec<String>)], opaque: &str) -> Vec<String> {
    if !token.contains("${") {
        return vec![token.to_string()];
    }
    let mut outs = vec![String::with_capacity(token.len())];
    let push = |outs: &mut Vec<String>, alternatives: &[String]| {
        *outs = outs
            .iter()
            .flat_map(|o| alternatives.iter().map(move |a| format!("{o}{a}")))
            .collect();
    };
    let mut rest = token;
    while let Some(at) = rest.find("${") {
        push(&mut outs, &[rest[..at].to_string()]);
        let inner = &rest[at + 2..];
        let Some(close) = expansion_body_len(inner) else {
            push(&mut outs, &[rest[at..].to_string()]);
            return outs;
        };
        let body = &inner[..close];
        let name_len = body
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '@' || c == '*'))
            .unwrap_or(body.len());
        let (name, op) = body.split_at(name_len);
        let plain = || format!("${{{name}}}");
        let alternatives: Vec<String> = if body.starts_with('!') {
            vec![opaque.to_string()]
        } else if op.is_empty() || op.starts_with('[') {
            vec![rest[at..=at + 2 + close].to_string()]
        } else if bound.iter().any(|(n, _)| n == name) {
            // #2320: a prefix or suffix removal on literal values is worked
            // out per value by [`substitute`]; any other operator is not.
            let trimmable = bound
                .iter()
                .filter(|(n, _)| n == name)
                .all(|(_, values)| values.iter().all(|v| trim_expansion(v, op).is_some()));
            if trimmable {
                vec![rest[at..=at + 2 + close].to_string()]
            } else {
                vec![opaque.to_string()]
            }
        } else if let Some(word) = [":-", ":=", "-", "="]
            .iter()
            .find_map(|p| op.strip_prefix(p))
        {
            let mut words = vec![plain()];
            words.extend(opaque_expansions(word, bound, opaque));
            words
        } else if let Some(word) = [":+", "+"].iter().find_map(|p| op.strip_prefix(p)) {
            let mut words = vec![String::new()];
            words.extend(opaque_expansions(word, bound, opaque));
            words
        } else {
            vec![opaque.to_string()]
        };
        push(&mut outs, &alternatives);
        if outs.len() > MAX_VARIANTS {
            return vec![opaque.to_string()];
        }
        rest = &inner[close + 1..];
    }
    push(&mut outs, &[rest.to_string()]);
    outs
}

/// The words of a command with one choice of values for its variables.
struct BoundVariant {
    words: Vec<String>,
    /// A run-time value stands alone: only a program that writes through it
    /// counts.
    opaque: bool,
    /// The words hold a run-time value, read as lean-ctx's state.
    runtime: bool,
    /// The same words with every run-time value outside the state: a command
    /// refused in this form too names the state itself (GH #2354).
    elsewhere: Vec<String>,
}

/// `tokens` once for every combination of the values of the bound loop
/// variables they expand (just `tokens` when they expand none); `None`
/// when there are too many to judge.
fn bound_variants(tokens: &[String]) -> Option<Vec<BoundVariant>> {
    let variants = expanded_variants(tokens)?;
    let marked = opaque_values();
    let below: Vec<String> = marked.iter().map(|v| format!("{v}/")).collect();
    Some(
        variants
            .into_iter()
            .map(|variant| {
                let elsewhere = variant
                    .iter()
                    .map(|t| {
                        let harmless = marked
                            .iter()
                            .fold(t.clone(), |t, v| t.replace(v.as_str(), "/dev/null"));
                        unmark_literals(&harmless)
                    })
                    .collect();
                // A run-time value inside a word (`~/.config/"$d"`,
                // `lean"$d"`) may complete it to any name there: read as a
                // glob (`~/.config/*`). After an `=` it is the whole value.
                let mut embedded = false;
                let variant: Vec<String> = variant
                    .into_iter()
                    .map(|t| {
                        let mut t = t;
                        for v in &marked {
                            while let Some(at) = t.find(v.as_str()) {
                                if at == 0 || t[..at].ends_with('=') {
                                    break;
                                }
                                t.replace_range(at..at + v.len(), "*");
                                embedded = true;
                            }
                        }
                        t
                    })
                    .collect();
                // A run-time value used as a directory (`"$d/x.db"`) names a
                // path under it, whatever the program: judged like a literal.
                let runtime = variant.iter().any(|t| t.contains(OPAQUE_MARK));
                let opaque = !embedded
                    && runtime
                    && !variant.iter().any(|t| below.iter().any(|b| t.contains(b)));
                let words = variant
                    .into_iter()
                    .map(|t| unmark_literals(&t.replace(OPAQUE_MARK, "")))
                    .collect();
                BoundVariant {
                    words,
                    opaque,
                    runtime,
                    elsewhere,
                }
            })
            .collect(),
    )
}

/// A working directory as `$PWD` spells it. A resolved Windows path carries
/// the verbatim prefix (`\\?\D:\tmp`, `\\?\UNC\host\share`), which no shell
/// shows and whose `?` would read as a glob over the whole drive; it is
/// written in its ordinary form (`D:\tmp`, `\\host\share`).
fn shell_pwd(dir: &std::path::Path) -> String {
    let text = dir.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text,
    }
}

/// [`bound_variants`] before the opaque marks are taken out.
fn expanded_variants(tokens: &[String]) -> Option<Vec<Vec<String>>> {
    let mut vars = LINE_VARS.with(|v| v.borrow().clone());
    let opaque = opaque_values().into_iter().next().unwrap_or_default();
    // Variables the shell itself keeps: `$PWD` is where this segment runs,
    // `$OLDPWD` and `$_` hold values this check does not track.
    let pwd = line_cwds().map_or_else(
        || vec![opaque.clone()],
        |dirs| dirs.iter().map(|d| shell_pwd(d)).collect(),
    );
    for (name, values) in [
        ("PWD", pwd),
        ("OLDPWD", vec![opaque.clone()]),
        ("_", vec![opaque.clone()]),
    ] {
        match vars.iter_mut().find(|(n, _)| n == name) {
            Some((_, bound)) => bound.extend(values),
            None => vars.push((name.to_string(), values)),
        }
    }
    let mut variants: Vec<Vec<String>> = vec![Vec::new()];
    for token in tokens {
        let token = opaque_substitutions(&directory_stack_tilde(token, &opaque), &opaque);
        let alternatives: Vec<Vec<String>> = opaque_expansions(&token, &vars, &opaque)
            .iter()
            .map(|t| expand_braces(t))
            .collect();
        if variants.len() * alternatives.len() > MAX_VARIANTS {
            return None;
        }
        variants = variants
            .iter()
            .flat_map(|variant| {
                alternatives.iter().map(move |words| {
                    let mut next = variant.clone();
                    next.extend(words.iter().cloned());
                    next
                })
            })
            .collect();
    }
    for (name, values) in &vars {
        if !variants.iter().any(|v| v.iter().any(|t| expands(t, name))) {
            continue;
        }
        if values.len() > MAX_BOUND_VALUES || variants.len() * values.len().max(1) > MAX_VARIANTS {
            return None;
        }
        variants = variants
            .iter()
            .flat_map(|variant| {
                values.iter().map(move |value| {
                    variant
                        .iter()
                        .map(|t| substitute(t, name, value))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        if variants.is_empty() {
            // `for d in; do …` runs no body.
            return Some(variants);
        }
    }
    Some(variants)
}

thread_local! {
    /// The directory the checked command will run in, when the caller
    /// knows it (ctx_shell's `cwd`, a hook payload's `cwd`).
    static RUN_CWD: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with relative paths resolved against `cwd`, the directory the
/// checked command runs in, instead of this process's own.
pub fn with_run_cwd<T>(cwd: Option<std::path::PathBuf>, f: impl FnOnce() -> T) -> T {
    let previous = RUN_CWD.with(|c| c.replace(cwd));
    let out = f();
    RUN_CWD.with(|c| *c.borrow_mut() = previous);
    out
}

/// The directory a line starts in.
fn start_cwd() -> Option<std::path::PathBuf> {
    RUN_CWD
        .with(|c| c.borrow().clone())
        .or_else(|| std::env::current_dir().ok())
}

/// Every directory relative words may resolve against, `None` when unknown.
fn line_cwds() -> Option<Vec<std::path::PathBuf>> {
    if LINE_CD_HAZARD.with(|h| h.borrow().is_some()) {
        return None;
    }
    match LINE_CWD.with(|c| c.borrow().clone()) {
        LineCwd::Process => start_cwd().map(|d| vec![d]),
        LineCwd::At(dirs) => Some(dirs),
        LineCwd::Unknown(_) => None,
    }
}

/// Whether the line may have left the directory it started in.
pub(super) fn line_changed_directory() -> bool {
    LINE_CWD.with(|c| !matches!(*c.borrow(), LineCwd::Process))
}

/// Why relative words cannot be placed, when [`line_cwds`] is `None`: the
/// directory change this check could not follow, as written.
fn unknown_cwd_cause() -> String {
    if let Some(hazard) = LINE_CD_HAZARD.with(|h| h.borrow().clone()) {
        return hazard;
    }
    match LINE_CWD.with(|c| c.borrow().clone()) {
        LineCwd::Unknown(change) => format!("the earlier `{change}`"),
        LineCwd::Process | LineCwd::At(_) => "the unreadable working directory".to_string(),
    }
}

/// Follows a `cd`/`pushd`/`popd` segment. The directory it names joins the
/// ones the shell may already be in (the `cd` may fail); one this check
/// cannot tell makes the working directory unknown for the rest of the line.
fn follow_directory_change(tokens: &[String], homes: &[std::path::PathBuf]) {
    let target = tokens[1..]
        .iter()
        .find(|t| !t.starts_with('-') || t.as_str() == "-");
    let unknown = || LineCwd::Unknown(tokens.join(" "));
    // Only the leading literal `cd` of a git chain places its git commands
    // (gh-2276); any other directory change ends that.
    let first_change = matches!(LINE_CWD.with(|c| c.borrow().clone()), LineCwd::Process);
    let anchor = LINE_CD_ANCHOR.with(|a| a.borrow().clone());
    LINE_GIT_CWD.with(|g| *g.borrow_mut() = None);
    let Some(mut dirs) = line_cwds() else {
        return;
    };
    let hazard = LINE_CD_HAZARD.with(|h| h.borrow().clone());
    let cdpath_set = std::env::var_os("CDPATH").is_some_and(|v| !v.is_empty());
    let targets: Option<Vec<std::path::PathBuf>> = match (tokens[0].as_str(), target) {
        _ if hazard.is_some() => None,
        ("popd", _) => None,
        (_, None) => homes.first().map(|h| vec![h.clone()]),
        (_, Some(word)) if word == "-" || word.contains(['$', '`', '*', '?', '[', '{']) => None,
        // `CDPATH` may move a relative `cd` anywhere.
        (_, Some(word)) if cdpath_set && !word.starts_with(['/', '~', '.']) => None,
        (_, Some(word)) => {
            let mut paths = as_paths(word, homes);
            for physical in physical_cd_targets(word, homes) {
                if !paths.contains(&physical) {
                    paths.push(physical);
                }
            }
            Some(paths).filter(|p| !p.is_empty())
        }
    };
    let next = match targets {
        Some(targets) => {
            // The filesystem root is no ancestor this check knows of (see
            // `ancestor_of`), so a chain there keeps the run directory.
            if first_change
                && tokens.len() == 2
                && tokens[0] == "cd"
                && anchor.as_deref() == Some(tokens[1].as_str())
                && targets.iter().all(|t| t.parent().is_some())
            {
                LINE_GIT_CWD.with(|g| *g.borrow_mut() = Some(targets.clone()));
            }
            for t in targets {
                if !dirs.contains(&t) {
                    dirs.push(t);
                }
            }
            if dirs.len() > MAX_LINE_CWDS {
                unknown()
            } else {
                LineCwd::At(dirs)
            }
        }
        None => match hazard {
            Some(cause) => LineCwd::Unknown(format!("{} ({cause})", tokens.join(" "))),
            None => unknown(),
        },
    };
    LINE_CWD.with(|c| *c.borrow_mut() = next);
}

/// Where `cd WORD` lands when the shell resolves a `..` in it physically:
/// bash falls back to the path as written when the lexical one (`link/..`
/// read as the directory holding `link`) does not exist, and the kernel
/// then follows `link` before its `..`. Empty when the word has no `..` or
/// that path does not exist (the `cd` then fails).
fn physical_cd_targets(word: &str, homes: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    if !word.split(['/', '\\']).any(|part| part == "..") {
        return Vec::new();
    }
    let written: Vec<std::path::PathBuf> =
        if word.starts_with('/') || std::path::Path::new(word).is_absolute() {
            vec![std::path::PathBuf::from(word)]
        } else if let Some(rest) = word.strip_prefix("~/").or((word == "~").then_some("")) {
            homes.iter().map(|home| home.join(rest)).collect()
        } else if word.starts_with(['~', '$']) {
            Vec::new()
        } else {
            line_cwds()
                .unwrap_or_default()
                .iter()
                .map(|cwd| cwd.join(word))
                .collect()
        };
    written
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect()
}

/// The directory word of a line that is exactly `cd DIR && git … [&& git …]`
/// (gh-2276): `&&` runs each git command only after the `cd` succeeded, so
/// they run in DIR and nowhere else, as with `git -C DIR`. Only a form the
/// shell resolves the same way everywhere counts: an absolute, `~`, `~/…`,
/// `./…` or `../…` word of plain characters (no variable, glob, quote,
/// escape or option; a bare relative name may follow `CDPATH`), no group,
/// subshell or substitution anywhere on the line, and nothing but `git`
/// after the `cd` (no other program can move the shell between them).
fn git_chain_cd_word(command: &str) -> Option<String> {
    use crate::tokenizer::{Separator, segments_with_separators};
    if command.contains(['`', '(', ')', '{', '}', '\\', '\n', '\r']) {
        return None;
    }
    let segments = segments_with_separators(command);
    let ((first, _), rest) = segments.split_first()?;
    if rest.is_empty() {
        return None;
    }
    let last = segments.len() - 1;
    let chained = segments.iter().enumerate().all(|(k, (_, sep))| {
        if k == last {
            sep.is_none()
        } else {
            *sep == Some(Separator::And)
        }
    });
    if !chained {
        return None;
    }
    let mut words = first.split_whitespace();
    if words.next() != Some("cd") {
        return None;
    }
    let word = words.next()?;
    if words.next().is_some() {
        return None;
    }
    let plain = |text: &str| {
        text.chars().all(|c| {
            c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | ':' | ',')
        })
    };
    let shaped = word.starts_with('/')
        || matches!(word, "~" | "." | "..")
        || ["~/", "./", "../"].iter().any(|p| word.starts_with(p));
    let body = word.strip_prefix('~').unwrap_or(word);
    if !shaped || !plain(body) {
        return None;
    }
    rest.iter()
        .all(|(segment, _)| segment.split_whitespace().next() == Some("git"))
        .then(|| word.to_string())
}

/// lean-ctx's own config, data and state directories: the worker pause,
/// held claims, verification nonces, opt-in caches and keys, the event log,
/// ledgers and captured agent session ids live there — as this process
/// resolves them and at the real user's home, where the shell-security
/// policy lives (`config::shell_policy`).
fn protected_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = [
        lean_ctx::core::paths::config_dir_read_only(),
        lean_ctx::core::paths::data_dir_read_only(),
        lean_ctx::core::paths::state_dir_read_only(),
    ]
    .into_iter()
    .filter_map(Result::ok)
    .collect();
    if let Some(home) = lean_ctx::core::config::shell_policy::real_user_home() {
        dirs.push(home.join(".config").join("lean-ctx"));
        dirs.push(home.join(".local").join("share").join("lean-ctx"));
        dirs.push(home.join(".local").join("state").join("lean-ctx"));
        dirs.push(home.join(".lean-ctx"));
    }
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    for dir in dirs {
        for candidate in [resolve_existing(&dir), dir] {
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// The home directories `~` and `$HOME` may stand for: the environment's
/// and the real user's.
fn homes() -> Vec<std::path::PathBuf> {
    let mut homes: Vec<std::path::PathBuf> = Vec::new();
    for home in [
        dirs::home_dir(),
        lean_ctx::core::config::shell_policy::real_user_home(),
    ]
    .into_iter()
    .flatten()
    {
        if !homes.contains(&home) {
            homes.push(home);
        }
    }
    homes
}

/// Most symlinks [`resolve_existing`] follows through dangling links (the
/// kernel's own `ELOOP` bound).
const MAX_DANGLING_HOPS: usize = 40;

/// `path` with its longest existing ancestor resolved through symlinks, so
/// `/tmp/link/config.toml` names the directory the link points to. A
/// dangling link on the way is followed to its target as well: a link to a
/// state directory that does not exist yet still names that directory.
fn resolve_existing(path: &std::path::Path) -> std::path::PathBuf {
    resolve_existing_within(path, MAX_DANGLING_HOPS)
}

fn resolve_existing_within(path: &std::path::Path, hops: usize) -> std::path::PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = path.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&probe) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        if hops > 0
            && let Ok(target) = std::fs::read_link(&probe)
        {
            let mut next = match probe.parent() {
                Some(parent) if target.is_relative() => parent.join(target),
                _ => target,
            };
            for part in rest.iter().rev() {
                next.push(part);
            }
            return resolve_existing_within(&lexically_normal(&next), hops - 1);
        }
        match (
            probe.file_name().map(std::ffi::OsStr::to_os_string),
            probe.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                probe = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `path` with `.` dropped and `..` taken lexically.
fn lexically_normal(path: &std::path::Path) -> std::path::PathBuf {
    let mut normal = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                normal.pop();
            }
            std::path::Component::CurDir => {}
            other => normal.push(other),
        }
    }
    normal
}

/// Variables a path may start with, and what they stand for under `home`.
fn variable_base(name: &str, home: &std::path::Path) -> Option<std::path::PathBuf> {
    let from_env = |var: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    };
    Some(match name {
        "HOME" | "USERPROFILE" => home.to_path_buf(),
        "XDG_CONFIG_HOME" => from_env(name).unwrap_or_else(|| home.join(".config")),
        "XDG_DATA_HOME" => from_env(name).unwrap_or_else(|| home.join(".local").join("share")),
        "XDG_STATE_HOME" => from_env(name).unwrap_or_else(|| home.join(".local").join("state")),
        "APPDATA" => from_env(name).unwrap_or_else(|| home.join("AppData").join("Roaming")),
        "LOCALAPPDATA" => from_env(name).unwrap_or_else(|| home.join("AppData").join("Local")),
        // lean-ctx's own directory overrides; unset, they stand for the
        // default directory they would move.
        "LEAN_CTX_CONFIG_DIR" => {
            from_env(name).unwrap_or_else(|| home.join(".config").join("lean-ctx"))
        }
        "LEAN_CTX_DATA_DIR" => {
            from_env(name).unwrap_or_else(|| home.join(".local").join("share").join("lean-ctx"))
        }
        "LEAN_CTX_STATE_DIR" => {
            from_env(name).unwrap_or_else(|| home.join(".local").join("state").join("lean-ctx"))
        }
        _ => return None,
    })
}

/// Splits `$NAME/rest`, `${NAME}/rest`, `$env:NAME\rest` (PowerShell) into
/// the variable name and the rest after its separator.
fn split_variable(raw: &str) -> Option<(&str, &str)> {
    let body = raw
        .strip_prefix("$env:")
        .or_else(|| raw.strip_prefix("$ENV:"))
        .or_else(|| raw.strip_prefix('$'))?;
    let (name, rest) = if let Some(braced) = body.strip_prefix('{') {
        let close = braced.find('}')?;
        (&braced[..close], &braced[close + 1..])
    } else {
        let end = body
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(body.len());
        (&body[..end], &body[end..])
    };
    if !(rest.is_empty() || rest.starts_with(['/', '\\'])) {
        return None;
    }
    Some((name, rest.trim_start_matches(['/', '\\'])))
}

/// `token` as absolute, lexically normalised paths, one per home `~` may
/// stand for (`~`, `~user`, `$HOME`, `${XDG_CONFIG_HOME}`, `$env:APPDATA`
/// and drive paths expanded; `key=value` forms such as `dd of=…` read by
/// value), each also with its existing ancestors resolved through symlinks.
fn as_paths(token: &str, homes: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    // `key=value` (`dd of=…`, `--out=…`) is read by value; `=~` is no key.
    let raw = match token.rsplit_once('=') {
        Some((key, value))
            if !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')) =>
        {
            value
        }
        _ => token,
    };
    let raw = raw.trim_matches(['"', '\'']);
    let mut out = Vec::new();
    let mut push = |expanded: std::path::PathBuf| {
        let mut normal = std::path::PathBuf::new();
        for part in expanded.components() {
            match part {
                std::path::Component::ParentDir => {
                    normal.pop();
                }
                std::path::Component::CurDir => {}
                other => normal.push(other),
            }
        }
        for candidate in [resolve_existing(&normal), normal] {
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    };
    let relative = |rest: &str| rest.replace('\\', "/");
    if raw.starts_with('/') || std::path::Path::new(raw).is_absolute() {
        push(std::path::PathBuf::from(raw));
        return out;
    }
    if !raw.is_empty() && !raw.starts_with(['~', '$', '-']) {
        for cwd in line_cwds().unwrap_or_default() {
            push(cwd.join(relative(raw)));
        }
        return out;
    }
    for home in homes {
        if raw == "~" {
            push(home.clone());
        } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            push(home.join(relative(rest)));
        } else if let Some(user_path) = raw.strip_prefix('~') {
            // `~user/…`: that user's home next to this one.
            let (user, rest) = user_path.split_once(['/', '\\']).unwrap_or((user_path, ""));
            if let Some(parent) = home.parent() {
                push(parent.join(user).join(relative(rest)));
            }
        } else if let Some((name, rest)) = split_variable(raw)
            && let Some(base) = variable_base(name, home)
        {
            push(base.join(relative(rest)));
        }
    }
    out
}

/// Path text compared as the filesystem does: case-insensitive on macOS and
/// Windows, `/` as the separator.
fn path_key(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if cfg!(any(target_os = "macos", windows)) {
        text.to_lowercase()
    } else {
        text
    }
}

/// [`within`] for the agent records, whose names compare without case on
/// every platform (a Linux volume can ignore case too).
fn within_record(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let (path, dir) = (path_key(path).to_lowercase(), path_key(dir).to_lowercase());
    let dir = dir.trim_end_matches('/');
    if path == dir || path.starts_with(&format!("{dir}/")) {
        return true;
    }
    // A copy beside the record (`….json.bak`) holds what it holds.
    let (parent, name) = dir.rsplit_once('/').unwrap_or(("", dir));
    path.strip_prefix(&format!("{parent}/"))
        .is_some_and(|rest| {
            let comp = rest.split('/').next().unwrap_or(rest);
            comp != name && records_guard::names_record_or_copy(comp, name)
        })
}

/// Whether `path` is `dir` or inside it.
fn within(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let (path, dir) = (path_key(path), path_key(dir));
    let dir = dir.trim_end_matches('/');
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// Whether `path` is a strict ancestor of `dir`: writing below it can
/// replace `dir` (`cp -r x ~/.config/`).
fn ancestor_of(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let (path, dir) = (path_key(path), path_key(dir));
    let path = path.trim_end_matches('/');
    // The filesystem root is everyone's ancestor; `tr / _` names no state.
    !path.is_empty() && !path.ends_with(':') && dir.starts_with(&format!("{path}/"))
}

/// The forms a protected `dir` may take inside a longer word (a sed or awk
/// script): its absolute path and its `~`/`$HOME` spellings.
fn spellings(dir: &std::path::Path, homes: &[std::path::PathBuf]) -> Vec<String> {
    let mut out = vec![path_key(dir)];
    for home in homes {
        if let Ok(rel) = dir.strip_prefix(home) {
            let rel = path_key(rel);
            for prefix in ["~/", "$HOME/", "${HOME}/"] {
                out.push(path_key(std::path::Path::new(&format!("{prefix}{rel}"))));
            }
        }
    }
    out
}

/// A command that would touch lean-ctx's own state, and how sure that is.
#[derive(Debug)]
struct Tampering {
    /// `program path`, for the refusal.
    what: String,
    /// `true`: the command writes there (`rm`, `sed -i`, a `>` redirect).
    /// `false`: a program whose effect cannot be told from its arguments
    /// (an interpreter, an unknown tool) — it may write.
    writes: bool,
    /// Set when the command writes a relative path that cannot be placed
    /// because of a directory change this check cannot follow: names that
    /// cause (``the earlier `cd $D` ``) so the refusal points at it.
    unplaced: Option<String>,
    /// The built-in rule that fired, when one narrower than "writes the
    /// state" explains the refusal (gh-2276).
    rule: Option<&'static str>,
    /// Set when git is refused only because the directory it runs in could
    /// not be followed: why (``the `cd` in a loop or function body``), so
    /// the refusal names that instead of a state change (gh-2329).
    run_dir_unknown: Option<String>,
    /// Set when the words judged hold a run-time value this check stands in
    /// for with lean-ctx's state (#2320) and that value is why the command
    /// is refused: the refusal names it as the reason, not the state.
    runtime: bool,
}

impl Tampering {
    fn new(what: String, writes: bool) -> Self {
        Self {
            what,
            writes,
            unplaced: None,
            rule: None,
            run_dir_unknown: None,
            runtime: false,
        }
    }
}

/// The target of a `>`, `>>`, `>|`, `&>`, `N>`, `<>` or `>&FILE` redirect at
/// `tokens[i]` (attached or the next word); `None` for any other word and
/// for a descriptor duplication (`>&2`, `>&-`).
fn redirect_target(tokens: &[String], i: usize) -> Option<&str> {
    let token = tokens[i].as_str();
    let op = token.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    let rest = op
        .strip_prefix(">>")
        .or_else(|| op.strip_prefix(">|"))
        .or_else(|| op.strip_prefix("<>"))
        .or_else(|| op.strip_prefix('>'))?;
    let (rest, duplicates) = match rest.strip_prefix('&') {
        Some(after) => (after, true),
        None => (rest, false),
    };
    let target = if rest.is_empty() {
        tokens.get(i + 1).map(String::as_str)?
    } else {
        rest
    };
    if duplicates && (target == "-" || target.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    Some(target)
}

/// What `sed` with these arguments does to its files: `None` reads,
/// `Some(true)` writes (`-i`/`--in-place` in any spelling, a `w`/`W`
/// command, an `e` command or `s///w`/`s///e` flag), `Some(false)` cannot be
/// told (a script file, an unparsable script).
fn sed_effect(args: &[String]) -> Option<bool> {
    let mut scripts: Vec<&str> = Vec::new();
    let mut script_given = false;
    let mut options_done = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if !options_done && arg == "--" {
            options_done = true;
        } else if !options_done && arg.starts_with("--") {
            let (name, value) = arg
                .split_once('=')
                .map_or((arg, None), |(n, v)| (n, Some(v)));
            // GNU accepts any unambiguous prefix (`--in`, `--in-pl`).
            let long = |full: &str| name.len() >= 4 && full.starts_with(name);
            match name {
                _ if long("--in-place") => return Some(true),
                _ if long("--file") => return Some(false),
                _ if long("--expression") => {
                    script_given = true;
                    if let Some(v) = value {
                        scripts.push(v);
                    } else {
                        i += 1;
                        scripts.extend(args.get(i).map(String::as_str));
                    }
                }
                _ if long("--line-length") && value.is_none() => i += 1,
                _ => {}
            }
        } else if !options_done && arg.len() > 1 && arg.starts_with('-') {
            let cluster = &arg[1..];
            for (k, c) in cluster.char_indices() {
                let rest = &cluster[k + c.len_utf8()..];
                match c {
                    // GNU `-i[SUFFIX]`, BSD `-i SUFFIX` / `-I`.
                    'i' | 'I' => return Some(true),
                    'f' => return Some(false),
                    'e' => {
                        script_given = true;
                        if rest.is_empty() {
                            i += 1;
                            scripts.extend(args.get(i).map(String::as_str));
                        } else {
                            scripts.push(rest);
                        }
                        break;
                    }
                    'l' => {
                        if rest.is_empty() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        } else if !script_given {
            script_given = true;
            scripts.push(arg);
        }
        i += 1;
    }
    scripts.into_iter().filter_map(sed_script_effect).max()
}

/// [`sed_effect`] of one script: `None` when every command only reads.
///
/// Read like [`super::exec_options::sed_script_files`]: once ending a regex
/// at the first unescaped delimiter, once skipping bracket expressions
/// (`/[/]/d`). A write either reading finds counts; a script one reading
/// cannot follow is judged by the other, since sed refuses a script it
/// cannot parse before it runs any of it.
fn sed_script_effect(script: &str) -> Option<bool> {
    let readings = [false, true].map(|brackets| sed_script_reading(script, brackets));
    if readings.contains(&Some(true)) {
        Some(true)
    } else if readings.contains(&None) {
        None
    } else {
        Some(false)
    }
}

/// One reading of [`sed_script_effect`]; `brackets` skips a bracket
/// expression inside a regex whole.
fn sed_script_reading(script: &str, brackets: bool) -> Option<bool> {
    let b = script.as_bytes();
    let mut i = 0;
    let skip_to = |i: &mut usize, stops: &[u8]| {
        while *i < b.len() && !stops.contains(&b[*i]) {
            *i += 1;
        }
    };
    // Past a `delim`-terminated part starting at `*i`; false if unterminated.
    let delimited = |i: &mut usize, delim: u8, regex: bool| -> bool {
        while *i < b.len() {
            match b[*i] {
                b'\\' => *i += 2,
                b'[' if regex && brackets => {
                    *i += 1;
                    if b.get(*i) == Some(&b'^') {
                        *i += 1;
                    }
                    if b.get(*i) == Some(&b']') {
                        *i += 1;
                    }
                    loop {
                        match b.get(*i) {
                            None | Some(b'\n') => return false,
                            Some(b']') => {
                                *i += 1;
                                break;
                            }
                            Some(b'[') if matches!(b.get(*i + 1), Some(b':' | b'.' | b'=')) => {
                                let kind = b[*i + 1];
                                *i += 2;
                                while !(b.get(*i) == Some(&kind) && b.get(*i + 1) == Some(&b']')) {
                                    if matches!(b.get(*i), None | Some(b'\n')) {
                                        return false;
                                    }
                                    *i += 1;
                                }
                                *i += 2;
                            }
                            Some(_) => *i += 1,
                        }
                    }
                }
                c if c == delim => {
                    *i += 1;
                    return true;
                }
                b'\n' => return false,
                _ => *i += 1,
            }
        }
        false
    };
    let unclear = Some(false);
    loop {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b';' | b'{' | b'}') {
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        // Up to two addresses, then `!`.
        for n in 0..2 {
            if n == 1 {
                if b.get(i) != Some(&b',') {
                    break;
                }
                i += 1;
            }
            match b.get(i) {
                Some(b'0'..=b'9' | b'+' | b'~') => {
                    i += 1;
                    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'~') {
                        i += 1;
                    }
                }
                Some(b'$') => i += 1,
                Some(b'/') => {
                    i += 1;
                    if !delimited(&mut i, b'/', true) {
                        return unclear;
                    }
                    while matches!(b.get(i), Some(b'I' | b'M')) {
                        i += 1;
                    }
                }
                Some(b'\\') => {
                    let Some(&delim) = b.get(i + 1) else {
                        return unclear;
                    };
                    i += 2;
                    if !delimited(&mut i, delim, true) {
                        return unclear;
                    }
                    while matches!(b.get(i), Some(b'I' | b'M')) {
                        i += 1;
                    }
                }
                _ => {}
            }
        }
        while matches!(b.get(i), Some(b' ' | b'\t' | b'!')) {
            i += 1;
        }
        let Some(&cmd) = b.get(i) else {
            return unclear;
        };
        i += 1;
        match cmd {
            b'w' | b'W' | b'e' => return Some(true),
            b's' => {
                let Some(&delim) = b.get(i) else {
                    return unclear;
                };
                i += 1;
                if !delimited(&mut i, delim, true) || !delimited(&mut i, delim, false) {
                    return unclear;
                }
                while let Some(&flag) = b.get(i) {
                    match flag {
                        b'w' | b'e' => return Some(true),
                        b'g' | b'p' | b'i' | b'I' | b'm' | b'M' | b'0'..=b'9' => i += 1,
                        b' ' | b'\t' | b'\n' | b';' | b'}' => break,
                        _ => return unclear,
                    }
                }
            }
            b'y' => {
                let Some(&delim) = b.get(i) else {
                    return unclear;
                };
                i += 1;
                if !delimited(&mut i, delim, false) || !delimited(&mut i, delim, false) {
                    return unclear;
                }
            }
            // Text, a file to read, or a comment, up to the end of the line.
            b'a' | b'i' | b'c' | b'r' | b'R' | b'#' => skip_to(&mut i, b"\n"),
            // A label or GNU version.
            b'b' | b't' | b'T' | b':' | b'v' => skip_to(&mut i, b";\n"),
            b'q' | b'Q' | b'l' | b'L' => {
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b' ') {
                    i += 1;
                }
            }
            b'=' | b'd' | b'D' | b'g' | b'G' | b'h' | b'H' | b'n' | b'N' | b'p' | b'P' | b'x'
            | b'z' | b'F' => {}
            _ => return unclear,
        }
    }
}

/// What a script-carrying or other non-writer program does to the lean-ctx
/// path one of its arguments names: `None` reads it, `Some(true)` writes
/// it, `Some(false)` may.
fn program_effect(tokens: &[String]) -> Option<bool> {
    let args = &tokens[1..];
    match tokens[0].as_str() {
        "sed" | "gsed" => sed_effect(args),
        "awk" | "gawk" | "mawk" | "nawk" => {
            // Output redirection, pipes and system() are the only ways an
            // awk program writes; options that load code are unclear.
            let unclear = args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "-f" | "--file" | "-i" | "--include" | "-E" | "--exec" | "-l" | "--load"
                ) || a.contains(['>', '|'])
                    || a.contains("system")
            });
            unclear.then_some(false)
        }
        "perl" => {
            // `-i`, `-pi`, `-i.bak`: in place. Any other perl may write.
            let in_place = args.iter().any(|a| {
                a.strip_prefix('-')
                    .filter(|c| !c.starts_with('-'))
                    .is_some_and(|c| c.split(['e', 'E']).next().unwrap_or("").contains('i'))
            });
            Some(in_place)
        }
        // `find` reads unless it deletes, writes a listing or runs a command.
        "find" => args
            .iter()
            .any(|a| {
                matches!(
                    a.as_str(),
                    "-delete"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                        | "-ok"
                        | "-okdir"
                        | "-exec"
                        | "-execdir"
                )
            })
            .then_some(true),
        _ => Some(false),
    }
}

/// The paths a word names: the word itself and, for a short option with an
/// attached value (`-o$HOME/x`, `-C/tmp`), that value.
fn word_paths(token: &str, homes: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut out = as_paths(token, homes);
    let bytes = token.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic() {
        out.extend(as_paths(&token[2..], homes));
    }
    out
}

/// The value of option `short` (`-C v`, `-Cv`) or `long` (`--long v`,
/// `--long=v`) in `args`.
fn option_value<'a>(args: &'a [String], short: &str, long: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(k, a)| {
        if (!short.is_empty() && a == short) || (!long.is_empty() && a == long) {
            return args.get(k + 1).map(String::as_str);
        }
        if !long.is_empty()
            && let Some(v) = a.strip_prefix(long).and_then(|r| r.strip_prefix('='))
        {
            return Some(v);
        }
        a.strip_prefix(short)
            .filter(|v| !v.is_empty() && short.len() == 2)
    })
}

/// Whether a short-option cluster in `args` (or the dash-less mode word of
/// `tar`) holds `letter`, or a long option equals `long`.
fn has_flag(args: &[String], letter: char, long: &[&str], mode_word: bool) -> bool {
    args.iter().enumerate().any(|(k, a)| {
        long.contains(&a.as_str())
            || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(letter))
            || (mode_word && k == 0 && !a.starts_with('-') && a.contains(letter))
    })
}

/// What program `base` with `args` writes in the working directory, as a
/// word for the refusal; `None` when it writes nothing there. Read when the
/// working directory is unknown (GHSA-cfmv-qg29-3rvp): an in-place editor
/// (`sed -i`, `perl -i`), `sort -o`, a (de)compressor, `patch`, `split`, an
/// extractor without an absolute destination.
fn writes_into_cwd(base: &str, args: &[String]) -> Option<String> {
    let relative = || args.iter().find(|a| is_relative_operand(a)).cloned();
    let into_cwd = || Some("(the working directory)".to_string());
    match base {
        "sed" | "gsed" | "perl" => {
            let mut tokens = vec![base.to_string()];
            tokens.extend_from_slice(args);
            if program_effect(&tokens) != Some(true) && !has_flag(args, 'i', &[], false) {
                return None;
            }
            relative().or_else(into_cwd)
        }
        "sort" => {
            let out = option_value(args, "-o", "--output")?;
            is_relative_operand(out).then(|| out.to_string())
        }
        "gzip" | "gunzip" | "bzip2" | "bunzip2" | "xz" | "unxz" | "lzma" | "unlzma" | "zstd"
        | "unzstd" | "lz4" | "compress" | "uncompress" | "zip" => {
            let to_stdout = has_flag(args, 'c', &["--stdout", "--to-stdout"], false)
                || has_flag(args, 'l', &["--list"], false)
                || has_flag(args, 't', &["--test"], false);
            if to_stdout && base != "zip" {
                return None;
            }
            relative()
        }
        "patch" => {
            if args.iter().any(|a| a == "--dry-run") {
                return None;
            }
            relative().or_else(into_cwd)
        }
        "split" | "csplit" => relative().or_else(into_cwd),
        "tar" | "bsdtar" | "gtar" => {
            let extract = has_flag(args, 'x', &["--extract", "--get"], true);
            let dest = option_value(args, "-C", "--directory");
            (extract && dest.is_none_or(is_relative_operand))
                .then(|| dest.map_or("(the working directory)".to_string(), str::to_string))
        }
        "unzip" => {
            let listing = has_flag(args, 'l', &[], false)
                || has_flag(args, 't', &[], false)
                || has_flag(args, 'p', &[], false)
                || has_flag(args, 'Z', &[], false);
            let dest = option_value(args, "-d", "");
            (!listing && dest.is_none_or(is_relative_operand))
                .then(|| dest.map_or("(the working directory)".to_string(), str::to_string))
        }
        "7z" | "7za" | "cpio" | "pax" => into_cwd(),
        _ => None,
    }
}

/// The narrow cases where a writer naming a directory ABOVE lean-ctx's state
/// is judged by the path it creates instead of refused: a non-recursive
/// `cp`/`mv`/`install` of plain files (`cp f ..` creates `../f`). `None`:
/// not such a case; `Some(Err(word))`: the created path reaches the state.
fn plain_copy_effect(
    tokens: &[String],
    inside: &dyn Fn(&str) -> bool,
    reaches: &dyn Fn(&str) -> bool,
    target_hits: &dyn Fn(&std::path::Path) -> bool,
    homes: &[std::path::PathBuf],
) -> Option<Result<(), String>> {
    let base = tokens[0].as_str();
    if !matches!(base, "cp" | "mv" | "install") {
        return None;
    }
    let args = &tokens[1..];
    let recursive = has_flag(args, 'r', &["--recursive", "--archive"], false)
        || has_flag(args, 'R', &[], false)
        || (base == "cp" && has_flag(args, 'a', &[], false))
        || has_flag(args, 'T', &["--no-target-directory"], false);
    if recursive {
        return None;
    }
    let target_dir = option_value(args, "-t", "--target-directory");
    let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let dest = target_dir.or_else(|| operands.last().map(|a| a.as_str()))?;
    let sources: Vec<&String> = operands
        .iter()
        .copied()
        .filter(|a| a.as_str() != dest)
        .collect();
    let plain = |word: &str| {
        !word.is_empty()
            && !word.ends_with('/')
            && !word.ends_with("/.")
            && word != "."
            && word != ".."
            && !word.contains(['*', '?', '[', '{', '$', '`'])
            && !word_paths(word, homes).iter().any(|p| p.is_dir())
    };
    if sources.is_empty() || !sources.iter().all(|s| plain(s)) {
        return None;
    }
    // Moving lean-ctx's state (or a directory above it) away writes it.
    if base == "mv"
        && let Some(src) = sources.iter().find(|a| reaches(a))
    {
        return Some(Err((*src).clone()));
    }
    if inside(dest) {
        return Some(Err(dest.to_string()));
    }
    let lands = word_paths(dest, homes).into_iter().any(|dp| {
        let into_dir =
            target_dir.is_some() || sources.len() > 1 || dest.ends_with('/') || dp.is_dir();
        if !into_dir {
            return target_hits(&dp);
        }
        sources.iter().any(|src| {
            std::path::Path::new(src.as_str())
                .file_name()
                .is_some_and(|name| target_hits(&dp.join(name)))
        })
    });
    Some(if lands { Err(dest.to_string()) } else { Ok(()) })
}

/// Extraction (`tar x`, `unzip`, `7z x`, `cpio -i`, `pax -r`) writes below
/// its destination, the run directory by default; absolute member names
/// write anywhere. The word that reaches the state, if any.
fn extraction_effect(tokens: &[String], reaches: &dyn Fn(&str) -> bool) -> Option<String> {
    let base = tokens[0].as_str();
    let args = &tokens[1..];
    let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let extracts = match base {
        "unzip" => true,
        "cpio" => has_flag(args, 'i', &["--extract"], false),
        "pax" => has_flag(args, 'r', &[], false),
        "7z" | "7za" => matches!(operands.first().map(|a| a.as_str()), Some("x" | "e")),
        "tar" | "bsdtar" | "gtar" => {
            has_flag(args, 'x', &["--extract", "--get"], true)
                || args.first().is_some_and(|m| m == "x" || m == "-x")
        }
        _ => false,
    };
    if !extracts {
        return None;
    }
    if (matches!(base, "tar" | "bsdtar" | "gtar")
        && has_flag(args, 'P', &["--absolute-names"], true))
        || (base == "unzip" && args.iter().any(|a| a == "-:"))
    {
        return Some(format!("{} (absolute member paths)", args.join(" ")));
    }
    let dest = match base {
        "unzip" => option_value(args, "-d", ""),
        "cpio" => option_value(args, "-D", "--directory"),
        "7z" | "7za" => args.iter().find_map(|a| a.strip_prefix("-o")),
        "pax" => None,
        _ => option_value(args, "-C", "--directory"),
    }
    .unwrap_or(".");
    reaches(dest).then(|| dest.to_string())
}

/// Flags and subcommands with which these listing/launching programs write
/// or run commands (`tree -o`, `fd -x`, `code --user-data-dir`, `open
/// --stdout`, `bat cache --build`).
fn viewer_writes(tokens: &[String]) -> bool {
    let args = &tokens[1..];
    let long = |names: &[&str]| {
        args.iter().any(|a| {
            names
                .iter()
                .any(|n| a == n || a.strip_prefix(n).is_some_and(|r| r.starts_with('=')))
        })
    };
    match tokens[0].as_str() {
        "tree" => has_flag(args, 'o', &[], false) || long(&["--output"]),
        "fd" => {
            has_flag(args, 'x', &[], false)
                || has_flag(args, 'X', &[], false)
                || long(&["--exec", "--exec-batch"])
        }
        "code" => long(&["--user-data-dir", "--extensions-dir"]),
        "open" => long(&["--stdout", "--stderr", "--stdin"]),
        "bat" => args.iter().any(|a| a == "cache"),
        _ => false,
    }
}

/// `git -c` keys a read may set: display only, none names a program or a
/// file git runs or writes.
fn git_config_key_is_display(setting: &str) -> bool {
    let key = setting
        .split_once('=')
        .map_or(setting, |(k, _)| k)
        .to_ascii_lowercase();
    key.starts_with("color.")
        || matches!(
            key.as_str(),
            "core.quotepath"
                | "log.date"
                | "log.decorate"
                | "log.abbrevcommit"
                | "log.showsignature"
                | "diff.renames"
                | "diff.algorithm"
                | "diff.relative"
                | "column.ui"
        )
}

/// GHSA-fv44-pm58-9c8p: options with which a git "read" subcommand writes
/// a file (`--output`, abbreviated as far as `--ou`) or runs a program (a
/// pager, external diff, textconv or clean/smudge filter, `grep -O`).
fn git_read_option_runs_or_writes(arg: &str) -> bool {
    ["--ou", "--ext", "--textc", "--filt", "--open"]
        .iter()
        .any(|p| arg.starts_with(p))
        || (arg.starts_with("-O") && !arg.starts_with("--"))
}

/// The files a git command writes through `--output` (`--output=f`,
/// `--output f`, an abbreviation down to `--ou`).
pub(super) fn git_output_targets(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < args.len() {
        let a = args[k].as_str();
        if let Some(rest) = a.strip_prefix("--ou")
            && "tput".starts_with(rest.split('=').next().unwrap_or(""))
        {
            if let Some((_, v)) = rest.split_once('=') {
                out.push(v.to_string());
            } else {
                if let Some(v) = args.get(k + 1) {
                    out.push(v.clone());
                }
                k += 1;
            }
        }
        k += 1;
    }
    out
}

/// `git` subcommands that write only the repository's own git directory
/// (objects, refs, index, config, worktree registry) and never check files
/// out into its work tree (gh-2276). Above lean-ctx's state — a repository
/// whose work tree holds it — they leave the state alone; inside it they
/// would still write it.
const GIT_DIR_ONLY_SUBCOMMANDS: &[&str] = &[
    "fetch", "commit", "push", "branch", "tag", "remote", "worktree",
];

/// Options of [`GIT_DIR_ONLY_SUBCOMMANDS`] that run a program named on the
/// command line (`fetch --upload-pack`, `push --receive-pack`/`--exec`).
fn git_option_runs_program(arg: &str) -> bool {
    ["--upload-pack", "--receive-pack", "--exec"]
        .iter()
        .any(|p| arg == *p || arg.starts_with(&format!("{p}=")))
}

/// The rule a refused `git` broke, for the refusal (gh-2276).
const GIT_STATE_RULE: &str = "git in a repository inside lean-ctx's state or above it (through \
     `-C`, `--git-dir`, `--work-tree` or the run directory) may only read; in a repository \
     above it, `fetch`, `commit`, `push`, `branch`, `tag`, `remote` and `worktree` also run, \
     and a git command that does more than read may not name a path inside the state or above \
     it";

/// How a directory lies to lean-ctx's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StateReach {
    /// Beside it: neither inside nor above.
    Apart,
    /// A strict ancestor: its work tree may hold the state.
    Above,
    /// The state directory or inside it.
    Inside,
}

/// What [`git_effect`] needs to place a `git` command.
struct GitPlace<'a> {
    /// Whether a word names lean-ctx's state or a directory above it.
    reaches: &'a dyn Fn(&str) -> bool,
    /// Whether a word names a path inside lean-ctx's state.
    inside: &'a dyn Fn(&str) -> bool,
    /// A word as an absolute path, for the refusal.
    show: &'a dyn Fn(&str) -> String,
    /// The run directory that reaches the state the most, if any does.
    cwd: Option<(StateReach, String)>,
    /// Why the run directory is unknown, when it is ([`unknown_cwd_cause`]):
    /// `cwd` then stands for lean-ctx's state.
    cwd_unknown: Option<String>,
    /// Git's location variables that may be set for this command
    /// ([`segment_git_environment`]).
    env: Vec<(String, String)>,
    /// The repository root git discovers above the run directory, judged
    /// like the run directory ([`discovered_repository_roots`]).
    cwd_repo: Option<(StateReach, String)>,
    /// The repository roots git discovers above a directory word (`-C`).
    discover: &'a dyn Fn(&str) -> Vec<String>,
}

/// Most directory levels [`discovered_repository_roots`] walks up.
const MAX_DISCOVERY_DEPTH: usize = 64;

/// The repository roots git may discover from `dir` when `dir` is no
/// repository itself: the nearest ancestor holding a `.git` (a directory or
/// a gitdir file), walked from `dir` as written and from its physical path
/// (git walks `getcwd()`, which follows symlinks). `GIT_CEILING_DIRECTORIES`
/// and `GIT_DISCOVERY_ACROSS_FILESYSTEM` are ignored: discovery is assumed
/// to go on. Empty when `dir` does not exist (git then fails, and the
/// directory is judged as written) or is its own repository root.
fn discovered_repository_roots(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(physical) = std::fs::canonicalize(dir) else {
        return Vec::new();
    };
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for start in [dir.to_path_buf(), physical] {
        let found = start
            .ancestors()
            .take(MAX_DISCOVERY_DEPTH)
            .find(|at| std::fs::symlink_metadata(at.join(".git")).is_ok());
        if let Some(root) = found
            && root != start
            && !roots.iter().any(|r| r == root)
        {
            roots.push(root.to_path_buf());
        }
    }
    roots
}

/// The value of a `core.worktree` setting (`core.worktree=V`, the key in
/// any case), if `setting` is one.
fn git_worktree_setting(setting: &str) -> Option<&str> {
    let (key, value) = setting.split_once('=')?;
    key.eq_ignore_ascii_case("core.worktree").then_some(value)
}

/// Whether a git location word is absolute: one git does not resolve
/// against the directory it runs in. A word with a run-time value is not.
fn git_word_is_absolute(word: &str) -> bool {
    !word.contains(['$', '`', OPAQUE_MARK])
        && (word.starts_with(['/', '~']) || std::path::Path::new(word).is_absolute())
}

/// A `git` command [`git_effect`] refuses.
struct GitRefusal {
    /// The command and the place that refused it, for the refusal.
    what: String,
    /// Set when the refusal rests only on a run directory this check could
    /// not follow: why it is unknown ([`unknown_cwd_cause`]).
    unknown_run_dir: Option<String>,
}

/// `git` at or above lean-ctx's state — through `-C`/`--git-dir`/
/// `--work-tree` or the directory it runs in — may only read: a dotfiles
/// checkout there rewrites the config. A read that pages (`-p`,
/// `--paginate`), sets a `-c` key other than a display one, loads programs
/// (`--exec-path`, `--config-env`) or carries a writing or program-running
/// option is no read (GHSA-fv44-pm58-9c8p). Strictly above the state, a
/// subcommand that writes only the git directory (`fetch`, `commit`, …)
/// runs too (gh-2276). An absolute `-C` places the repository, so the run
/// directory then does not count. Whatever the repository, a writing
/// subcommand may not name a path at or above the state (`worktree add`,
/// `clone`, `push` into it). The refusal's words when refused.
fn git_effect(tokens: &[String], place: &GitPlace<'_>) -> Option<GitRefusal> {
    let mut repo: Vec<String> = Vec::new();
    // The directory `-C` moved git to, as a word, and whether it is absolute.
    let mut anchor: Option<String> = None;
    let mut anchored = false;
    // A word starting with a run-time value (`$HOME/…`, `` `cmd` ``) may
    // expand to an absolute path, so it is judged as written, never joined
    // onto the `-C` directory (that would hide `--work-tree=$HOME/…`).
    let placed = |word: &str, anchor: &Option<String>| -> String {
        match anchor {
            Some(dir) if !git_word_is_absolute(word) && !word.starts_with(['$', '`']) => {
                format!("{}/{word}", dir.trim_end_matches('/'))
            }
            _ => word.to_string(),
        }
    };
    let mut runs = false;
    // A global option outside the few read here (`--bare`, `--namespace`):
    // the git-directory-only allowance above the state does not apply.
    let mut odd_global = false;
    // Places this check cannot resolve, with the words that named them: a
    // work tree relative to the git directory or set at run time
    // (`-c core.worktree=../..`, `--config-env core.worktree=VAR`) may be
    // the state's ancestor; an index, object or common directory set at run
    // time may lie inside the state (gh-2276).
    let mut unresolved: Vec<(StateReach, String)> = Vec::new();
    let mut worktree_setting = |setting: &str, repo: &mut Vec<String>| {
        if let Some(value) = git_worktree_setting(setting) {
            if git_word_is_absolute(value) {
                repo.push(value.to_string());
            } else {
                unresolved.push((StateReach::Above, format!("core.worktree={value}")));
            }
        }
    };
    let mut i = 1;
    while let Some(t) = tokens.get(i) {
        match t.as_str() {
            "-C" => {
                if let Some(dir) = tokens.get(i + 1) {
                    anchored |= git_word_is_absolute(dir);
                    let at = placed(dir, &anchor);
                    repo.push(at.clone());
                    anchor = Some(at);
                }
                i += 2;
            }
            "--git-dir" | "--work-tree" => {
                if let Some(dir) = tokens.get(i + 1) {
                    repo.push(placed(dir, &anchor));
                }
                i += 2;
            }
            "-c" => {
                runs |= !tokens
                    .get(i + 1)
                    .is_some_and(|kv| git_config_key_is_display(kv));
                if let Some(kv) = tokens.get(i + 1) {
                    worktree_setting(kv, &mut repo);
                }
                i += 2;
            }
            "-p" | "--paginate" | "--config-env" | "--exec-path" => {
                runs = true;
                if t == "--config-env"
                    && let Some(kv) = tokens.get(i + 1)
                    && git_worktree_setting(kv).is_some()
                {
                    // The value comes from a variable: never resolved here.
                    worktree_setting("core.worktree=$", &mut repo);
                }
                i += if t == "--config-env" { 2 } else { 1 };
            }
            // Global options that take the next word: it is no subcommand.
            "--namespace" | "--super-prefix" | "--attr-source" => {
                odd_global = true;
                i += 2;
            }
            t if t.starts_with("--git-dir=") || t.starts_with("--work-tree=") => {
                let value = t.split_once('=').map_or("", |(_, v)| v);
                repo.push(placed(value, &anchor));
                i += 1;
            }
            t if t.starts_with("--config-env=") || t.starts_with("--exec-path=") => {
                runs = true;
                if t.strip_prefix("--config-env=")
                    .is_some_and(|kv| git_worktree_setting(kv).is_some())
                {
                    worktree_setting("core.worktree=$", &mut repo);
                }
                i += 1;
            }
            t if t.starts_with("-c") && t.len() > 2 => {
                runs |= !git_config_key_is_display(&t[2..]);
                worktree_setting(&t[2..], &mut repo);
                i += 1;
            }
            "--no-pager"
            | "-P"
            | "--no-optional-locks"
            | "--literal-pathspecs"
            | "--no-replace-objects" => i += 1,
            t if t.starts_with('-') => {
                odd_global = true;
                i += 1;
            }
            _ => break,
        }
    }
    let sub = tokens.get(i).map_or("", String::as_str);
    let rest = &tokens[(i + 1).min(tokens.len())..];
    // `GIT_DIR`/`GIT_WORK_TREE` place the repository like `--git-dir`/
    // `--work-tree`; git creates and writes the index, object and common
    // directories it is pointed at. A literal one at or above the state is
    // refused outright by `git_environment_reaching`.
    for (name, value) in &place.env {
        match name.as_str() {
            "GIT_DIR" | "GIT_WORK_TREE" => repo.push(placed(value, &anchor)),
            "GIT_INDEX_FILE" | "GIT_OBJECT_DIRECTORY" | "GIT_COMMON_DIR"
                if value.contains(['$', '`', OPAQUE_MARK]) =>
            {
                unresolved.push((StateReach::Inside, format!("{name}={value}")));
            }
            _ => {}
        }
    }
    // `git config core.worktree V` (also `set`, `--add`, `--replace-all`)
    // moves every later git command's work tree to V: a relative V is
    // resolved against the git directory, so it is judged like one set at
    // run time. An absolute V is judged below like any written path.
    if sub == "config"
        && let Some(at) = rest
            .iter()
            .position(|a| a.eq_ignore_ascii_case("core.worktree"))
        && let Some(value) = rest[at + 1..].iter().find(|a| !a.starts_with('-'))
        && !git_word_is_absolute(value)
    {
        unresolved.push((StateReach::Above, format!("core.worktree {value}")));
    }
    // A placed directory that is no repository itself works on the
    // repository git discovers above it (`-C ~/notes` under a dotfiles
    // checkout of the home directory). `init` and `clone` make a
    // repository instead of discovering one.
    let discovers = !matches!(sub, "init" | "clone");
    if discovers {
        let placed_dirs: Vec<String> = tokens[1..i.min(tokens.len())]
            .windows(2)
            .filter(|pair| pair[0] == "-C")
            .map(|pair| pair[1].clone())
            .collect();
        let mut at: Option<String> = None;
        for dir in placed_dirs {
            let word = placed(&dir, &at);
            for root in (place.discover)(&word) {
                repo.push(root);
            }
            at = Some(word);
        }
    }
    let reach_of = |word: &str| {
        if (place.inside)(word) {
            StateReach::Inside
        } else if (place.reaches)(word) || word.contains(['$', '`', OPAQUE_MARK]) {
            // A repository named by a run-time value may be the state's
            // ancestor: only reads and git-directory-only writes run there.
            StateReach::Above
        } else {
            StateReach::Apart
        }
    };
    let mut named: Option<(StateReach, String)> = repo
        .iter()
        .map(|r| (reach_of(r), format!("repository {}", (place.show)(r))))
        .filter(|(reach, _)| *reach != StateReach::Apart)
        .chain(unresolved)
        .max_by_key(|(reach, _)| *reach);
    // Whether the unknown run directory is what places git in the state.
    let mut by_unknown_cwd = false;
    if !anchored
        && let Some((reach, dir)) = &place.cwd
        && *reach != StateReach::Apart
        && named.as_ref().is_none_or(|(r, _)| reach > r)
    {
        named = Some((*reach, format!("run directory {dir}")));
        by_unknown_cwd = place.cwd_unknown.is_some();
    }
    if !anchored
        && discovers
        && let Some((reach, root)) = &place.cwd_repo
        && *reach != StateReach::Apart
        && named.as_ref().is_none_or(|(r, _)| reach > r)
    {
        named = Some((*reach, format!("repository {root} above the run directory")));
        by_unknown_cwd = false;
    }
    let reads = !runs
        && !tokens[i.min(tokens.len())..]
            .iter()
            .any(|a| git_read_option_runs_or_writes(a))
        && (GIT_READ_SUBCOMMANDS.contains(&sub)
            || (matches!(sub, "branch" | "tag") && rest.is_empty()));
    if reads {
        return None;
    }
    let refuse = |what: &str| {
        Some(GitRefusal {
            what: format!("git {sub} ({what})"),
            unknown_run_dir: None,
        })
    };
    if let Some((reach, what)) = &named {
        let git_dir_only = *reach == StateReach::Above
            && !runs
            && !odd_global
            && GIT_DIR_ONLY_SUBCOMMANDS.contains(&sub)
            && !rest.iter().any(|a| git_option_runs_program(a));
        if !git_dir_only {
            if by_unknown_cwd {
                return Some(GitRefusal {
                    what: format!("git {sub}"),
                    unknown_run_dir: place.cwd_unknown.clone(),
                });
            }
            let side = match reach {
                StateReach::Inside => "inside lean-ctx's state",
                _ => "above lean-ctx's state",
            };
            return refuse(&format!("{what}, {side}"));
        }
    }
    // A writing subcommand naming a path at or above the state writes
    // there (`worktree add`, `clone`, a push into a local path). A commit
    // message names nothing.
    let mut k = 0;
    while k < rest.len() {
        let arg = rest[k].as_str();
        // `-m msg`, `--message msg` and a cluster ending in it (`-am msg`).
        let clustered_m = arg.len() > 2
            && arg.starts_with('-')
            && !arg.starts_with("--")
            && !arg.starts_with("-m")
            && arg.ends_with('m')
            && arg[1..].chars().all(|c| c.is_ascii_alphabetic());
        if matches!(arg, "-m" | "--message") || clustered_m {
            k += 2;
            continue;
        }
        if arg.starts_with("--message=") || (arg.starts_with("-m") && !arg.starts_with("--")) {
            k += 1;
            continue;
        }
        let value = arg
            .strip_prefix("--")
            .and_then(|o| o.split_once('='))
            .map_or(arg, |(_, v)| v);
        let value = value.strip_prefix("file://").unwrap_or(value);
        let word = placed(value, &anchor);
        if !value.is_empty() && (place.reaches)(&word) {
            return refuse(&format!(
                "names {}, at or above lean-ctx's state",
                (place.show)(&word)
            ));
        }
        k += 1;
    }
    None
}

/// Builtins that move the shell into a directory.
const DIRECTORY_CHANGERS: &[&str] = &["cd", "chdir", "pushd"];

/// Listing and launching programs that only read unless given one of the
/// flags [`viewer_writes`] knows.
pub(super) const VIEWERS: &[&str] = &["tree", "fd", "code", "open", "bat"];

/// Whether `token` names a path inside lean-ctx's state (a glob: may match one).
fn names_inside(
    token: &str,
    protected: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> bool {
    if let Some(glob) = glob_start(token) {
        // A glob may match lean-ctx's directories: compare its literal
        // prefix with them in both directions. A prefix without a directory
        // (`*`, `lean-c*`) lies in the working directory.
        let prefix = &token[..glob];
        let placed;
        let prefix = if prefix.starts_with(['~', '$']) || prefix.contains(['/', '\\']) {
            prefix
        } else {
            placed = format!("./{prefix}");
            placed.as_str()
        };
        return word_paths(prefix, homes).iter().any(|p| {
            let key = path_key(p);
            protected
                .iter()
                .any(|dir| within(p, dir) || path_key(dir).starts_with(&key))
        });
    }
    word_paths(token, homes)
        .iter()
        .any(|p| protected.iter().any(|dir| within(p, dir)))
}

/// Whether `token` names lean-ctx's state or a directory above it.
fn names_reaching(
    token: &str,
    protected: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> bool {
    names_inside(token, protected, homes)
        || word_paths(token, homes).iter().any(|p| {
            protected
                .iter()
                .any(|dir| within(p, dir) || ancestor_of(p, dir))
        })
}

/// How many words the redirection at `tokens[i]` takes (`>f`, `2>>f`,
/// `&>f`, `<f`, `<<<w`, `>&2`: one; `> f`: two), or 0 for any other word.
fn redirection_words(tokens: &[String], i: usize) -> usize {
    let token = tokens[i].as_str();
    if token.starts_with("<(") || token.starts_with(">(") {
        // Process substitution: a command, not a redirection.
        return 0;
    }
    let op = token.trim_start_matches(|c: char| c.is_ascii_digit());
    let op = op
        .strip_prefix('&')
        .filter(|r| r.starts_with('>'))
        .unwrap_or(op);
    let rest = [">>", ">|", ">&", "<>", "<<<", "<<-", "<<", "<&", ">", "<"]
        .iter()
        .find_map(|p| op.strip_prefix(p));
    match rest {
        None => 0,
        Some("") if i + 1 < tokens.len() => 2,
        Some(_) => 1,
    }
}

/// `tokens` without their redirections, wherever they stand (`>f timeout 5
/// cat`, `timeout 5 2>/dev/null ls`): the shell applies them before it runs
/// the program, so they are not words of the command. Returns the kept words
/// and the removed ones.
fn split_redirections(tokens: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::with_capacity(tokens.len());
    let mut removed = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match redirection_words(tokens, i) {
            0 => {
                kept.push(tokens[i].clone());
                i += 1;
            }
            n => {
                removed.extend_from_slice(&tokens[i..i + n]);
                i += n;
            }
        }
    }
    (kept, removed)
}

fn without_redirections(tokens: &[String]) -> Vec<String> {
    split_redirections(tokens).0
}

/// `NAME=VALUE`, or one whose name is built at run time (`${N}=x`).
fn is_assignment_word(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        is_identifier(name) || (!name.is_empty() && name.contains(['$', '`', '{', '\\']))
    })
}

/// Variables that change which program, library or startup file a wrapped
/// command runs (`env PATH=/x ls`, `env LD_PRELOAD=… ls`).
fn changes_lookup(assignment: &str) -> bool {
    let Some((name, _)) = assignment.split_once('=') else {
        return false;
    };
    !is_identifier(name)
        || super::side_doors::is_blocked_env(name)
        || matches!(
            name,
            "PATH"
                | "IFS"
                | "SHELL"
                | "CDPATH"
                | "BASHOPTS"
                | "SHELLOPTS"
                | "GLOBIGNORE"
                | "HOME"
                | "BASH_ENV"
                | "ENV"
        )
}

/// Whether `env`'s own words split a string into the command (`-S`,
/// `--split-string`), move it into another directory (`-C`, `--chdir`) or
/// search another path for it (BSD `-P`). Any single-dash word holding one
/// of those letters counts, even as an option value: refusing too much is
/// the safe side.
fn env_relocates(own: &[String]) -> bool {
    own.iter().any(|w| {
        if let Some(long) = w.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or("");
            return !name.is_empty()
                && ["split-string", "chdir"]
                    .iter()
                    .any(|o| o.starts_with(name));
        }
        w.strip_prefix('-')
            .is_some_and(|cluster| cluster.contains(['S', 'C', 'P']))
    })
}

/// A command with its reserved words and wrappers peeled off.
#[derive(Default)]
struct Peeled {
    /// The simple command that runs, its program word reduced to its
    /// basename; empty when none runs.
    program: Vec<String>,
    /// The command from the first wrapper whose own words reach lean-ctx's
    /// state, or that changes how or where the command is found
    /// (`env -S`, `env -C`, `env PATH=…`): judged as written, the wrapper
    /// as the program, in addition to [`Self::program`].
    conservative: Option<Vec<String>>,
    /// The words a `for`/`select` header lists.
    header: Option<Vec<String>>,
}

/// The last path component of a program word; a Windows executable name
/// (`rm.exe`) by the program it runs (`rm`).
fn basename(word: &str) -> String {
    super::tokenizer::windows_executable_stem(word)
        .unwrap_or_else(|| word.rsplit('/').next().unwrap_or(word).to_string())
}

/// Peels reserved words (`do`, `then`, `!`, `time -p`, …), a `for`/`select`
/// header and the wrappers in [`PEELED_WRAPPERS`] (parsed by
/// `delegated_command_tokens`) off `tokens`, whose redirections are already
/// removed.
fn peel(mut words: Vec<String>, reaches: &dyn Fn(&str) -> bool) -> Peeled {
    let mut out = Peeled::default();
    let original = words.clone();
    let mut after_wrapper = false;
    for _ in 0..MAX_PEEL {
        if !after_wrapper {
            let skip = words
                .iter()
                .take_while(|w| is_assignment_word(w) || matches!(w.as_str(), "{" | "("))
                .count();
            words.drain(..skip);
        }
        let Some(first) = words.first().cloned() else {
            return out;
        };
        if COMMAND_KEYWORDS.contains(&first.as_str()) {
            words.remove(0);
            after_wrapper = false;
            continue;
        }
        if first == "time" {
            words.remove(0);
            while matches!(words.first().map(String::as_str), Some("-p" | "--")) {
                words.remove(0);
            }
            after_wrapper = false;
            continue;
        }
        if matches!(first.as_str(), "for" | "select") {
            let body_at = words.iter().position(|w| w == "do");
            let list_end = body_at.unwrap_or(words.len());
            let list = if words.get(2).map(String::as_str) == Some("in") {
                words[3.min(list_end)..list_end]
                    .iter()
                    .map(|w| w.trim_end_matches(';').to_string())
                    .collect()
            } else {
                Vec::new()
            };
            out.header.get_or_insert_with(Vec::new).extend(list);
            words = body_at.map_or_else(Vec::new, |at| words[at + 1..].to_vec());
            after_wrapper = false;
            continue;
        }
        let wrapper = basename(&first);
        if !PEELED_WRAPPERS.contains(&wrapper.as_str()) {
            words[0] = wrapper;
            out.program = words;
            return out;
        }
        let rest = &words[1..];
        let inner = super::enforcement::delegated_command_tokens(&wrapper, rest);
        let own = if rest.ends_with(&inner) {
            &rest[..rest.len() - inner.len()]
        } else {
            rest
        };
        let risky = own.iter().any(|w| reaches(w))
            || (wrapper == "env" && env_relocates(own))
            || super::enforcement::wrapper_assignment_words(&wrapper, rest)
                .iter()
                .any(|a| changes_lookup(a));
        if risky && out.conservative.is_none() {
            // The wrapper as written, plus the words it splits out of a
            // string (`env -S 'rm -rf ~'`) when they are not its own.
            let mut as_written = words.clone();
            as_written[0] = wrapper;
            if !rest.ends_with(&inner) {
                as_written.extend(inner.iter().cloned());
            }
            out.conservative = Some(as_written);
        }
        words = inner;
        after_wrapper = true;
    }
    // Nested deeper than this check peels: judged as written.
    let mut as_written = original;
    if let Some(first) = as_written.first_mut() {
        *first = basename(first);
    }
    out.conservative.get_or_insert(as_written);
    out
}

/// What `tokens`, one simple command as written, does to lean-ctx's state:
/// a redirection into it writes it, whatever the program and wherever the
/// redirection stands; a `for`/`select` header may not list a word inside
/// it; otherwise the command behind its reserved words and wrappers is
/// judged by its program (#2231).
fn touches_protected(
    tokens: &[String],
    protected: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> Option<Tampering> {
    let inside = |token: &str| names_inside(token, protected, homes);
    let reaches = |token: &str| names_reaching(token, protected, homes);
    let (words, removed) = split_redirections(tokens);
    let shown = |base: &str, token: &str| {
        let path = word_paths(token, homes)
            .last()
            .map_or_else(|| token.to_string(), |p| p.display().to_string());
        format!("{base} {path}")
    };
    // A redirect into lean-ctx's state writes it, whatever the program.
    if let Some(target) = (0..tokens.len())
        .filter_map(|i| redirect_target(tokens, i))
        .find(|t| inside(t))
    {
        let base = words.first().map_or_else(String::new, |w| basename(w));
        return Some(Tampering::new(shown(&base, target), true));
    }
    // A removed word naming a directory above the state was likely a quoted
    // operand (`rm -rf ">" ~`), not a redirection: judge the line as written.
    if removed.iter().any(|w| reaches(w)) {
        let mut as_written = tokens.to_vec();
        as_written[0] = basename(&as_written[0]);
        if let Some(verdict) = touches_program(&as_written, protected, homes) {
            return Some(verdict);
        }
    }
    let peeled = peel(words, &reaches);
    if let Some(word) = peeled.header.iter().flatten().find(|w| inside(w)) {
        return Some(Tampering::new(shown("for", word), false));
    }
    if let Some(verdict) = peeled
        .conservative
        .as_deref()
        .and_then(|as_written| touches_program(as_written, protected, homes))
    {
        return Some(verdict);
    }
    touches_program(&peeled.program, protected, homes)
}

/// The `sed` command `tokens` runs: itself, or the one behind wrappers that
/// run the command after their own words (`xargs -0 sed …`, `sudo sed …`).
fn sed_command(tokens: &[String]) -> Option<Vec<String>> {
    let mut words = tokens.to_vec();
    for _ in 0..MAX_PEEL {
        let base = basename(words.first()?);
        if matches!(base.as_str(), "sed" | "gsed") {
            words[0] = base;
            return Some(words);
        }
        if super::enforcement::RUNNING_WRAPPERS.contains(&base.as_str()) {
            // Any word that may be the wrapper's target (`firejail --profile
            // p sed …`).
            return super::enforcement::wrapper_target_candidates(&words)
                .into_iter()
                .find_map(|at| sed_command(&words[at..]));
        }
        if !super::enforcement::DELEGATION_COMMANDS.contains(&base.as_str()) {
            return None;
        }
        words = super::enforcement::delegated_command_tokens(&base, &words[1..]);
    }
    None
}

/// `rg` without a preprocessor only reads what it searches. With `--pre` it
/// runs that command on each file, which may write it.
fn rg_reads_only(tokens: &[String]) -> bool {
    tokens.first().is_some_and(|program| program == "rg")
        && super::exec_options::exec_options(tokens).is_empty()
}

/// `tar` creating or listing an archive reads the paths it names and writes
/// only the archive. `Some(archive)` for such a command (`-` when the
/// archive goes to standard output); `None` for any other `tar`, or one
/// with an option outside the small set read here, which stays judged as a
/// writer of every path it names.
fn tar_archive_only(tokens: &[String]) -> Option<String> {
    const SHORT: &str = "ctfvzjJaChpP";
    const LONG: &[&str] = &[
        "--create",
        "--list",
        "--verbose",
        "--gzip",
        "--bzip2",
        "--xz",
        "--zstd",
        "--auto-compress",
        "--dereference",
        "--preserve-permissions",
        "--absolute-names",
    ];
    let program = tokens.first()?;
    if !matches!(program.as_str(), "tar" | "bsdtar" | "gtar")
        || !super::exec_options::exec_options(tokens).is_empty()
    {
        return None;
    }
    let args = &tokens[1..];
    let mut archive: Option<String> = None;
    let mut mode = false;
    let mut moves = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let traditional = i == 0 && !arg.starts_with('-');
        if let Some(value) = arg.strip_prefix("--file=") {
            archive.replace(value.to_string()).is_none().then_some(())?;
        } else if arg == "--file" {
            i += 1;
            archive
                .replace(args.get(i)?.clone())
                .is_none()
                .then_some(())?;
        } else if arg.starts_with("--") {
            mode |= matches!(arg, "--create" | "--list");
            LONG.contains(&arg).then_some(())?;
        } else if traditional || (arg.starts_with('-') && arg.len() > 1) {
            let letters = if traditional { arg } else { &arg[1..] };
            for (at, letter) in letters.char_indices() {
                SHORT.contains(letter).then_some(())?;
                mode |= matches!(letter, 'c' | 't');
                if letter == 'C' {
                    // `-C DIR` takes the next word (or the rest).
                    if traditional {
                        return None;
                    }
                    moves = true;
                    if at + 1 == letters.len() {
                        i += 1;
                    }
                    break;
                }
                if letter == 'f' {
                    let value = if traditional || at + 1 == letters.len() {
                        i += 1;
                        args.get(i)?.clone()
                    } else {
                        letters[at + 1..].to_string()
                    };
                    archive.replace(value).is_none().then_some(())?;
                    break;
                }
            }
        }
        i += 1;
    }
    // Whether a relative archive name is opened before or after `-C`
    // differs between implementations.
    if moves
        && archive
            .as_deref()
            .is_some_and(|a| a != "-" && !a.starts_with(['/', '~', '$']))
    {
        return None;
    }
    mode.then(|| archive.unwrap_or_else(|| "-".to_string()))
}

/// The program words (`peel`) of a command when it moves the shell into a
/// directory (`cd`, `pushd`, `popd`, also behind `builtin`/`command`).
fn directory_change(tokens: &[String]) -> Option<Vec<String>> {
    let mut program = peel(without_redirections(tokens), &|_| false).program;
    // zsh's other name for `cd`.
    if program.first().is_some_and(|b| b == "chdir") {
        program[0] = "cd".to_string();
    }
    program
        .first()
        .is_some_and(|b| matches!(b.as_str(), "cd" | "pushd" | "popd"))
        .then_some(program)
}

/// What one simple command, its program word a basename, does to lean-ctx's
/// state.
fn touches_program(
    tokens: &[String],
    protected: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> Option<Tampering> {
    let base = tokens.first()?.as_str();
    let inside = |token: &str| names_inside(token, protected, homes);
    let target_hits = |p: &std::path::Path| {
        protected
            .iter()
            .any(|dir| within(p, dir) || ancestor_of(p, dir))
    };
    let reaches = |token: &str| names_reaching(token, protected, homes);
    // A word naming a protected directory anywhere inside it (a sed or awk
    // script: `sed -n '1w ~/.config/lean-ctx/config.toml'`).
    let mentions = |token: &str| {
        inside(token) || {
            let text = path_key(std::path::Path::new(token));
            protected.iter().any(|dir| {
                spellings(dir, homes)
                    .iter()
                    .any(|form| text.contains(form.as_str()))
            })
        }
    };
    let shown = |token: &str| {
        let path = word_paths(token, homes)
            .last()
            .map_or_else(|| token.to_string(), |p| p.display().to_string());
        format!("{base} {path}")
    };
    let writes = |what: String| Some(Tampering::new(what, true));
    // A redirect into lean-ctx's state writes it, whatever the program.
    if let Some(target) = (1..tokens.len())
        .filter_map(|i| redirect_target(tokens, i))
        .find(|t| inside(t))
    {
        return writes(shown(target));
    }
    if DIRECTORY_CHANGERS.contains(&base) {
        let named = tokens[1..].iter().find(|t| inside(t))?;
        return Some(Tampering::new(shown(named), false));
    }
    if READ_ONLY_COMMANDS.contains(&base) || rg_reads_only(tokens) || filter_reads_only(tokens) {
        return None;
    }
    if let Some(archive) = tar_archive_only(tokens) {
        return if inside(&archive) {
            writes(shown(&archive))
        } else {
            None
        };
    }
    // lean-ctx itself, and `cargo run -- …` (lean-ctx run from its source).
    let leanctx_args = if base == "lean-ctx" || base == "lean-ctx.exe" {
        Some(&tokens[1..])
    } else if base == "cargo" && tokens.get(1).is_some_and(|t| t == "run") {
        tokens
            .iter()
            .position(|t| t == "--")
            .map(|at| &tokens[at + 1..])
    } else {
        None
    };
    if let Some(args) = leanctx_args {
        if args
            .first()
            .is_some_and(|sub| LEANCTX_READ_SUBCOMMANDS.contains(&sub.as_str()))
        {
            return None;
        }
        if base != "cargo" {
            // After a `cd` this check cannot follow, a relative output
            // path may be anywhere.
            if line_cwds().is_none()
                && let Some(word) = args.iter().skip(1).find(|t| !t.starts_with('-'))
            {
                return Some(Tampering {
                    unplaced: Some(unknown_cwd_cause()),
                    ..Tampering::new(format!("{base} {word}"), false)
                });
            }
            let named = args.iter().find(|t| inside(t))?;
            return writes(shown(named));
        }
    }
    // After a `cd` this check cannot follow, a relative path a writing
    // program writes may be anywhere. For curl and wget only the files they
    // write count (`-o`, `-O`, wget's document directory) — never the URL or
    // another option's value (#2201).
    if WRITE_PROGRAMS.contains(&base) && line_cwds().is_none() {
        let relative = if matches!(base, "curl" | "wget") {
            download_targets(base, &tokens[1..])
                .into_iter()
                .find(|t| is_relative_operand(t))
                .map(|t| {
                    if t == "." {
                        "(a download into the working directory)".to_string()
                    } else {
                        t
                    }
                })
        } else {
            tokens[1..].iter().find(|t| is_relative_operand(t)).cloned()
        };
        if let Some(word) = relative {
            return Some(Tampering {
                unplaced: Some(unknown_cwd_cause()),
                ..Tampering::new(format!("{base} {word}"), false)
            });
        }
    }
    // GHSA-cfmv-qg29-3rvp: programs that write into the working directory
    // or a relative path given to them (`sed -i f`, `tar -x`, `sort -o f`,
    // `gzip f`, `patch`, `split`) after a `cd` this check cannot follow.
    if line_cwds().is_none()
        && let Some(word) = writes_into_cwd(base, &tokens[1..])
    {
        return Some(Tampering {
            unplaced: Some(unknown_cwd_cause()),
            ..Tampering::new(format!("{base} {word}"), false)
        });
    }
    if base == "git" {
        // GHSA-fv44-pm58-9c8p: `--output` writes its file wherever the
        // repository is (`git -C /tmp/r log --output=~/.config/lean-ctx/x`).
        let dir = option_value(&tokens[1..], "-C", "");
        for target in git_output_targets(&tokens[1..]) {
            let placed = match dir {
                Some(d) if is_relative_operand(&target) => format!("{d}/{target}"),
                _ => target,
            };
            if inside(&placed) {
                return writes(shown(&placed));
            }
            if is_relative_operand(&placed) && line_cwds().is_none() {
                return Some(Tampering {
                    unplaced: Some(unknown_cwd_cause()),
                    ..Tampering::new(format!("{base} --output={placed}"), false)
                });
            }
        }
        // After a `cd` this check cannot follow, git may run anywhere,
        // inside the state too: only reads run unless an absolute `-C`
        // places it. A git chain behind a literal `cd DIR &&` runs in DIR
        // only (gh-2276).
        let reach_at = |dir: &std::path::Path| {
            let reach = if protected.iter().any(|p| within(dir, p)) {
                StateReach::Inside
            } else if target_hits(dir) {
                StateReach::Above
            } else {
                StateReach::Apart
            };
            (reach, dir.display().to_string())
        };
        let run_dirs =
            line_cwds().map(|cwds| LINE_GIT_CWD.with(|g| g.borrow().clone()).unwrap_or(cwds));
        let cwd = match &run_dirs {
            None => Some((
                StateReach::Inside,
                format!("unknown after {}", unknown_cwd_cause()),
            )),
            Some(dirs) => dirs
                .iter()
                .map(|d| reach_at(d))
                .max_by_key(|(reach, _)| *reach),
        };
        let cwd_repo = run_dirs
            .as_deref()
            .unwrap_or_default()
            .iter()
            .flat_map(|d| discovered_repository_roots(d))
            .map(|root| reach_at(&root))
            .max_by_key(|(reach, _)| *reach);
        let discover = |word: &str| -> Vec<String> {
            if word.contains(['$', '`', OPAQUE_MARK]) {
                return Vec::new();
            }
            let mut roots: Vec<String> = Vec::new();
            for path in as_paths(word, homes) {
                for root in discovered_repository_roots(&path) {
                    let root = root.display().to_string();
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                }
            }
            roots
        };
        let show = |token: &str| {
            word_paths(token, homes)
                .last()
                .map_or_else(|| token.to_string(), |p| p.display().to_string())
        };
        let place = GitPlace {
            reaches: &reaches,
            inside: &inside,
            show: &show,
            cwd_unknown: run_dirs.is_none().then(unknown_cwd_cause),
            cwd,
            env: SEGMENT_GIT_ENV.with(|e| e.borrow().clone()),
            cwd_repo,
            discover: &discover,
        };
        // A git chain's relative words (`git checkout .`) resolve where its
        // `cd` took it, not where the line started.
        let chain = LINE_GIT_CWD.with(|g| g.borrow().clone());
        let started = chain.map(|dirs| {
            LINE_CWD.with(|c| std::mem::replace(&mut *c.borrow_mut(), LineCwd::At(dirs)))
        });
        let verdict = git_effect(tokens, &place);
        if let Some(started) = started {
            LINE_CWD.with(|c| *c.borrow_mut() = started);
        }
        return verdict.map(|refusal| Tampering {
            rule: Some(GIT_STATE_RULE),
            run_dir_unknown: refusal.unknown_run_dir,
            ..Tampering::new(refusal.what, true)
        });
    }
    if let Some(word) = extraction_effect(tokens, &reaches) {
        return writes(shown(&word));
    }
    if VIEWERS.contains(&base) && !viewer_writes(tokens) {
        return None;
    }
    // curl/wget: any output option (`-o`, `-O`, `-D`, `-c`, `--trace`,
    // `--stderr`, a log file) inside the state writes it; a download
    // directory above it (`wget -P ~`) only creates a file there. A file
    // curl joins onto `--output-dir` is judged where it lands
    // (`--output-dir ~/.config -o lean-ctx/config.toml`). A config file the
    // call reads (`curl -K`, `-w @FILE`, `wget --config`) may name the state
    // in a way no token shows, so it counts as writing it wherever the call
    // runs (#2212, the #2165 write-anywhere path).
    if matches!(base, "curl" | "wget") {
        let targets = download_targets(base, &tokens[1..]);
        if targets.iter().any(|t| t == UNKNOWN_DOWNLOAD_TARGET) {
            return writes(format!("{base} {UNKNOWN_DOWNLOAD_TARGET}"));
        }
        return tokens[1..]
            .iter()
            .find(|t| inside(t))
            .cloned()
            .or_else(|| targets.into_iter().find(|t| inside(t)))
            .and_then(|t| writes(shown(&t)));
    }
    if let Some(verdict) = plain_copy_effect(tokens, &inside, &reaches, &target_hits, homes) {
        return verdict.err().and_then(|word| writes(shown(&word)));
    }
    // sed's `w`/`W` commands and the `w` flag of `s` write the file they
    // name, also relative to a directory the line moved into; `r`/`R` read
    // theirs, which stays allowed like `cat`. A name the shell completes at
    // run time (`w $OUT`) cannot be placed, so it counts as a write there.
    // Behind a wrapper that is judged as written (`xargs sed …`), sed runs
    // the same script.
    if let Some(sed) = sed_command(tokens) {
        let unplaced = |file: &str| {
            file.contains(['`', OPAQUE_MARK])
                || file.contains("$(")
                || (file.contains('$')
                    && !["$HOME/", "${HOME}/"].iter().any(|h| file.starts_with(h)))
        };
        if let Some(file) = super::exec_options::sed_written_files(&sed)
            .into_iter()
            .find(|file| inside(file) || unplaced(file))
        {
            return writes(shown(&file));
        }
    }
    // Scripts and `find` are judged by what they do: `sed -n` reads.
    if SCRIPT_PROGRAMS.contains(&base) || base == "find" {
        let named = tokens[1..].iter().find(|t| mentions(t) || reaches(t))?;
        return program_effect(tokens).map(|writes| Tampering::new(shown(named), writes));
    }
    // Every other program naming the state or a directory above it may
    // write there.
    let named = tokens[1..].iter().find(|t| reaches(t))?;
    Some(Tampering::new(shown(named), WRITE_PROGRAMS.contains(&base)))
}

/// Git's location variables that may be set for the `git` of `segment`:
/// its own assignments up to the program (a prefix, `env NAME=…`) and every
/// value the line assigns them (`export GIT_WORK_TREE=…; git …`), the scan
/// being flow-insensitive like `git_environment_reaching`'s.
fn segment_git_environment(segment: &str) -> Vec<(String, String)> {
    let tokens = crate::shell_tokenize(segment.trim());
    let Some(git) = tokens.iter().position(|t| basename(t) == "git") else {
        return Vec::new();
    };
    let mut found: Vec<(String, String)> = tokens[..git]
        .iter()
        .filter_map(|t| t.split_once('='))
        .filter(|(name, _)| GIT_LOCATION_VARIABLES.contains(name))
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
    LINE_VARS.with(|vars| {
        for (name, values) in vars.borrow().iter() {
            if GIT_LOCATION_VARIABLES.contains(&name.as_str()) {
                for value in values {
                    found.push((name.clone(), value.clone()));
                }
            }
        }
    });
    found
}

/// Clears [`SEGMENT_GIT_ENV`] when the segment's check ends.
struct SegmentGitEnv;

impl Drop for SegmentGitEnv {
    fn drop(&mut self) {
        SEGMENT_GIT_ENV.with(|e| e.borrow_mut().clear());
    }
}

/// Variables that move the repository `git` works on.
const GIT_LOCATION_VARIABLES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
];

/// GHSA-cfmv-qg29-3rvp: a `git` run with `GIT_DIR`/`GIT_WORK_TREE` (a
/// prefix, `env`, or set earlier on the line) naming lean-ctx's state or a
/// directory above it works there like `--git-dir`/`--work-tree`. The
/// assignment that does, if any.
fn git_environment_reaching(
    segment: &str,
    protected: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> Option<String> {
    let tokens = crate::shell_tokenize(segment.trim());
    if !tokens.iter().any(|t| basename(t) == "git") {
        return None;
    }
    let reaches = |value: &str| {
        expand_braces(value)
            .iter()
            .any(|v| names_reaching(&v.replace(OPAQUE_MARK, ""), protected, homes))
    };
    let mut assignments: Vec<(String, String)> = tokens
        .iter()
        .filter_map(|t| t.split_once('='))
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
    LINE_VARS.with(|vars| {
        for (name, values) in vars.borrow().iter() {
            for value in values {
                assignments.push((name.clone(), value.clone()));
            }
        }
    });
    assignments
        .into_iter()
        .find(|(name, value)| GIT_LOCATION_VARIABLES.contains(&name.as_str()) && reaches(value))
        .map(|(name, value)| format!("{name}={value}"))
}

/// Whether an absolute `path` lies in lean-ctx's own config, data or state
/// directories (as this process resolves them and at the real user's home),
/// also after resolving its existing ancestors through symlinks. The native
/// write guard (`hook write-guard`) uses it to keep an agent's Write/Edit
/// from reconfiguring lean-ctx, as `check_state_tampering` does for the
/// shell.
pub fn is_leanctx_state_path(path: &std::path::Path) -> bool {
    let protected = protected_dirs();
    [resolve_existing(path), path.to_path_buf()]
        .iter()
        .any(|p| protected.iter().any(|dir| within(p, dir)))
}

/// The file name of the release ids, matched in any word.
const RELEASE_IDS_NAME: &str = "directive-release-ids";

/// The word of `tokens` (one simple command as written) through which it
/// reads the agent records in `records`, judged as written and once for
/// every value of the line's variables and brace alternatives
/// (`{lean-ctx,x}`, `d=…; cat $d/…`, `for f in …`). A run-time value used
/// whole names nothing; a path below one is judged as written.
fn reads_agent_records(
    tokens: &[String],
    records: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> Option<RecordsHit> {
    if let Some(word) = records_word(tokens, records, homes) {
        return Some(RecordsHit::Named(word));
    }
    let word = record_variants(tokens)?
        .iter()
        .filter(|variant| variant.as_slice() != tokens)
        .find_map(|variant| records_word(variant, records, homes))?;
    // #2319: a word reaching the records only through a value this check
    // could not follow is named as written, not as the directory standing in
    // for that value.
    Some(
        tokens
            .iter()
            .find(|token| opaque_record_word(token, records, homes))
            .map_or(RecordsHit::Named(word), |token| {
                RecordsHit::Unresolved(unmark_literals(token))
            }),
    )
}

/// How a command reaches the agent records: through a word that names them
/// (as written or through a variable bound to their path), or through a
/// word whose run-time value stands for lean-ctx's state (fail closed).
enum RecordsHit {
    Named(String),
    Unresolved(String),
}

/// Whether `token` reaches the agent records only through a run-time value
/// ([`OPAQUE_MARK`]) in one of the values it may stand for.
fn opaque_record_word(
    token: &str,
    records: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> bool {
    let single = [token.to_string()];
    let (Some(raw), Some(mapped)) = (expanded_variants(&single), record_variants(&single)) else {
        return false;
    };
    raw.iter().zip(&mapped).any(|(raw, mapped)| {
        raw.iter().any(|w| w.contains(OPAQUE_MARK))
            && records_word(mapped, records, homes).is_some()
    })
}

/// [`expanded_variants`] for the agent records: a run-time value used as
/// a whole word is left empty, one used as a directory (`"$d/x"`) stays
/// the path below lean-ctx's state it stands for, and one inside a word
/// (`lean"$d"`) reads as a glob.
fn record_variants(tokens: &[String]) -> Option<Vec<Vec<String>>> {
    let marked = opaque_values();
    let word = |token: String| {
        if marked.contains(&token) {
            return String::new();
        }
        let mut token = token;
        for value in &marked {
            let mut from = 0;
            while let Some(at) = token[from..].find(value.as_str()).map(|i| i + from) {
                let end = at + value.len();
                if at == 0 && token[end..].starts_with('/') {
                    from = end;
                } else {
                    token.replace_range(at..end, "*");
                    from = at + 1;
                }
            }
        }
        token.replace(OPAQUE_MARK, "")
    };
    Some(
        expanded_variants(tokens)?
            .into_iter()
            .map(|variant| variant.into_iter().map(word).collect())
            .collect(),
    )
}

/// [`reads_agent_records`] for one variant: a path or glob inside the
/// records, a longer word spelling them (a script), or the release ids'
/// file name. Recursive readers, listers and output handed on to other
/// commands are judged over the whole line ([`check_records_line`]).
fn records_word(
    tokens: &[String],
    records: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
) -> Option<String> {
    let spelled = |token: &str| {
        let text = path_key(std::path::Path::new(token)).to_lowercase();
        text.contains(RELEASE_IDS_NAME)
            || records.iter().any(|dir| {
                spellings(dir, homes)
                    .iter()
                    .any(|form| records_guard::holds_path(&text, &form.to_lowercase()))
            })
    };
    tokens
        .iter()
        .find(|t| names_record(t, records, homes, false) || spelled(t))
        .cloned()
}

/// Whether `token` names a path inside the agent records, or with
/// `recursive` a directory above them. A glob counts where it can match
/// them: its literal prefix lies inside them, or (with as many `/` left in
/// the pattern as the records lie below the prefix, any number for `**` or
/// `recursive`) above them. `[[`, `/*` or `*` in another directory do not.
fn names_record(
    token: &str,
    records: &[std::path::PathBuf],
    homes: &[std::path::PathBuf],
    recursive: bool,
) -> bool {
    let Some(glob) = glob_start(token) else {
        return word_paths(token, homes).iter().any(|p| {
            records
                .iter()
                .any(|dir| within_record(p, dir) || (recursive && ancestor_of(p, dir)))
        });
    };
    let (prefix, pattern) = token.split_at(glob);
    let placed;
    let prefix = if prefix.starts_with(['~', '$']) || prefix.contains(['/', '\\']) {
        prefix
    } else {
        placed = format!("./{prefix}");
        placed.as_str()
    };
    let depth = pattern.matches('/').count();
    let any_depth = recursive || pattern.contains("**");
    word_paths(prefix, homes).iter().any(|p| {
        let key = path_key(p).to_lowercase();
        records.iter().any(|dir| {
            if within_record(p, dir) {
                return true;
            }
            let dir = path_key(dir).to_lowercase();
            dir.strip_prefix(key.as_str()).is_some_and(|rest| {
                any_depth || rest.trim_start_matches('/').matches('/').count() <= depth
            })
        })
    })
}

/// Where the pattern characters of `token` start, as pathname expansion
/// reads them: `*`, `?`, or a `[` closed by a `]` in the same path
/// component. A `[` without one, or with a `/` before it, is a plain
/// character (`sed '/[/]/s/a/b/'` names no directory).
fn glob_start(token: &str) -> Option<usize> {
    token.char_indices().find_map(|(at, c)| match c {
        '*' | '?' => Some(at),
        '[' => {
            let rest = &token[at + 1..];
            // `[]…]` and `[!]…]`: a `]` right after the opening is a member.
            let skip = usize::from(rest.starts_with('!') || rest.starts_with('^'));
            let body = &rest[skip..];
            let lead = usize::from(body.starts_with(']'));
            let close = body[lead..].find([']', '/'])?;
            (body.as_bytes()[lead + close] == b']').then_some(at)
        }
        _ => None,
    })
}

/// Rejects a command that would change lean-ctx's own state from an agent
/// shell (deleting `worker.json` would lift the person's pause; editing the
/// claims file would steal a fencing token). Reading stays allowed, judged by
/// what the command does rather than by its program: `sed -n 1,3p` reads,
/// `sed -i` writes (#2165).
///
/// `segment` is the simple command as written; `tokens` the caller's words
/// for it, which drop a leading redirection's target (`>~/x timeout 5
/// true`): the segment's own words are judged, the caller's only when the
/// segment has none. A command behind `timeout`, `nice`, `env`, a reserved word or a
/// `for` header is judged by its program (#2231), once for every value of
/// the loop variables it expands.
pub(super) fn check_state_tampering(segment: &str, tokens: &[String]) -> Result<(), ShellError> {
    judge_state(segment, tokens, false)
}

/// [`check_state_tampering`] for a command judged once more because the line
/// changed the directory. What is refused for a value set at run time does
/// not depend on that; the first reading has decided it.
pub(super) fn check_place(segment: &str, tokens: &[String]) -> Result<(), ShellError> {
    judge_state(segment, tokens, true)
}

fn judge_state(segment: &str, tokens: &[String], place_only: bool) -> Result<(), ShellError> {
    let homes = homes();
    let command = crate::skip_env_assignments(segment.trim());
    let mut raw = literal_tokens(command).unwrap_or_else(|| crate::shell_tokenize(command));
    if raw.first().is_some_and(|t| t == "{") {
        raw.remove(0);
    }
    // A segment of a line whose groups are not opened (`(cd /tmp`): the
    // program is the word after the `(`. A `cd` there moves only the
    // subshell, so it is not followed; the opened line is judged separately.
    let subshell = raw.first().is_some_and(|t| t.starts_with('('));
    if subshell {
        let program = raw[0].trim_start_matches('(').to_string();
        if program.is_empty() {
            raw.remove(0);
        } else {
            raw[0] = program;
        }
    }
    let words: &[String] = if raw.is_empty() { tokens } else { &raw };
    let protected = protected_dirs();
    SEGMENT_GIT_ENV.with(|e| *e.borrow_mut() = segment_git_environment(segment));
    let _git_env = SegmentGitEnv;
    // The agent records are not readable from an agent shell (§37.4).
    match reads_agent_records(words, &records_guard::record_dirs(), &homes) {
        Some(RecordsHit::Named(word)) => return Err(records_guard::records_refusal(&word)),
        Some(RecordsHit::Unresolved(word)) if !place_only => {
            return Err(records_guard::unresolved_records_refusal(&word));
        }
        Some(RecordsHit::Unresolved(_)) | None => {}
    }
    let mut verdict = match bound_variants(words) {
        // A run-time value counts only where the program writes through it.
        Some(variants) => variants.iter().find_map(|variant| {
            touches_protected(&variant.words, &protected, &homes)
                .filter(|t| !variant.opaque || t.writes || t.unplaced.is_some())
                .map(|mut t| {
                    // #2267: the state directory only stands in for a
                    // run-time value; name the words the command wrote.
                    if variant.runtime {
                        t.what = unmark_literals(&words.join(" "));
                        // A write refused whatever the value is names the
                        // state itself; the value is not the reason then. A
                        // refusal for a directory it cannot place names no
                        // state either.
                        t.runtime = !t.writes
                            || touches_protected(&variant.elsewhere, &protected, &homes)
                                .is_none_or(|e| {
                                    e.unplaced.is_some() || e.run_dir_unknown.is_some()
                                });
                    }
                    t
                })
        }),
        None => Some(Tampering::new(
            format!(
                "{} (a loop over too many words)",
                unmark_literals(&words.join(" "))
            ),
            false,
        )),
    };
    if verdict.is_none() {
        verdict = git_environment_reaching(segment, &protected, &homes)
            .map(|word| Tampering::new(format!("git {word}"), true));
    }
    if place_only {
        verdict = verdict.filter(|t| !t.runtime || t.run_dir_unknown.is_some());
    }
    let words: Vec<String> = words.iter().map(|w| unmark_literals(w)).collect();
    if !subshell && let Some(mut program) = directory_change(&words) {
        if let Some(dir) = fixed_cd_word(segment) {
            program = vec!["cd".to_string(), dir];
        }
        follow_directory_change(&program, &homes);
    }
    match verdict {
        Some(Tampering {
            what,
            unplaced: Some(cause),
            ..
        }) => Err(format!(
            "[BLOCKED — DO NOT RETRY] `{what}` writes a relative path, and {cause} could not \
             be resolved, so this check cannot tell whether it lands in lean-ctx's own state \
             (pause, claims, keys). Use a literal directory in the `cd`, or give the path \
             absolute."
        )
        .into()),
        Some(Tampering {
            what,
            run_dir_unknown: Some(cause),
            ..
        }) => Err(format!(
            "[BLOCKED — DO NOT RETRY] `{what}` would run in a directory this check cannot \
             tell: the run directory is unknown after {cause}, so it may lie inside lean-ctx's \
             own state (pause, claims, keys), where git may only read. Use a literal absolute \
             directory in the `cd`, or place the repository with an absolute `git -C DIR`. This \
             is lean-ctx's built-in state guard, not an allowlist rule: `lean-ctx allow` cannot \
             lift it."
        )
        .into()),
        Some(Tampering {
            what,
            writes: true,
            runtime: true,
            ..
        }) => Err(format!(
            "[BLOCKED — DO NOT RETRY] `{what}` depends on {}. This check cannot work out that \
             value, so the command may change lean-ctx's own state (pause, claims, keys) and \
             cannot run from an agent shell. Work that value out on its own first and write \
             it literally in the command. This is lean-ctx's built-in state guard, not \
             an allowlist rule: `lean-ctx allow` cannot lift it.",
            unworked_value(&what)
        )
        .into()),
        Some(Tampering {
            what,
            writes: true,
            rule,
            ..
        }) => {
            let rule = rule.map(|r| format!(" Rule: {r}.")).unwrap_or_default();
            Err(format!(
                "[BLOCKED — DO NOT RETRY] `{what}` changes lean-ctx's own state (pause, claims, \
                 keys) and cannot run from an agent shell.{rule} This is lean-ctx's built-in \
                 state guard, not an allowlist rule: `lean-ctx allow` cannot lift it. Ask the \
                 user to run it in their own terminal if they want it."
            )
            .into())
        }
        Some(Tampering {
            what,
            writes: false,
            unplaced: None,
            runtime: true,
            ..
        }) => Err(format!(
            "[BLOCKED — DO NOT RETRY] `{what}` passes {} to a program whose effect cannot be \
             told from the command. This check cannot work out that value, so it may name \
             lean-ctx's own state (pause, claims, keys), and the command cannot run from an \
             agent shell. Write that word literally; otherwise ask the user to run the \
             command in their own terminal.",
            unworked_value(&what)
        )
        .into()),
        Some(Tampering {
            what,
            writes: false,
            unplaced: None,
            ..
        }) => Err(format!(
            "[BLOCKED — DO NOT RETRY] `{what}` runs a program on lean-ctx's own state (pause, \
             claims, keys) whose effect cannot be told from the command, so it may change \
             that state and cannot run from an agent shell. To read the file, use cat, head, \
             grep or `sed -n`; to change it, ask the user to run the command in their own \
             terminal."
        )
        .into()),
        None => Ok(()),
    }
}

/// What [`check_state_tampering`] could not work out in `what`, for its
/// refusal: the first parameter expansion with an operator (`${p#*/}`), or
/// a value set at run time.
fn unworked_value(what: &str) -> String {
    let mut rest = what;
    while let Some(at) = rest.find("${") {
        let inner = &rest[at + 2..];
        let Some(close) = expansion_body_len(inner) else {
            break;
        };
        let body = &inner[..close];
        let name_len = body
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '@' || c == '*'))
            .unwrap_or(body.len());
        if name_len < body.len() || body.is_empty() {
            return format!("the parameter expansion `${{{body}}}`");
        }
        rest = &inner[close + 1..];
    }
    "a value set at run time (a command's output or a variable this check cannot follow)"
        .to_string()
}

#[path = "records_guard.rs"]
mod records_guard;
pub(crate) use records_guard::check_records_line;

#[cfg(test)]
#[path = "self_config_tests.rs"]
mod tests;
