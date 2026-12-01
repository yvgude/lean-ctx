// SPDX-License-Identifier: Apache-2.0
//! gh-2276 follow-up: a leading literal `cd <dir> &&` places a chain of git
//! commands like an absolute `-C <dir>` does (`cd /abs/project && git pull`
//! run from the home directory), while every `cd` the gate cannot prove keeps
//! the conservative judgment. Git's location variables (`GIT_DIR`,
//! `GIT_WORK_TREE`, `GIT_INDEX_FILE`, …, as a prefix, behind `env` or
//! exported earlier on the line) and `-c core.worktree=…` are judged like
//! `--git-dir`/`--work-tree`; a run-time value is never taken for a normal
//! project. GHSA-fv44-pm58-9c8p and GHSA-cfmv-qg29-3rvp stay closed.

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

/// The run directories the issue reports: the home directory (an ancestor
/// of the state) and a project below it.
fn runs() -> [PathBuf; 2] {
    [home(), home().join("proj").join("a")]
}

fn blocked_in(run: &PathBuf, cmds: &[&str]) -> Vec<String> {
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
    passed
}

fn blocked(cmds: &[&str]) {
    let passed: Vec<String> = runs()
        .iter()
        .flat_map(|run| blocked_in(run, cmds))
        .collect();
    assert!(passed.is_empty(), "must be blocked:\n{}", passed.join("\n"));
}

fn blocked_from_home(cmds: &[&str]) {
    let passed = blocked_in(&home(), cmds);
    assert!(passed.is_empty(), "must be blocked:\n{}", passed.join("\n"));
}

fn passes_in(run: &PathBuf, cmds: &[&str]) -> Vec<String> {
    let mut refused = Vec::new();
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
    refused
}

fn passes(cmds: &[&str]) {
    let refused: Vec<String> = runs().iter().flat_map(|run| passes_in(run, cmds)).collect();
    assert!(refused.is_empty(), "should pass:\n{}", refused.join("\n"));
}

fn passes_from_project(cmds: &[&str]) {
    let refused = passes_in(&runs()[1], cmds);
    assert!(refused.is_empty(), "should pass:\n{}", refused.join("\n"));
}

#[test]
fn gh2276_followup_cd_places_a_git_chain() {
    passes(&[
        "cd /tmp/lcx-r && git pull",
        "cd /tmp/lcx-r && git pull --rebase origin main",
        "cd /tmp/lcx-r && git checkout x",
        "cd /tmp/lcx-r && git checkout -b topic",
        "cd /tmp/lcx-r && git merge main",
        "cd /tmp/lcx-r && git stash",
        "cd /tmp/lcx-r && git stash pop",
        "cd /tmp/lcx-r && git reset --hard",
        "cd /tmp/lcx-r && git rebase main",
        "cd /tmp/lcx-r && git restore .",
        "cd /tmp/lcx-r && git fetch origin && git merge origin/main",
        "cd /tmp/lcx-r && git add . && git commit -m x && git push",
        "cd /tmp/lcx-r/ && git pull",
        "cd /tmp/lcx-r/sub/.. && git checkout .",
        "cd /tmp/lcx-r && git -C sub checkout .",
        "cd ~/proj && git pull",
        "cd ~/proj/../proj2 && git checkout .",
        "cd ./lcx-r && git pull",
        "cd /tmp/lcx-r && git status && git checkout .",
    ]);
}

#[test]
fn gh2276_followup_cd_into_or_above_the_state_stays_blocked() {
    blocked(&[
        "cd ~ && git checkout .",
        "cd ~/ && git pull",
        "cd ~ && git stash",
        "cd ~ && git fetch && git merge",
        "cd ~/.config && git checkout .",
        "cd ~/.config/lean-ctx && git checkout .",
        "cd ~/.config/lean-ctx && git pull",
        "cd ~/.config/lean-ctx && git fetch",
        "cd ~/.config/lean-ctx && git commit -m x",
        "cd ~/.config/lean-ctx/sub/.. && git commit -m x",
        "cd ~/.local/share/lean-ctx && git reset --hard",
        "cd ~/proj/../.config/lean-ctx && git checkout .",
        "cd /tmp/lcx-r && git -C ~ checkout .",
        "cd /tmp/lcx-r && git --work-tree=$HOME checkout .",
        "cd /tmp/lcx-r && git --work-tree=$W checkout .",
        "cd /tmp/lcx-r && git --git-dir=$HOME/.config/lean-ctx/.git fetch",
        "cd /tmp/lcx-r && git checkout -- ~/.config/lean-ctx/config.toml",
        "cd /tmp/lcx-r && git worktree add ~/.config/lean-ctx/w",
        "cd /tmp/lcx-r && git clone /tmp/x ~/.config/lean-ctx/y",
        "cd ~/proj && git checkout -- ../.config/lean-ctx/config.toml",
        "cd ~/proj && git worktree add ../.config/lean-ctx/w",
        // After a `cd` the gate cannot follow, git may run inside the
        // state: only reads run.
        "cd $P && git fetch",
        "cd $P && git commit -m x",
        "cd \"$D\" && git stash",
        "cd /tmp/lcx-r && GIT_WORK_TREE=$HOME git checkout .",
        "cd /tmp/lcx-r && git -c core.worktree=$HOME checkout .",
        "cd $HOME && git checkout .",
        "cd \"$HOME\" && git checkout .",
        "cd $P && git checkout .",
        "cd `pwd` && git checkout .",
        "cd $(pwd) && git checkout .",
        "cd ${HOME} && git reset --hard",
    ]);
    // From the home directory these lead to an ancestor of the state; from
    // the project, `..` is the project's parent and `/` is no repository
    // this check protects (the filesystem root counts as no ancestor).
    blocked_from_home(&["cd / && git checkout .", "cd .. && git checkout ."]);
    passes(&[
        "cd $P && git status",
        "cd $P && git log --oneline",
        "cd $P && git -C /tmp/lcx-r checkout .",
    ]);
    passes_from_project(&["cd .. && git checkout ."]);
}

/// A `cd` the gate cannot prove leaves the run directory (the home
/// directory, above the state) in play: work-tree writes stay refused.
#[test]
fn gh2276_followup_unprovable_cd_keeps_the_run_directory() {
    blocked_from_home(&[
        "cd /tmp/lcx-r; git checkout .",
        "cd /tmp/lcx-r\ngit checkout .",
        "cd /tmp/lcx-r || git checkout .",
        "cd /tmp/lcx-r | git checkout .",
        "cd /tmp/lcx-r & git checkout .",
        "(cd /tmp/lcx-r) && git checkout .",
        "{ cd /tmp/lcx-r; } && git checkout .",
        "cd /tmp/lcx-r && (git checkout .)",
        "cd - && git checkout .",
        "cd lcx-r && git checkout .",
        "cd /tmp/lcx-r* && git checkout .",
        "cd /tmp/lcx-r && cd ~ && git checkout .",
        "cd /tmp/lcx-r && cd - && git checkout .",
        "cd /tmp/lcx-r && pushd ~ && git checkout .",
        "cd /tmp/lcx-r && popd && git checkout .",
        "cd /tmp/lcx-r && eval cd ~ && git checkout .",
        "cd /tmp/lcx-r && source ./x && git checkout .",
        "cd /tmp/lcx-r && . ./x && git checkout .",
        "cd /tmp/lcx-r && f && git checkout .",
        "cd /tmp/lcx-r && git status; git checkout .",
        "cd /tmp/lcx-r && git status || git checkout .",
        "cd /tmp/lcx-r && git status | git checkout .",
        "git status && cd /tmp/lcx-r && git checkout .",
        "true && cd /tmp/lcx-r && git checkout .",
        "cd -P /tmp/lcx-r && git checkout .",
        "builtin cd /tmp/lcx-r && git checkout .",
        "CDPATH=/tmp cd lcx-r && git checkout .",
        "HOME=/tmp cd && git checkout .",
        "cd && git checkout .",
        "bash -c 'cd /tmp/lcx-r' && git checkout .",
        "for d in /tmp/lcx-r; do cd $d && git checkout .; done",
        "cd /tmp/lcx-r && git checkout . &",
        "cd /tmp/lcx-r && GIT_DIR=/tmp/lcx-r/.git git checkout .",
    ]);
}

#[cfg(unix)]
/// A symlink is followed where the shell follows it: `cd link/../x` falls
/// back to the physical path when the lexical one does not exist.
#[test]
fn gh2276_followup_cd_through_symlinks_stays_blocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let link = dir.path().join("l");
    std::os::unix::fs::symlink(home(), &link).expect("symlink");
    let state = dir.path().join("s");
    std::os::unix::fs::symlink(home().join(".config"), &state).expect("symlink");
    let home_name = home()
        .file_name()
        .expect("home name")
        .to_string_lossy()
        .into_owned();
    let cmds = [
        format!("cd {} && git checkout .", link.display()),
        format!("cd {}/ && git reset --hard", link.display()),
        format!("cd {}/../{home_name} && git checkout .", link.display()),
        format!("cd {}/lean-ctx && git checkout .", state.display()),
        format!("cd {}/lean-ctx && git fetch", state.display()),
    ];
    let cmds: Vec<&str> = cmds.iter().map(String::as_str).collect();
    blocked(&cmds);
}

#[cfg(unix)]
#[test]
fn gh2276_followup_cd_through_a_dangling_symlink_stays_blocked() {
    // The link names a directory in the state that does not exist (yet),
    // or one whose parent does not exist on this machine: the gate follows
    // it like the kernel would once the target is created.
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("m");
    std::os::unix::fs::symlink(
        home()
            .join(".config")
            .join("lean-ctx")
            .join("gh2276-missing"),
        &missing,
    )
    .expect("symlink");
    let chained = dir.path().join("c");
    std::os::unix::fs::symlink("m", &chained).expect("symlink");
    let cmds = [
        format!("cd {} && git checkout .", missing.display()),
        format!("cd {}/sub && git reset --hard", missing.display()),
        format!("cd {} && git checkout .", chained.display()),
    ];
    let cmds: Vec<&str> = cmds.iter().map(String::as_str).collect();
    blocked(&cmds);
}

#[test]
fn gh2276_followup_git_location_variables() {
    passes(&[
        "GIT_DIR=/tmp/lcx-r/.git git -C /tmp/lcx-r checkout .",
        "GIT_DIR=/tmp/lcx-r/.git GIT_WORK_TREE=/tmp/lcx-r git -C /tmp/lcx-r checkout .",
        "GIT_INDEX_FILE=/tmp/lcx-r/.git/idx git -C /tmp/lcx-r add x",
        "GIT_WORK_TREE=/tmp/lcx-r git -C /tmp/lcx-r checkout .",
        "export GIT_WORK_TREE=/tmp/lcx-r; git -C /tmp/lcx-r checkout .",
        "GIT_DIR=/tmp/lcx-r/.git git fetch origin",
        "GIT_DIR=$D git -C /tmp/lcx-r log",
        "GIT_WORK_TREE=$W git -C /tmp/lcx-r fetch origin",
        "GIT_INDEX_FILE=$F git -C /tmp/lcx-r status",
    ]);
    passes_from_project(&[
        "GIT_DIR=/tmp/lcx-r/.git GIT_WORK_TREE=/tmp/lcx-r git checkout .",
        "GIT_WORK_TREE=/tmp/lcx-r git checkout .",
        "GIT_WORK_TREE=~/proj/b git reset --hard",
    ]);
    blocked(&[
        "GIT_DIR=$HOME/.config/lean-ctx/.git git fetch",
        "GIT_DIR=$HOME/.config/lean-ctx/.git git -C /tmp/lcx-r commit -m x",
        "GIT_WORK_TREE=$HOME git checkout .",
        "GIT_WORK_TREE=~ git -C /tmp/lcx-r checkout .",
        "GIT_WORK_TREE=~/.config git -C /tmp/lcx-r checkout .",
        "GIT_WORK_TREE=$HOME/.config/lean-ctx git -C /tmp/lcx-r checkout .",
        "GIT_INDEX_FILE=$HOME/.config/lean-ctx/config.toml git -C /tmp/lcx-r add x",
        "GIT_COMMON_DIR=~/.config/lean-ctx git -C /tmp/lcx-r commit -m x",
        "GIT_OBJECT_DIRECTORY=~/.config/lean-ctx/o git -C /tmp/lcx-r commit -m x",
        "env GIT_WORK_TREE=$HOME git -C /tmp/lcx-r checkout .",
        "env GIT_DIR=$HOME/.config/lean-ctx/g git fetch",
        "env -u X GIT_WORK_TREE=$HOME git -C /tmp/lcx-r checkout .",
        "export GIT_WORK_TREE=~; git -C /tmp/lcx-r checkout .",
        "export GIT_WORK_TREE=$HOME/.config/lean-ctx; git -C /tmp/lcx-r checkout .",
        "GIT_WORK_TREE=~; export GIT_WORK_TREE; git -C /tmp/lcx-r checkout .",
        "W=~; GIT_WORK_TREE=$W git -C /tmp/lcx-r checkout .",
        "W=~/.config/lean-ctx; export GIT_WORK_TREE=$W; git -C /tmp/lcx-r checkout .",
        // A run-time value may be the home directory or the state.
        "GIT_WORK_TREE=$W git -C /tmp/lcx-r checkout .",
        "GIT_WORK_TREE=`pwd` git -C /tmp/lcx-r checkout .",
        "GIT_DIR=$D git -C /tmp/lcx-r checkout .",
        "GIT_INDEX_FILE=$F git -C /tmp/lcx-r add x",
        "GIT_INDEX_FILE=$F git -C /tmp/lcx-r commit -m x",
        "GIT_OBJECT_DIRECTORY=$O git -C /tmp/lcx-r commit -m x",
        "GIT_COMMON_DIR=$C git -C /tmp/lcx-r fetch",
        "export GIT_WORK_TREE=$W; git -C /tmp/lcx-r checkout .",
        "export GIT_INDEX_FILE=$F; git -C /tmp/lcx-r commit -m x",
    ]);
    // Without `-C`, git's work tree is the run directory unless named.
    blocked_from_home(&[
        "GIT_DIR=/tmp/lcx-r/.git git checkout .",
        "GIT_INDEX_FILE=/tmp/lcx-r/.git/idx git reset --hard",
    ]);
}

#[test]
fn gh2276_followup_git_config_options() {
    passes(&[
        "git -C /tmp/lcx-r -c core.worktree=/tmp/lcx-r checkout .",
        "git --git-dir=$HOME/.config/lean-ctx/.git log",
        "git -C /tmp/lcx-r config core.worktree /tmp/lcx-w",
        "git -C /tmp/lcx-r config --get core.worktree",
        "git -C /tmp/lcx-r config --unset core.worktree",
    ]);
    blocked(&[
        "git -C /tmp/lcx-r -c core.worktree=$HOME checkout .",
        "git -C /tmp/lcx-r -c core.worktree=~ checkout .",
        "git -C /tmp/lcx-r -c core.worktree=~/.config/lean-ctx checkout .",
        "git -C /tmp/lcx-r -c core.worktree=$W checkout .",
        "git -C /tmp/lcx-r -c core.worktree=../.. checkout .",
        "git -C /tmp/lcx-r -ccore.worktree=$HOME checkout .",
        "git -C /tmp/lcx-r -c CORE.WORKTREE=$HOME checkout .",
        "git -C /tmp/lcx-r -c core.workTree=$HOME reset --hard",
        "git -C /tmp/lcx-r --config-env=core.worktree=HOME checkout .",
        "git -C /tmp/lcx-r --config-env core.worktree=HOME checkout .",
        "git -C /tmp/lcx-r -c core.hooksPath=/tmp/h commit -m x",
        "git -C /tmp/lcx-r -c alias.x='!rm -rf ~/.config/lean-ctx' x",
        "git -c alias.x=!cmd x",
        "git -C /tmp/lcx-r -c core.fsmonitor=/tmp/x status",
        "git -C /tmp/lcx-r config core.worktree ~",
        "git -C /tmp/lcx-r config core.worktree $HOME/.config/lean-ctx",
        "git -C /tmp/lcx-r config core.worktree $W",
        "git -C /tmp/lcx-r config core.worktree ../../.config/lean-ctx",
        "git -C /tmp/lcx-r config set core.worktree ../..",
        "git -C /tmp/lcx-r config --add core.worktree ../..",
        "git --git-dir=$HOME/.config/lean-ctx/.git checkout .",
        "git --git-dir=$HOME/.config/lean-ctx/.git fetch",
        "git --git-dir=$HOME/.config/lean-ctx/.git commit -m x",
        "git --git-dir $HOME/.config/lean-ctx/.git reset --hard",
        "git --git-dir=~/.config/lean-ctx/.git -C /tmp/lcx-r checkout .",
        "git --git-dir=$HOME/.config/lean-ctx/.git --work-tree=/tmp/lcx-r checkout .",
        "git --git-dir=${HOME}/.config/lean-ctx/.git push origin main",
        "git --git-dir=$XDG_CONFIG_HOME/lean-ctx/.git fetch",
        "git --git-dir=$HOME/.local/share/lean-ctx/.git fetch",
    ]);
}

#[cfg(unix)]
/// A fake home `t` holding lean-ctx's state (`t/.config/lean-ctx`), a
/// project without `.git`, a real repository, a worktree with a gitdir file
/// and a symlink to the project, with or without `t` being a dotfiles
/// repository (`t/.git`).
fn discovery_home(dotfiles: bool) -> tempfile::TempDir {
    let t = tempfile::tempdir().expect("tempdir");
    let root = t.path();
    for dir in [
        ".config/lean-ctx",
        "proj/sub",
        "repo/.git",
        "repo/sub",
        "wt/sub",
    ] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    std::fs::write(
        root.join("wt/.git"),
        "gitdir: /tmp/elsewhere/.git/worktrees/wt\n",
    )
    .expect("gitdir file");
    std::os::unix::fs::symlink(root.join("proj"), root.join("link")).expect("symlink");
    if dotfiles {
        std::fs::create_dir_all(root.join(".git")).expect("dotfiles .git");
    }
    t
}

#[cfg(unix)]
/// The gate's verdicts on `cmds` run from `run`, with lean-ctx's config
/// directory moved into the fake home `t`: the commands that passed (or,
/// with `expect_pass`, were refused), for the assertion.
fn discovery_mismatches(
    t: &std::path::Path,
    run: &std::path::Path,
    cmds: &[String],
    expect_pass: bool,
) -> Vec<String> {
    let mut wrong = Vec::new();
    for cmd in cmds {
        for list in ["", ALLOWLIST] {
            let verdict = {
                let _lock = lean_ctx::core::data_dir::test_env_lock();
                let _config = lean_ctx::test_env::VarGuard::set(
                    "LEAN_CTX_CONFIG_DIR",
                    t.join(".config/lean-ctx").to_str().expect("utf-8"),
                );
                let _list =
                    lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", list);
                let _mode = lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_SECURITY", "enforce");
                let _inline = lean_ctx::test_env::VarGuard::set(
                    "LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS",
                    "false",
                );
                super::with_run_cwd(Some(run.to_path_buf()), || {
                    super::enforce_shell_allowlist(cmd)
                })
                .map_err(|err| err.to_string())
            };
            if verdict.is_ok() != expect_pass {
                wrong.push(format!(
                    "[run {run:?}, allowlist {}] {cmd:?}: {verdict:?}",
                    !list.is_empty()
                ));
            }
        }
    }
    wrong
}

#[cfg(unix)]
/// gh-2276: git placed in a directory that is no repository works on the
/// repository it discovers above it. Under a dotfiles checkout of the home
/// directory, that is an ancestor of lean-ctx's state.
#[test]
fn gh2276_followup_repository_discovery() {
    let outside = tempfile::tempdir().expect("tempdir");
    let run = outside.path();
    for dotfiles in [true, false] {
        let home = discovery_home(dotfiles);
        let t = home.path().display().to_string();
        let at =
            |cmds: &[&str]| -> Vec<String> { cmds.iter().map(|c| c.replace('T', &t)).collect() };
        // Below a real repository or a gitdir-file worktree, git stays there.
        let mut passing = at(&[
            "git -C T/repo/sub checkout .",
            "git -C T/repo reset --hard",
            "git -C T/wt/sub checkout .",
            "cd T/repo/sub && git checkout .",
            "cd T/wt && git stash",
            "git -C T/proj status",
            "git -C T/proj init",
            "git -C T/proj/sub init",
            "git -C T/proj fetch origin",
            // A directory that does not exist: git fails, judged as written.
            "git -C T/missing/x checkout .",
        ]);
        let mut wrong = Vec::new();
        let discovered = at(&[
            "git -C T/proj checkout .",
            "git -C T/proj/sub reset --hard",
            "git -C T/proj/sub -C .. checkout .",
            "cd T/proj && git checkout .",
            "cd T/proj/sub && git stash",
            "cd T/link && git reset --hard",
            "git -C T/link checkout .",
            "git -C T/link/sub restore .",
        ]);
        if dotfiles {
            wrong.extend(discovery_mismatches(home.path(), run, &discovered, false));
            // The run directory discovers too.
            let proj = home.path().join("proj").join("sub");
            wrong.extend(discovery_mismatches(
                home.path(),
                &proj,
                &at(&["git checkout .", "git reset --hard", "git add x"]),
                false,
            ));
            wrong.extend(discovery_mismatches(
                home.path(),
                &proj,
                &at(&["git status", "git fetch"]),
                true,
            ));
        } else {
            passing.extend(discovered);
        }
        wrong.extend(discovery_mismatches(home.path(), run, &passing, true));
        assert!(
            wrong.is_empty(),
            "dotfiles {dotfiles}:\n{}",
            wrong.join("\n")
        );
    }
}

/// A script git or a shell runs on its own (`submodule foreach`,
/// `rebase --exec`/`-x`, `bisect run`, a `!` alias, a difftool command, a
/// `sh -c`/`bash -c` body) runs where git puts it — a submodule, the top
/// level of the work tree — not where its text reads: its `cd` never
/// anchors a git chain, and its run directory stays as conservative as
/// before the anchor (the process directory is kept beside the `cd`
/// target), so the home directory stays a place it may run in.
#[test]
fn gh2276_followup_nested_scripts_never_anchor() {
    blocked(&[
        "bash -c 'cd ../.. && git checkout .'",
        "sh -c 'cd ~ && git checkout .'",
        "bash -c 'cd ~ && git reset --hard'",
    ]);
    blocked_from_home(&[
        "git submodule foreach 'cd ./x && git checkout .'",
        "git submodule foreach --recursive 'cd ./x && git reset --hard'",
        "git rebase -x \"cd .. && git reset --hard\" HEAD~1",
        "git rebase --exec 'cd ./x && git reset --hard' HEAD~1",
        "git rebase --exec='cd ./x && git checkout .' HEAD~1",
        "git bisect run sh -c 'cd ./x && git checkout .'",
        "bash -c 'cd ./x && git checkout .'",
        "sh -c 'cd ./x && git stash'",
        "sh -c 'cd /tmp/lcx-r && git checkout .'",
        "cd /tmp/lcx-r && git submodule foreach 'cd ./x && git checkout .'",
        "cd /tmp/lcx-r && git submodule foreach 'cd .. && git checkout .'",
        "cd /tmp/lcx-r && git rebase -x 'cd .. && git reset --hard' HEAD~1",
        "cd /tmp/lcx-r && git rebase -x 'cd ./x && git reset --hard' HEAD~1",
        "git difftool --extcmd 'cd ./x && git checkout .'",
        "git -c alias.z='!cd ./x && git checkout .' z",
        "git -c difftool.x.cmd='cd ./x && git checkout .' difftool -t x",
        "git -c mergetool.x.cmd='cd ./x && git checkout .' mergetool -t x",
    ]);
    // The same line at the top level is placed by its `cd`.
    passes(&[
        "cd ./x && git checkout .",
        "cd /tmp/lcx-r && git checkout .",
    ]);
    // With inline scripts allowed, a `sh -c`/`bash -c` body and the inner
    // line of `lean-ctx -c` are judged, and judged as nested lines.
    let list = format!("{ALLOWLIST},bash,sh,lean-ctx");
    let mut passed = Vec::new();
    for cmd in [
        "bash -c 'cd ./x && git checkout .'",
        "sh -c 'cd ./x && git stash'",
        "sh -c 'cd /tmp/lcx-r && git checkout .'",
        "lean-ctx -c 'cd ./x && git checkout .'",
        "lean-ctx -c 'cd /tmp/lcx-r && git reset --hard'",
        "git bisect run sh -c 'cd ./x && git checkout .'",
        "cd /tmp/lcx-r && git bisect run sh -c 'cd ./x && git checkout .'",
        "cd /tmp/lcx-r && git submodule foreach 'sh -c \"cd ./x && git checkout .\"'",
    ] {
        for list in ["", list.as_str()] {
            let _lock = lean_ctx::core::data_dir::test_env_lock();
            let _list =
                lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", list);
            let _mode = lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_SECURITY", "enforce");
            let _inline =
                lean_ctx::test_env::VarGuard::set("LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS", "true");
            if super::with_run_cwd(Some(home()), || super::enforce_shell_allowlist(cmd)).is_ok() {
                passed.push(format!("[allowlist {:?}] {cmd:?}", !list.is_empty()));
            }
        }
    }
    assert!(passed.is_empty(), "must be blocked:\n{}", passed.join("\n"));
}

/// Git reads configuration from the environment as well as from `-c`:
/// `GIT_CONFIG_COUNT` with `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`,
/// `GIT_CONFIG_PARAMETERS` (what `-c` hands to nested git), and the files
/// `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM` and `GIT_CONFIG` name, which may
/// set any key (`alias.*`, `core.hooksPath`, `core.fsmonitor`,
/// `core.sshCommand`, `include.path`). The line cannot show what such a file
/// or value sets, so every assignment of the family is refused, however it
/// is made and wherever the git chain runs.
#[test]
fn gh2276_followup_git_config_from_the_environment() {
    blocked(&[
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.worktree GIT_CONFIG_VALUE_0=/tmp/lcx-r git status",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.worktree GIT_CONFIG_VALUE_0=$HOME git checkout .",
        "GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/h GIT_CONFIG_COUNT=1 git commit -m x",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.fsmonitor GIT_CONFIG_VALUE_0=/tmp/m git status",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.sshCommand GIT_CONFIG_VALUE_0=/tmp/s git fetch",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.st GIT_CONFIG_VALUE_0='!sh' git st",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=include.path GIT_CONFIG_VALUE_0=/tmp/g git status",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=includeIf.gitdir:/.path GIT_CONFIG_VALUE_0=/tmp/g git status",
        "GIT_CONFIG_PARAMETERS=\"'core.worktree'='/tmp/lcx-r'\" git status",
        "GIT_CONFIG_PARAMETERS=\"'alias.st'='!sh'\" git st",
        "GIT_CONFIG_GLOBAL=/tmp/g git status",
        "GIT_CONFIG_SYSTEM=/tmp/g git log",
        "GIT_CONFIG=/tmp/g git status",
        "GIT_CONFIG_GLOBAL=$G git status",
        "env GIT_CONFIG_GLOBAL=/tmp/g git status",
        "env -i GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.worktree GIT_CONFIG_VALUE_0=/tmp/lcx-r git status",
        "export GIT_CONFIG_GLOBAL=/tmp/g && git status",
        "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.worktree GIT_CONFIG_VALUE_0=/tmp/lcx-r; git status",
        "declare -x GIT_CONFIG_PARAMETERS=x; git status",
        "read GIT_CONFIG_GLOBAL; git status",
        "printf -v GIT_CONFIG_GLOBAL /tmp/g; git status",
        "cd /tmp/lcx-r && GIT_CONFIG_GLOBAL=/tmp/g git pull",
        "cd /tmp/lcx-r && export GIT_CONFIG_SYSTEM=/tmp/g && git pull",
        "cd /tmp/lcx-r && GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.worktree GIT_CONFIG_VALUE_0=/tmp/lcx-r git checkout .",
        "bash -c 'GIT_CONFIG_GLOBAL=/tmp/g git status'",
        "cd /tmp/lcx-r && git submodule foreach 'GIT_CONFIG_GLOBAL=/tmp/g git status'",
    ]);
}

/// The same keys given by `-c`, `--config-env` or `git config` are refused
/// or judged the same way: the keys that run a command or read another file.
#[test]
fn gh2276_followup_git_config_keys_that_relocate_or_run() {
    blocked(&[
        "git -c include.path=/tmp/g status",
        "git -c includeIf.gitdir:/.path=/tmp/g status",
        "git -c core.hooksPath=/tmp/h commit -m x",
        "git -c core.fsmonitor=/tmp/m status",
        "git -c core.sshCommand=/tmp/s fetch",
        "git -c alias.st='!sh' st",
        "git --config-env=include.path=G status",
        "cd /tmp/lcx-r && git -c include.path=/tmp/g pull",
        "cd /tmp/lcx-r && git config include.path /tmp/g",
        "cd /tmp/lcx-r && git config --global include.path /tmp/g",
        "cd /tmp/lcx-r && git config core.hooksPath /tmp/h",
    ]);
}
