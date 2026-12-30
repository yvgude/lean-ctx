use crate::core::{config, shell_allowlist};

const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024; // 8 MB
const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(2);
const HEAVY_MAX_BYTES: usize = 32 * 1024 * 1024; // 32 MB
const HEAVY_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(10);

pub(in crate::shell) fn exec_limits(command: &str) -> (usize, std::time::Duration) {
    let max_bytes = if is_heavy_command(command) {
        HEAVY_MAX_BYTES
    } else {
        DEFAULT_MAX_BYTES
    };
    let call = CALL_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed);
    (max_bytes, raised_to_call(shell_timeout(command), call))
}

/// The time limit the host's own tool call carries, in milliseconds, for the
/// one command a `lean-ctx -c` process runs; 0 when it named none.
static CALL_TIMEOUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `--timeout-ms=N`: the option of `lean-ctx -c` with which the hook passes
/// on the time limit of the host's tool call (#2376).
pub const CALL_TIMEOUT_FLAG: &str = "--timeout-ms=";

/// The milliseconds of a [`CALL_TIMEOUT_FLAG`] argument.
#[must_use]
pub fn call_timeout_arg(arg: &str) -> Option<u64> {
    let digits = arg.strip_prefix(CALL_TIMEOUT_FLAG)?;
    digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
}

/// Records the host's time limit for the command this process runs.
pub fn set_call_timeout_ms(ms: u64) {
    CALL_TIMEOUT_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// `limit`, raised to the host's own limit for the call. Never lowered: the
/// host ends a call at its shorter limit itself. An operator's
/// `LEAN_CTX_SHELL_TIMEOUT_MS` pin stays as it is.
fn raised_to_call(limit: std::time::Duration, call_ms: u64) -> std::time::Duration {
    if call_ms == 0 || env_u64("LEAN_CTX_SHELL_TIMEOUT_MS").is_some() {
        return limit;
    }
    limit.max(std::time::Duration::from_millis(
        call_ms.min(MAX_CALL_TIMEOUT_MS),
    ))
}

/// Resolve the timeout `ctx_shell` / the shell hook grants a command.
///
/// Heavy builds/tests (cargo install/nextest/build, npm ci, git commit/push, …)
/// get the long ceiling instead of being killed at the 2-minute default, keeping
/// the MCP path and the interactive hook consistent. The constants are
/// overridable so operators can pin any value. Precedence (first match wins):
///
/// 1. `LEAN_CTX_SHELL_TIMEOUT_MS` — universal override, in milliseconds.
/// 2. heavy command → `LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS` / config
///    `shell_heavy_timeout_secs`, else [`HEAVY_TIMEOUT`].
/// 3. normal command → `LEAN_CTX_SHELL_TIMEOUT_SECS` / config
///    `shell_timeout_secs`, else [`DEFAULT_TIMEOUT`].
#[must_use]
pub(crate) fn shell_timeout(command: &str) -> std::time::Duration {
    shell_timeout_with_override(command, None)
}

/// Hard ceiling for a per-call `timeout_ms` override: generous enough for any
/// legitimate build/release job, low enough that a typo'd value cannot wedge
/// the executor for days.
pub const MAX_CALL_TIMEOUT_MS: u64 = 3_600_000; // 1 hour

/// `shell_timeout` with an optional per-call override (ctx_shell's
/// `timeout_ms` arg). Precedence: operator env pin (`LEAN_CTX_SHELL_TIMEOUT_MS`)
/// > per-call override (clamped to [`MAX_CALL_TIMEOUT_MS`], zero ignored)
/// > per-tier env/config > built-in heavy/normal ceilings.
#[must_use]
pub fn shell_timeout_with_override(command: &str, override_ms: Option<u64>) -> std::time::Duration {
    if let Some(ms) = env_u64("LEAN_CTX_SHELL_TIMEOUT_MS") {
        return std::time::Duration::from_millis(ms);
    }
    if let Some(ms) = override_ms.filter(|n| *n > 0) {
        return std::time::Duration::from_millis(ms.min(MAX_CALL_TIMEOUT_MS));
    }
    if is_heavy_command(command) {
        if let Some(secs) = env_u64("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS")
            .or_else(|| config::Config::load().shell_heavy_timeout_secs)
        {
            return std::time::Duration::from_secs(secs);
        }
        HEAVY_TIMEOUT
    } else {
        if let Some(secs) = env_u64("LEAN_CTX_SHELL_TIMEOUT_SECS")
            .or_else(|| config::Config::load().shell_timeout_secs)
        {
            return std::time::Duration::from_secs(secs);
        }
        DEFAULT_TIMEOUT
    }
}

/// Parse a positive `u64` from an env var, ignoring absent/empty/zero/invalid
/// values so the caller falls through to the next precedence tier.
fn env_u64(var: &str) -> Option<u64> {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
}

/// #1113: detect shell loop constructs that are intentionally long-running.
/// Matches `while true`, `while :`, `while sleep`, `for … in`, and similar
/// patterns used for poll loops and background monitors — at any command
/// position, not only at the start: `cd x && while …` and the brace group the
/// agent-wrapper rebuild emits (`{ while …\n} && pwd -P >| …`, GH #2316) are
/// loops too.
fn is_loop_command(lower: &str) -> bool {
    static_loop_regex().is_match(lower)
}

fn static_loop_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?:^|[;&|({\n]|\bdo|\bthen)\s*(?:while|until)\s|(?:^|[;&|({\n]|\bdo|\bthen)\s*for\s+[a-z_][a-z0-9_]*\s+in\s")
            .expect("valid loop regex")
    })
}

/// The command a timeout tier is chosen for. The agent-wrapper rebuild puts
/// the real command in a brace group (`{ <cmd>\n} && pwd -P >| …`, #939);
/// classifying the group itself matched no heavy prefix, so every
/// hook-wrapped build, test or loop got the 2-minute default (GH #2316).
fn classification_view(command: &str) -> &str {
    let mut cmd = command.trim();
    if let Some(open) = cmd.strip_prefix('{')
        && let Some(close) = open.rfind("\n}")
        && open[close + 2..].trim_start().starts_with("&& pwd")
    {
        cmd = open[..close].trim();
    }
    while let Some(rest) = cmd.strip_prefix('{').or_else(|| cmd.strip_prefix('(')) {
        cmd = rest.trim_start();
    }
    cmd
}

/// Strip leading `KEY=value` env-var assignments from a command string.
/// Local copy of `rewrite_registry::strip_env_prefix` for decoupling.
fn strip_env_prefix(cmd: &str) -> &str {
    let mut rest = cmd;
    loop {
        let trimmed = rest.trim_start();
        if let Some(eq_pos) = trimmed.find('=') {
            let before_eq = &trimmed[..eq_pos];
            if !before_eq.is_empty()
                && before_eq
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && let Some(space_pos) = trimmed[eq_pos..].find(' ')
            {
                rest = &trimmed[eq_pos + space_pos..];
                continue;
            }
        }
        return trimmed;
    }
}

/// The command with its program reduced to the bare name: the directory part
/// of a path is dropped (`.venv/bin/python x` → `python x`) and a versioned
/// interpreter loses its version suffix (`python3.13` → `python3`), so the
/// heavy prefixes match however the program was invoked (#2324). A program
/// without `/` and without a version suffix comes back unchanged.
fn program_by_name(cmd: &str) -> String {
    let (program, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
    let mut name = program.rsplit('/').next().unwrap_or(program);
    if name.is_empty() {
        return cmd.to_string();
    }
    for interpreter in ["python3", "python", "pypy3", "node", "ruby", "perl"] {
        if let Some(version) = name
            .strip_prefix(interpreter)
            .and_then(|v| v.strip_prefix('.'))
            && !version.is_empty()
            && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            name = interpreter;
            break;
        }
    }
    if rest.is_empty() {
        name.to_string()
    } else {
        format!("{name} {rest}")
    }
}

/// The simple commands of a compound command line: every segment between
/// `&&`, `||`, `;`, `|`, `&` and newlines, looking into `( … )` and `{ … }`
/// groups and behind the shell keywords a command can follow. Operators in
/// quotes and heredoc bodies separate nothing.
fn command_segments(command: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &["if", "elif", "then", "else", "do", "time", "!"];
    let mut pending = vec![shell_allowlist::strip_all_heredoc_bodies(command)];
    let mut segments = Vec::new();
    while let Some(part) = pending.pop() {
        for segment in shell_allowlist::split_on_operators(&part) {
            let segment = segment.trim();
            let mut inner = segment;
            while let Some(rest) = inner.strip_prefix(['{', '(']).or_else(|| {
                KEYWORDS.iter().find_map(|keyword| {
                    inner
                        .strip_prefix(keyword)
                        .filter(|rest| rest.starts_with(char::is_whitespace))
                })
            }) {
                inner = rest.trim_start();
            }
            if inner.len() < segment.len() {
                // An opened group shields its operators no longer: split again.
                pending.push(inner.to_string());
            } else if !segment.is_empty() {
                segments.push(segment.to_string());
            }
        }
    }
    segments
}

fn is_heavy_command(command: &str) -> bool {
    let cmd = classification_view(command).trim();
    let lower = cmd.to_lowercase();
    // #1113: shell loops (`while true; do ... done`, `for i in ...`) are
    // intentionally long-running poll/monitor scripts. Killing them at 120s
    // breaks CI watchers and background monitors.
    if is_loop_command(&lower) {
        return true;
    }
    static HEAVY_PREFIXES: &[&str] = &[
        "cargo build",
        "cargo test",
        "cargo nextest",
        "cargo clippy",
        "cargo check",
        "cargo install",
        "cargo bench",
        "npm run build",
        "npm install",
        "npm ci",
        "pnpm install",
        "pnpm build",
        "yarn install",
        "yarn build",
        "bun install",
        "make",
        "cmake",
        "bazel build",
        "bazel test",
        "gradle build",
        "gradle test",
        "mvn package",
        "mvn install",
        "mvn test",
        "go build",
        "go test",
        "dotnet build",
        "dotnet test",
        "swift build",
        "swift test",
        "flutter build",
        "docker build",
        "docker compose build",
        "pip install",
        "poetry install",
        "uv sync",
        "bundle install",
        "mix compile",
        // Git commands that fire build/test hooks: a `pre-commit` running
        // `cargo clippy` or a `pre-push` running a full preflight can take
        // minutes, far past the 2-minute default. Killing git mid-hook leaves
        // the working tree staged-but-uncommitted and the push half-done, so
        // these get the heavy ceiling. `git status`/`log`/`diff` stay default
        // because the prefix is the full `git <verb>`.
        "git commit",
        "git push",
        // Scripts and test runners that scan repos, run audits, or invoke
        // subprocesses with their own timeouts. Killing them mid-run wastes
        // agent tokens on retries.
        "python3 ",
        "python ",
        "pytest",
        "bash scripts/",
        "sh scripts/",
        "./scripts/",
        // `timeout N cmd` wraps an intentionally long command — respect it.
        "timeout ",
        // Task runners wrap builds/test gates; the underlying job is what's
        // heavy, so the wrapper gets the same ceiling. A fast subcommand
        // (`mise ls`) merely inherits a longer kill deadline — harmless.
        "mise ",
        "just ",
    ];

    let cfg_prefixes = config::Config::load().shell_heavy_prefixes;
    let matches_heavy = |s: &str| {
        let matches = |s: &str| {
            HEAVY_PREFIXES.iter().any(|p| s.starts_with(p))
                || cfg_prefixes.iter().any(|p| s.starts_with(p.as_str()))
        };
        if matches(s) {
            return true;
        }
        // #2324: an interpreter or tool called by its path (`.venv/bin/python`,
        // `/opt/homebrew/bin/python3.13`) is the same program as its bare name.
        let program = program_by_name(s);
        program != s && matches(&program)
    };

    if matches_heavy(&lower) {
        return true;
    }

    // Agents prefix commands with `LEAN_CTX_DISABLED=1`, `RUST_LOG=debug`, etc.
    // Strip the assignments so the underlying command can match a heavy prefix.
    let stripped = strip_env_prefix(&lower);
    if stripped != lower && matches_heavy(stripped) {
        return true;
    }

    // Agents often prefix commands with `cd /path && ...` or `cd /path;`.
    // Extract the final segment after the last `&&` or `;` and check that too.
    let final_cmd = lower
        .rsplit_once("&&")
        .or_else(|| lower.rsplit_once(';'))
        .map_or("", |(_, rhs)| rhs.trim());

    if matches_heavy(final_cmd) || matches_heavy(strip_env_prefix(final_cmd)) {
        return true;
    }

    // The heavy part can be any segment: `cd rust && cargo test && echo ok`
    // was killed at the 2-minute default because it is neither first nor last.
    command_segments(&lower)
        .iter()
        .any(|segment| matches_heavy(segment) || matches_heavy(strip_env_prefix(segment)))
}

#[cfg(test)]
mod tests {
    /// #2376: the host's limit for the call raises lean-ctx's own, never
    /// lowers it.
    #[test]
    fn call_timeout_only_raises_the_limit() {
        let _lock = crate::core::data_dir::test_env_lock();
        let limit = std::time::Duration::from_mins(2);
        for (arg, secs) in [
            ("--timeout-ms=590000", 590),
            ("--timeout-ms=5000", 120),
            ("--timeout-ms=99999999", 3600),
        ] {
            let ms = super::call_timeout_arg(arg).expect(arg);
            assert_eq!(super::raised_to_call(limit, ms).as_secs(), secs, "{arg}");
        }
        for other in ["--timeout-ms=", "--timeout-ms=1s", "--timeout-ms", "ls"] {
            assert_eq!(super::call_timeout_arg(other), None, "{other}");
        }
    }

    #[test]
    fn heavy_commands_get_higher_byte_limits() {
        // exec_limits owns the byte ceiling; timeout resolution is covered by
        // `shell_timeout_resolves_heavy_normal_and_env_overrides` (which is
        // env/config-isolated, so these stay deterministic regardless of the
        // operator's config.toml).
        for cmd in [
            "cargo build --release",
            "cargo test --lib",
            "cargo nextest run",
            "npm run build",
            "docker build -t myapp .",
            // Git verbs that fire build/test hooks (pre-commit clippy, pre-push
            // preflight) must not be killed at the default ceiling (#854).
            "git commit --amend --no-edit",
            "git push -u origin HEAD",
            // Agents prefix with `cd /path && ...` — heavy detection must
            // look through it to avoid 120s timeout on builds.
            "cd /some/path && cargo test --lib",
            "cd /foo/bar && cargo build --release",
            "cd /workspace; npm ci",
            "cd rust && cargo test && echo ok",
        ] {
            let (bytes, _) = super::exec_limits(cmd);
            assert_eq!(bytes, super::HEAVY_MAX_BYTES, "heavy byte limit for {cmd}");
        }
    }

    #[test]
    fn normal_commands_get_default_byte_limits() {
        // Read-only git verbs stay on the default ceiling — only `commit`/`push`
        // (which fire the cargo-heavy hooks) are promoted.
        for cmd in ["echo hello", "git status", "git log --oneline -5"] {
            let (bytes, _) = super::exec_limits(cmd);
            assert_eq!(
                bytes,
                super::DEFAULT_MAX_BYTES,
                "default byte limit for {cmd}"
            );
        }
    }

    #[test]
    fn env_prefixed_commands_get_correct_heavy_classification() {
        for cmd in [
            "LEAN_CTX_DISABLED=1 cargo test --lib",
            "FOO=bar RUST_LOG=debug cargo test --lib",
            "LEAN_CTX_DISABLED=1 cargo build --release",
            "NODE_ENV=production npm run build",
            "cd /path && LEAN_CTX_DISABLED=1 cargo test --lib",
            "cd /path; FOO=bar npm run build",
            "cargo test --lib",
            "npm run build",
            "go test ./...",
            "cargo clippy --all-features -- -D warnings",
        ] {
            assert!(
                super::is_heavy_command(cmd),
                "expected heavy command: {cmd}"
            );
        }
    }

    #[test]
    fn ordinary_commands_remain_non_heavy_with_or_without_env_prefixes() {
        for cmd in [
            "FOO=bar ls -la",
            "LEAN_CTX_DISABLED=1 echo hello",
            "ls -la",
            "echo hello",
            "cat file.txt",
        ] {
            assert!(
                !super::is_heavy_command(cmd),
                "expected non-heavy command: {cmd}"
            );
        }
    }

    #[test]
    fn shell_timeout_resolves_heavy_normal_and_env_overrides() {
        // Serialize env mutation so this never races other env-reading tests.
        let _lock = crate::core::data_dir::test_env_lock();
        let saved_ms = std::env::var("LEAN_CTX_SHELL_TIMEOUT_MS").ok();
        let saved_secs = std::env::var("LEAN_CTX_SHELL_TIMEOUT_SECS").ok();
        let saved_heavy = std::env::var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS").ok();
        for v in [
            "LEAN_CTX_SHELL_TIMEOUT_MS",
            "LEAN_CTX_SHELL_TIMEOUT_SECS",
            "LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS",
        ] {
            crate::test_env::remove_var(v);
        }

        // Heavy builds/tests and hook-firing git verbs get the heavy ceiling;
        // read-only verbs stay on the default. Preserves the #854 promotion.
        assert_eq!(
            super::shell_timeout("cargo install --path ."),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("cargo nextest run"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("git commit -m 'wip'"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("git push origin main"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(super::shell_timeout("git status"), super::DEFAULT_TIMEOUT);
        assert_eq!(super::shell_timeout("ls -la"), super::DEFAULT_TIMEOUT);
        // `cd ... && heavy` must resolve to HEAVY so agents don't get killed at 120s.
        assert_eq!(
            super::shell_timeout("cd /some/project && cargo test --lib"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("cd /workspace && cargo build --release"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("cd /app; npm ci"),
            super::HEAVY_TIMEOUT
        );

        // Per-tier env overrides win over the built-in constants. (Non-round
        // second values keep the literals clippy-clean and unambiguous.)
        crate::test_env::set_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS", "90");
        assert_eq!(
            super::shell_timeout("cargo build"),
            std::time::Duration::from_secs(90)
        );
        crate::test_env::remove_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS");

        crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_SECS", "30");
        assert_eq!(
            super::shell_timeout("git status"),
            std::time::Duration::from_secs(30)
        );
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_SECS");

        // The universal millisecond override wins over everything.
        crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_MS", "5000");
        assert_eq!(
            super::shell_timeout("cargo build"),
            std::time::Duration::from_secs(5)
        );
        assert_eq!(
            super::shell_timeout("git status"),
            std::time::Duration::from_secs(5)
        );
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_MS");

        for (var, saved) in [
            ("LEAN_CTX_SHELL_TIMEOUT_MS", saved_ms),
            ("LEAN_CTX_SHELL_TIMEOUT_SECS", saved_secs),
            ("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS", saved_heavy),
        ] {
            if let Some(v) = saved {
                crate::test_env::set_var(var, v);
            }
        }
    }

    // Task runners (mise/just) wrap builds and test gates that routinely run
    // past the 2-minute default; killing them mid-run loses the whole job.
    // They get the heavy ceiling like the underlying build tools they invoke.
    #[test]
    fn task_runners_get_heavy_ceiling() {
        let _lock = crate::core::data_dir::test_env_lock();
        let saved_ms = std::env::var("LEAN_CTX_SHELL_TIMEOUT_MS").ok();
        let saved_heavy = std::env::var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS").ok();
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_MS");
        crate::test_env::remove_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS");

        assert_eq!(super::shell_timeout("mise gate"), super::HEAVY_TIMEOUT);
        assert_eq!(super::shell_timeout("mise run gate"), super::HEAVY_TIMEOUT);
        assert_eq!(super::shell_timeout("just build"), super::HEAVY_TIMEOUT);

        if let Some(v) = saved_ms {
            crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_MS", v);
        }
        if let Some(v) = saved_heavy {
            crate::test_env::set_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS", v);
        }
    }

    #[test]
    fn scripts_and_timeout_get_heavy_ceiling() {
        let _lock = crate::core::data_dir::test_env_lock();
        let saved_ms = std::env::var("LEAN_CTX_SHELL_TIMEOUT_MS").ok();
        let saved_heavy = std::env::var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS").ok();
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_MS");
        crate::test_env::remove_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS");

        assert_eq!(
            super::shell_timeout("python3 scripts/audit.py"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("python scripts/gate.py --root ."),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(super::shell_timeout("pytest tests/"), super::HEAVY_TIMEOUT);
        assert_eq!(
            super::shell_timeout("bash scripts/loc-gate.sh"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("sh scripts/run.sh"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("./scripts/deploy.sh"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("timeout 300 python3 audit.py"),
            super::HEAVY_TIMEOUT
        );

        assert_eq!(
            super::shell_timeout("cd /repo && python3 gate.py"),
            super::HEAVY_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout("cd /repo && timeout 600 make"),
            super::HEAVY_TIMEOUT
        );

        if let Some(v) = saved_ms {
            crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_MS", v);
        }
        if let Some(v) = saved_heavy {
            crate::test_env::set_var("LEAN_CTX_SHELL_HEAVY_TIMEOUT_SECS", v);
        }
    }

    // Per-call `timeout_ms` (ctx_shell tool arg): explicit caller intent beats
    // the built-in tiers in both directions, absurd values clamp to the 1h
    // ceiling, zero is ignored, and the operator's universal env pin stays top.
    #[test]
    fn per_call_timeout_override_resolves_and_clamps() {
        let _lock = crate::core::data_dir::test_env_lock();
        let saved_ms = std::env::var("LEAN_CTX_SHELL_TIMEOUT_MS").ok();
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_MS");

        assert_eq!(
            super::shell_timeout_with_override("git status", Some(300_000)),
            std::time::Duration::from_mins(5)
        );
        assert_eq!(
            super::shell_timeout_with_override("cargo build", Some(30_000)),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            super::shell_timeout_with_override("git status", Some(999_000_000)),
            std::time::Duration::from_millis(super::MAX_CALL_TIMEOUT_MS)
        );
        assert_eq!(
            super::shell_timeout_with_override("git status", Some(0)),
            super::DEFAULT_TIMEOUT
        );
        assert_eq!(
            super::shell_timeout_with_override("git status", None),
            super::DEFAULT_TIMEOUT
        );

        crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_MS", "5000");
        assert_eq!(
            super::shell_timeout_with_override("git status", Some(300_000)),
            std::time::Duration::from_secs(5)
        );
        crate::test_env::remove_var("LEAN_CTX_SHELL_TIMEOUT_MS");
        if let Some(v) = saved_ms {
            crate::test_env::set_var("LEAN_CTX_SHELL_TIMEOUT_MS", v);
        }
    }

    /// GH #2316: the agent-wrapper rebuild puts the real command in a brace
    /// group with a cwd-tracking tail. Loops and heavy commands inside it get
    /// the heavy ceiling; ordinary commands inside it stay on the default.
    #[test]
    fn interpreters_called_by_path_are_heavy() {
        for cmd in [
            ".venv/bin/python job.py",
            "/opt/homebrew/bin/python3.13 scripts/audit.py",
            "/usr/bin/python3 -m pytest",
            "cd /repo && .venv/bin/python -m pytest -q",
            "{ ./.venv/bin/python3.12 train.py\n} && pwd -P >| /tmp/claude-1-cwd",
            "RUST_LOG=debug /usr/local/bin/cargo test --lib",
        ] {
            assert!(super::is_heavy_command(cmd), "expected heavy: {cmd:?}");
        }
        for cmd in [
            "/bin/ls -la",
            "/usr/bin/git status",
            ".venv/bin/pythonista x",
        ] {
            assert!(!super::is_heavy_command(cmd), "expected default: {cmd:?}");
        }
        assert_eq!(super::program_by_name("python3.13 x.py"), "python3 x.py");
        assert_eq!(super::program_by_name("/a/b/node"), "node");
        assert_eq!(super::program_by_name("git status"), "git status");
    }

    #[test]
    fn wrapped_commands_classify_by_their_inner_command() {
        for cmd in [
            "{ while [ $SECONDS -lt 150 ]; do sleep 5; done; echo ok\n} && pwd -P >| /tmp/claude-1-cwd",
            "{ until curl -sf localhost:3000; do sleep 2; done\n} && pwd",
            "{ for f in *.log; do gzip $f; done\n} && pwd -P >| /tmp/claude-1-cwd",
            "{ cd /repo && cargo build --release\n} && pwd -P >| /tmp/claude-1-cwd",
            "{ cargo test --lib\n} && pwd",
            "cd /repo && while true; do sleep 1; done",
            "true; while :; do sleep 1; done",
            // Neither the first nor the last segment.
            "cd rust && cargo test && echo ok",
            "cd rust; RUST_LOG=debug cargo test; echo done",
            "cd rust && cargo test --lib 2>&1 | tail -20",
            "cd rust\ncargo build\necho ok",
            "cd web && npm ci || echo failed",
            "echo start && (cd rust && cargo test && echo ok) && echo end",
            "{ cd rust && cargo test && echo ok\n} && pwd -P >| /tmp/claude-1-cwd",
            "if cd rust; then cargo test; fi; echo ok",
        ] {
            assert!(super::is_heavy_command(cmd), "expected heavy: {cmd:?}");
        }
        for cmd in [
            "{ sleep 150; echo ok\n} && pwd -P >| /tmp/claude-1-cwd",
            "{ git status\n} && pwd",
            "echo while true",
            "grep -n 'for x in' src/lib.rs",
            // Quoted text and heredoc bodies are data, not segments.
            "echo 'a; cargo test; b' | wc -l",
            "cat <<'EOF' | wc -l\ncd rust\ncargo test\nEOF",
            "cd rust && git status && echo ok",
            "{ echo before\n} && pwd -P >| /tmp/claude-1-cwd",
        ] {
            assert!(!super::is_heavy_command(cmd), "expected default: {cmd:?}");
        }
    }
}
