// SPDX-License-Identifier: Apache-2.0
//! gh-2329: `for d in r; do cd /tmp/x/r && git fetch -q origin rollup; done`
//! was refused as a change to lean-ctx's state, although the same `cd` and
//! fetch run outside the loop and `git -C /tmp/x/r fetch` runs inside it. A
//! literal absolute `cd` that opens a `for` body lands in the same directory
//! on every pass, so it is followed like one outside the loop. Where the run
//! directory really is unknown (`cd /tmp/x/$d` in a loop), the refusal names
//! that as the reason instead of claiming `git fetch` changes the state, and
//! the git rule no longer contradicts itself.

use std::path::PathBuf;

const ALLOWLIST: &str = "ls,cat,echo,git,cd,true";

fn gate_in(run: PathBuf, cmd: &str, allowlist: &str) -> Result<(), String> {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let _list = lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", allowlist);
    let _mode = lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_SECURITY", "enforce");
    let _inline = lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS", "false");
    super::with_run_cwd(Some(run), || super::enforce_shell_allowlist(cmd))
        .map_err(|err| err.to_string())
}

fn home() -> PathBuf {
    lean_ctx::core::config::shell_policy::real_user_home().expect("home")
}

/// The home directory (an ancestor of the state) and a project below it.
fn runs() -> [PathBuf; 2] {
    [home(), home().join("proj").join("a")]
}

fn project() -> PathBuf {
    home().join("proj").join("a")
}

fn blocked_in(run: &PathBuf, cmds: &[&str]) {
    let mut passed = Vec::new();
    for cmd in cmds {
        for list in ["", ALLOWLIST] {
            if gate_in(run.clone(), cmd, list).is_ok() {
                passed.push(format!(
                    "[run {run:?}, allowlist {:?}] {cmd:?}",
                    !list.is_empty()
                ));
            }
        }
    }
    assert!(passed.is_empty(), "must be blocked:\n{}", passed.join("\n"));
}

fn blocked(cmds: &[&str]) {
    for run in runs() {
        blocked_in(&run, cmds);
    }
}

fn passes(cmds: &[&str]) {
    let mut refused = Vec::new();
    for run in runs() {
        for cmd in cmds {
            for list in ["", ALLOWLIST] {
                if let Err(err) = gate_in(run.clone(), cmd, list) {
                    refused.push(format!(
                        "[run {run:?}, allowlist {:?}] {cmd:?}\n  {err}",
                        !list.is_empty()
                    ));
                }
            }
        }
    }
    assert!(refused.is_empty(), "should pass:\n{}", refused.join("\n"));
}

/// Rows 1–3 of the issue's table, and the same literal `cd` with `;`.
#[test]
fn gh2329_literal_cd_in_a_loop_resolves_like_outside() {
    passes(&[
        "cd /tmp/x/r && git fetch -q origin rollup",
        "for d in r; do git -C /tmp/x/r fetch -q origin rollup; done",
        "for d in r; do cd /tmp/x/r && git fetch -q origin rollup; done",
        "for d in r s; do cd /tmp/x/r; git fetch -q origin rollup; done",
        "for d in r; do cd /tmp/x/r && git fetch -q origin rollup && git status; done",
    ]);
}

/// Row 4: a `cd` whose target expands in a loop leaves the run directory
/// unknown, and git there may only read.
#[test]
fn gh2329_expanded_cd_in_a_loop_stays_blocked() {
    blocked(&[
        "for d in r; do cd /tmp/x/$d && git fetch -q origin rollup; done",
        "for d in r; do cd \"/tmp/x/$d\" && git fetch -q origin rollup; done",
        "for d in r; do cd /tmp/x/`echo r` && git fetch -q origin rollup; done",
        "for d in r; do cd /tmp/x/* && git fetch -q origin rollup; done",
    ]);
}

/// A literal `cd` into lean-ctx's state, or above it, inside a loop is
/// followed there and stays refused.
#[test]
fn gh2329_literal_cd_into_the_state_in_a_loop_stays_blocked() {
    let state = format!("{}/.config/lean-ctx", home().display());
    let fetch = format!("for d in r; do cd {state} && git fetch -q origin rollup; done");
    let commit = format!("for d in r; do cd {state} && git commit -m x; done");
    blocked(&[
        "for d in r; do cd ~/.config/lean-ctx && git fetch -q origin rollup; done",
        "for d in r; do cd ~/.config/lean-ctx && git commit -m x; done",
        "for d in r; do cd ~/.config/lean-ctx; git fetch; done",
        "for d in r; do cd ~/.config/lean-ctx && rm -rf ./keys; done",
        &fetch,
        &commit,
    ]);
    // Above the state: git may only read and write its git directory.
    blocked(&[
        "for d in r; do cd ~ && git checkout .; done",
        "for d in r; do cd ~; git reset --hard; done",
    ]);
}

/// Every `cd` in a loop whose landing place depends on earlier passes, or
/// that runs after commands of the same body, keeps the run directory
/// unknown; a command after the loop may be in either directory.
#[test]
fn gh2329_unsound_loop_cds_stay_unknown() {
    blocked_in(
        &project(),
        &[
            // A later pass runs the body's first command in `~`.
            "for i in 1 2; do git checkout .; cd ~; done",
            "for i in 1 2; do true; cd ~ && git checkout .; done",
            // A relative `cd` moves further on each pass.
            "for i in 1 2 3; do cd ..; done; git checkout .",
            "for i in 1 2; do cd ~/.config; cd lean-ctx; git checkout .; done",
            "for i in 1 2; do cd ..; git checkout .; done",
            // The condition of a `while`/`until` runs again after the body.
            "while git checkout .; do cd ~; done",
            "until git checkout .; do cd ~; done",
            // An outer body's earlier command runs after an inner `cd`.
            "for a in 1 2; do git checkout .; for b in 1; do cd ~; done; done",
            // A C-style loop re-evaluates its expressions on every pass.
            "for ((i=0; i<2; i++)); do cd ~; done; git checkout .",
            // After the loop the shell may be in either directory.
            "for d in r; do cd ~; done; git checkout .",
            "for d in r; do cd ~ && true; done && git checkout .",
            // A function body runs wherever it is called.
            "f() { cd ~; }; git status; f; git checkout .",
            "function f { cd ~; }; f; git checkout .",
        ],
    );
}

/// The refusal for an unknown run directory names it as the reason, keeps
/// the blocked prefix, and is a deterministic function of the command.
#[test]
fn gh2329_unknown_run_directory_is_named_as_the_reason() {
    let cmd = "for d in r; do cd /tmp/x/$d && git fetch -q origin rollup; done";
    let err = gate_in(home(), cmd, ALLOWLIST).expect_err("blocked");
    assert!(err.starts_with("[BLOCKED — DO NOT RETRY]"), "{err}");
    assert!(err.contains("`git fetch`"), "{err}");
    assert!(err.contains("run directory"), "{err}");
    assert!(err.contains("unknown"), "{err}");
    assert!(err.contains("in a loop or function body"), "{err}");
    assert!(err.contains("git -C"), "{err}");
    assert!(err.contains("`lean-ctx allow` cannot lift it"), "{err}");
    assert!(!err.contains("changes lean-ctx's own state"), "{err}");
    assert!(!err.contains("inside lean-ctx's state)"), "{err}");
    let again = gate_in(home(), cmd, ALLOWLIST).expect_err("blocked");
    assert_eq!(err, again);
}

/// GH #2354: a write refused only because a value is unknown names that value
/// and the way out. A write that names the state keeps the state as reason,
/// also when an unknown value stands beside it.
#[test]
fn gh2354_unknown_value_is_named_as_the_reason() {
    let cmd = "git -C /tmp/x/repo archive $(echo HEAD) | tar -tf -";
    let err = gate_in(home(), cmd, ALLOWLIST).expect_err("blocked");
    assert!(err.starts_with("[BLOCKED — DO NOT RETRY]"), "{err}");
    assert!(err.contains("depends on a value set at run time"), "{err}");
    assert!(err.contains("write it literally"), "{err}");
    assert!(err.contains("`lean-ctx allow` cannot lift it"), "{err}");
    assert!(!err.contains("changes lean-ctx's own state"), "{err}");

    // Nor is an unknown directory beside the unknown value a state change.
    let cmd = "cd $D && git archive HEAD > $(mktemp)";
    let err = gate_in(home(), cmd, ALLOWLIST).expect_err("blocked");
    assert!(!err.contains("changes lean-ctx's own state"), "{err}");

    // With `/`: a POSIX shell (Git Bash on Windows) reads `\` as an escape.
    let state = home().join(".local/share/lean-ctx");
    let state = state.to_string_lossy().replace('\\', "/");
    // `touch`, not `rm`: on Windows `rm` is a PowerShell alias, refused as such
    // before the state is looked at.
    let cmd = format!("touch {state}/x $(echo x)");
    let err = gate_in(home(), &cmd, ALLOWLIST).expect_err("blocked");
    assert!(err.contains("changes lean-ctx's own state"), "{err}");
}

/// The git rule states consistently which repositories may only read and
/// which may also fetch and commit.
#[test]
fn gh2329_git_rule_reads_consistently() {
    let err = gate_in(home(), "cd ~ && git checkout .", ALLOWLIST).expect_err("blocked");
    assert!(err.contains("Rule: git in a repository"), "{err}");
    assert!(
        err.contains("in a repository above it, `fetch`, `commit`"),
        "{err}"
    );
    assert!(!err.contains("at or above lean-ctx's state"), "{err}");
    assert!(!err.contains("may only read; above it,"), "{err}");
}
