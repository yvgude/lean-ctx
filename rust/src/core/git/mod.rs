//! Native git support: remote-repo reading (cached shallow clone) and a shadow
//! history of agent changes.
//!
//! * [`repo_url`] parses repository URLs into a [`repo_url::RepoRef`].
//! * [`clone`] maintains a bounded, SSRF-guarded local clone cache.
//! * [`shadow`] records agent edits in a git history kept *outside* the user's
//!   own `.git`.
//!
//! All git invocations go through [`run_git`], which never uses a shell, always
//! disables interactive credential prompts (so a private/auth-required remote
//! fails fast instead of hanging), and enforces a wall-clock timeout.
//!
//! Git started for reading the user's own repository (status, diff, log,
//! rev-parse, …) comes from [`read_only_command`] or [`command_for`]: it runs
//! with `GIT_OPTIONAL_LOCKS=0`, so a `git status` from lean-ctx never refreshes
//! and rewrites `.git/index` behind the user's back or races their own git
//! (`index.lock` exists). Git commands that write are left unchanged.

pub mod clone;
pub mod repo_url;
pub mod shadow;

use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Git's switch for optional locks (`git status` refreshing the index).
pub const OPTIONAL_LOCKS_ENV: &str = "GIT_OPTIONAL_LOCKS";

/// Tell this git child not to take optional locks.
pub fn skip_optional_locks(command: &mut Command) -> &mut Command {
    command.env(OPTIONAL_LOCKS_ENV, "0")
}

/// `git` for a call that only reads the repository.
#[must_use]
pub fn read_only_command() -> Command {
    let mut command = Command::new("git");
    skip_optional_locks(&mut command);
    command
}

/// `git` for `args`, without optional locks when [`is_read_only`] says the
/// invocation only reads. For helpers that run caller-chosen arguments.
#[must_use]
pub fn command_for<S: AsRef<OsStr>>(args: &[S]) -> Command {
    let mut command = Command::new("git");
    if is_read_only(args) {
        skip_optional_locks(&mut command);
    }
    command
}

/// Whether a git invocation (arguments after `git`, global options such as
/// `-C dir` or `-c key=value` included) only reads the repository. Unknown
/// subcommands count as writing, so they keep git's default locking.
#[must_use]
pub fn is_read_only<S: AsRef<OsStr>>(args: &[S]) -> bool {
    let mut words = args.iter().map(|arg| arg.as_ref().to_str());
    let subcommand = loop {
        match words.next() {
            None | Some(None) => return false,
            Some(Some("--version" | "--help")) => return true,
            Some(Some(
                "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env",
            )) => {
                words.next();
            }
            Some(Some(option)) if option.starts_with('-') => {}
            Some(Some(word)) => break word,
        }
    };
    let rest: Vec<&str> = words.flatten().collect();
    match subcommand {
        "status" | "diff" | "log" | "show" | "rev-parse" | "rev-list" | "ls-files" | "ls-tree"
        | "ls-remote" | "cat-file" | "for-each-ref" | "describe" | "blame" | "annotate"
        | "shortlog" | "grep" | "merge-base" | "name-rev" | "show-ref" | "diff-tree"
        | "diff-index" | "diff-files" | "check-ignore" | "check-attr" | "var" | "version"
        | "whatchanged" | "cherry" | "count-objects" | "range-diff" => true,
        "remote" => matches!(rest.first(), None | Some(&("-v" | "--verbose" | "get-url"))),
        "config" => rest.iter().any(|arg| {
            matches!(
                *arg,
                "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "--list" | "-l"
            )
        }),
        "interpret-trailers" => !rest.contains(&"--in-place"),
        _ => false,
    }
}

/// Result of a single `git` invocation.
#[derive(Debug, Clone)]
pub struct GitOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

impl GitOutput {
    /// Stdout if the command succeeded, else an error carrying trimmed stderr.
    pub fn ok_stdout(self) -> Result<String, String> {
        if self.success {
            Ok(self.stdout)
        } else {
            let msg = self.stderr.trim();
            Err(if msg.is_empty() {
                "git command failed".to_string()
            } else {
                msg.to_string()
            })
        }
    }
}

/// `true` if a `git` binary is callable.
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run `git <args>` in `cwd` with extra env vars and a wall-clock `timeout`.
///
/// No shell is involved (args are passed directly). Interactive credential
/// prompts are disabled so an auth-required remote errors immediately rather
/// than blocking. stdout/stderr are drained on dedicated threads to avoid
/// pipe-buffer deadlock on chatty commands (e.g. `clone` progress).
pub fn run_git(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    env: &[(&str, &str)],
) -> Result<GitOutput, String> {
    let mut cmd = command_for(args);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Fail fast instead of prompting for credentials / hanging.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "");
    for (k, v) in env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start git (is it installed?): {e}"))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || drain(out_pipe.as_mut()));
    let err_handle = std::thread::spawn(move || drain(err_pipe.as_mut()));

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("git timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(format!("git wait failed: {e}")),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(GitOutput {
        stdout,
        stderr,
        success: status.success(),
    })
}

fn drain(pipe: Option<&mut impl Read>) -> String {
    let mut buf = String::new();
    if let Some(p) = pipe {
        let _ = p.read_to_string(&mut buf);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These tests check what `run_git` reports, not how fast git is. A loaded
    /// Windows runner has taken more than 5 s for a plain `rev-parse`.
    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    #[test]
    fn git_version_runs() {
        if !git_available() {
            return; // CI without git — nothing to assert
        }
        let out =
            run_git(&["--version"], Path::new("."), TEST_TIMEOUT, &[]).expect("git --version");
        assert!(out.success);
        assert!(out.stdout.to_lowercase().contains("git version"));
    }

    #[test]
    fn failed_command_surfaces_stderr() {
        if !git_available() {
            return;
        }
        let out = run_git(
            &["rev-parse", "--verify", "definitely-not-a-ref"],
            Path::new("."),
            TEST_TIMEOUT,
            &[],
        )
        .expect("git should run");
        assert!(!out.success);
        assert!(out.ok_stdout().is_err());
    }

    fn optional_locks(command: &Command) -> Option<&OsStr> {
        command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new(OPTIONAL_LOCKS_ENV))
            .and_then(|(_, value)| value)
    }

    #[test]
    fn read_only_invocations_are_recognised_through_global_options() {
        for args in [
            &["status", "--porcelain"][..],
            &["-C", "/repo", "diff", "--name-only"],
            &["-c", "core.quotePath=false", "log", "--oneline"],
            &["--no-pager", "rev-parse", "--show-toplevel"],
            &["remote", "get-url", "origin"],
            &["config", "--get-regexp", "^remote"],
            &["ls-files", "-z"],
            &["cat-file", "--batch"],
            &["--version"],
        ] {
            assert!(is_read_only(args), "{args:?}");
        }
        for args in [
            &["commit", "-m", "x"][..],
            &["-C", "/repo", "add", "."],
            &["-c", "user.name=t", "checkout", "main"],
            &["remote", "add", "origin", "url"],
            &["config", "user.name", "t"],
            &["interpret-trailers", "--in-place", "msg"],
            &["push"],
            &["fetch"],
            &["-C", "/status"],
            &[],
        ] {
            assert!(!is_read_only(args), "{args:?}");
        }
    }

    #[test]
    fn read_only_commands_skip_optional_locks_and_writes_keep_them() {
        assert_eq!(optional_locks(&read_only_command()), Some(OsStr::new("0")));
        assert_eq!(
            optional_locks(&command_for(&["-C", "/repo", "status"])),
            Some(OsStr::new("0"))
        );
        assert_eq!(optional_locks(&command_for(&["commit", "-m", "x"])), None);
    }

    /// `git status` without the switch rewrites a stale index in the user's
    /// repository; through [`read_only_command`] the index stays untouched.
    #[test]
    fn read_only_status_leaves_a_stale_index_untouched() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("repo dir");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "init"]);
        // Same content, new mtime: the index entry is stale but clean.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(120))
            .unwrap();
        let index = dir.path().join(".git").join("index");
        let before = std::fs::read(&index).unwrap();
        let status = read_only_command()
            .args(["status", "--porcelain"])
            .current_dir(dir.path())
            .output()
            .expect("git status");
        assert!(status.status.success());
        assert_eq!(
            std::fs::read(&index).unwrap(),
            before,
            "read-only status rewrote .git/index"
        );
        // Control: plain git status does refresh it, so the check above bites.
        git(&["status", "--porcelain"]);
        assert_ne!(std::fs::read(&index).unwrap(), before);
    }
}
