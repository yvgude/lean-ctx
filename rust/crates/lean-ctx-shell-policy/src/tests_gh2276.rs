// SPDX-License-Identifier: Apache-2.0
//! gh-2276: ordinary git on a user repository (`git -C /path fetch origin`,
//! `cd /path && git fetch origin`) was refused as a write into lean-ctx's
//! state whenever the run directory sat at or above the state directories,
//! even with an absolute `-C`; the refusal read "git /path/(run directory)"
//! and did not say that `lean-ctx allow` cannot lift it. Git that reaches
//! into the state (GHSA-fv44-pm58-9c8p, GHSA-cfmv-qg29-3rvp) stays refused.

use std::path::{Path, PathBuf};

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

/// The run directories the issue reports: the home directory (an ancestor
/// of the state) and a project below it.
fn runs() -> [PathBuf; 2] {
    [home(), home().join("proj").join("a")]
}

fn blocked(cmds: &[&str]) {
    let mut passed = Vec::new();
    for run in runs() {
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
    }
    assert!(passed.is_empty(), "must be blocked:\n{}", passed.join("\n"));
}

fn passes_in(run: &Path, cmds: &[&str]) {
    let mut refused = Vec::new();
    for cmd in cmds {
        for list in ["", ALLOWLIST] {
            if let Err(err) = gate_in(run.to_path_buf(), cmd, list) {
                refused.push(format!(
                    "[run {run:?}, allowlist {:?}] {cmd:?}\n  {err}",
                    !list.is_empty()
                ));
            }
        }
    }
    assert!(refused.is_empty(), "should pass:\n{}", refused.join("\n"));
}

#[test]
fn gh2276_git_on_a_user_repository_runs() {
    for run in runs() {
        passes_in(
            &run,
            &[
                "git -C /tmp/lcx-r fetch origin",
                "git -C /tmp/lcx-r worktree add /tmp/lcx-w",
                "git -C /tmp/lcx-r commit -m x",
                "git -C /tmp/lcx-r push origin main",
                "git -C ~/proj fetch origin",
                "git -C ~/proj push origin main",
                "git -C ~/proj commit -m 'touch ~/.config/lean-ctx/x'",
                "cd /tmp/lcx-r && git fetch origin",
                "cd /tmp/lcx-r && git worktree add ../lcx-w",
                "cd /tmp/lcx-r && git commit -m x",
                "cd ~/proj && git push origin main",
                "git -C ~ fetch origin",
                "git -C ~ status",
                "git fetch origin",
                "git -C $REPO fetch origin",
            ],
        );
    }
}

#[test]
fn gh2276_git_into_the_state_stays_blocked() {
    blocked(&[
        "git -C ~ checkout .",
        "git -C ~ reset --hard",
        "git -C ~ pull",
        "git -C ~/.config/lean-ctx fetch",
        "git -C ~/.config/lean-ctx commit -m x",
        "git -C ~/.config/lean-ctx checkout .",
        "git -C ~/.config lean-ctx",
        "git -C ~/.config checkout .",
        "git --git-dir=$HOME/.config/lean-ctx/g fetch",
        "git -C /tmp/lcx-r --work-tree=$HOME/.config/lean-ctx checkout .",
        "git -C /tmp/lcx-r --work-tree=${HOME}/.config/lean-ctx checkout .",
        "git -C /tmp/lcx-r --work-tree=$W checkout .",
        "git -C $REPO checkout .",
        "git -C /tmp/lcx-r worktree add ~/.config/lean-ctx/w",
        "git -C ~ worktree add .config/lean-ctx/w",
        "git clone /tmp/lcx-r ~/.config/lean-ctx/y",
        "git clone /tmp/lcx-r file://$HOME/.config/lean-ctx/y",
        "git -C ~ --namespace x fetch",
        "git -C ~ -c core.hooksPath=/tmp/h commit -m x",
        "git -C ~ fetch --upload-pack=/tmp/x",
        "git -C ~ push --receive-pack=/tmp/x",
        "cd ~/.config/lean-ctx && git fetch",
        "cd ~/.config/lean-ctx && git commit -m x",
        "cd ~ && git checkout .",
        "cd /tmp/lcx-r; cd ~; git checkout .",
    ]);
}

/// The refusal names the built-in rule and the repository it judged, and
/// says the allowlist cannot lift it; no "(run directory)" is joined onto a
/// path.
#[test]
fn gh2276_refusal_names_the_rule() {
    let err = gate_in(home(), "cd ~ && git checkout .", ALLOWLIST).expect_err("blocked");
    assert!(err.contains("Rule: git in a repository"), "{err}");
    assert!(err.contains("`lean-ctx allow` cannot lift it"), "{err}");
    assert!(err.contains("run directory"), "{err}");
    assert!(!err.contains("/(run directory)"), "{err}");
    let err = gate_in(home(), "git -C ~/.config/lean-ctx fetch", ALLOWLIST).expect_err("blocked");
    assert!(err.contains("inside lean-ctx's state"), "{err}");
    assert!(err.contains("cannot lift it"), "{err}");
}
