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

/// #2371: what stands before the line's first loop runs once, in a directory
/// the `cd` in the loop cannot change.
#[test]
fn gh2371_a_loop_does_not_reach_back() {
    passes(&[
        "cd /tmp/x/a && git remote add p5 /nonexistent; for d in a; do cd /tmp/x/$d; done; echo RAN",
        "cd /tmp/x/a && git remote add p5 /nonexistent; for d in a; do (cd /tmp/x/$d; git status --short); done",
        "cd /tmp/x/a && git fetch -q origin 2>&1\nfor d in a; do cd /tmp/x/$d; git status; done",
    ]);
    blocked_in(
        &project(),
        &[
            // In the loop and after it the directory is unknown as before.
            "git status; for d in a; do cd /tmp/x/$d; git checkout .; done",
            "git status; for d in a; do cd /tmp/x/$d; done; git checkout .",
            "true; for i in 1 2; do git checkout .; cd ~; done",
            // The text before the loop runs again, or not in this order.
            "f() { git checkout .; }; for d in *; do cd ~/$d; f; done",
            "for a in 1 2; do git checkout .; for b in 1; do cd ~; done; done",
            "true; while true; do git checkout .; for b in 1; do cd ~; done; done",
            "trap 'git checkout .' EXIT; for d in *; do cd ~/$d; done",
            "alias g='git checkout .'; for d in r; do cd ~; done; g",
        ],
    );
    blocked(&["cd ~; git reset --hard; for d in a; do cd /tmp/x/$d; done"]);
    // A trap runs after the loop, however it is written.
    blocked_in(
        &project(),
        &[
            "echo ä’;trap 'git reset --hard' EXIT; for d in *; do cd ~/$d; done",
            "true;trap 'git reset --hard' EXIT; for d in *; do cd ~/$d; done",
            "true; tr\"\"ap 'git reset --hard' EXIT; for d in *; do cd ~/$d; done",
            "true; command trap 'git reset --hard' EXIT; for d in *; do cd ~/$d; done",
        ],
    );
}

/// #2375: `cd $D` goes where the line's own opening `D=/dir` says.
#[test]
fn gh2375_cd_to_a_variable_the_line_sets() {
    for cmd in [
        "D=/tmp/x; cd $D && git remote add p5 /nonexistent",
        "D=/tmp/x && cd \"$D\" && git fetch -q origin rollup",
        "A=1; D=/tmp/x\ncd \"${D}/sub\"; git commit -m x",
    ] {
        for list in ["", ALLOWLIST] {
            gate_in(project(), cmd, list).unwrap_or_else(|err| panic!("{cmd:?}: {err}"));
        }
    }
    blocked_in(
        &project(),
        &[
            "D=~; cd $D; git checkout .",
            "D=~/.config/lean-ctx; cd $D; git commit -m x",
            "D=~/.config; cd $D/lean-ctx; git commit -m x",
            // The value `cd` sees is not surely the assigned one.
            "cd $D; D=/tmp/x; git checkout .",
            "D=/tmp/x; D=~; cd $D; git checkout .",
            "D=/tmp/x true; cd $D; git checkout .",
            "false && D=/tmp/x; cd $D; git checkout .",
            "A=$(false) && D=/tmp/x; cd $D; git checkout .",
            "D=/tmp/x & cd $D; git checkout .",
            "D=/tmp/x; for D in ~; do true; done; cd $D; git checkout .",
            "D=/tmp/x; read D; cd $D; git checkout .",
            "D=/tmp/x; unset D; cd $D; git checkout .",
            "D=/tmp/x; cd '$D'; git checkout .",
            "D=/tmp/x; bash -c 'cd $D; git checkout .'",
            "OLDPWD=/tmp/x; cd /tmp; cd $OLDPWD; git checkout .",
            "RANDOM=/tmp/x; cd $RANDOM; git checkout .",
            // bash skips the rest of a line that sets a read-only variable.
            "UID=1; D=/tmp/x\ncd $D\ncd .config/lean-ctx\ngit checkout .",
            "IFS=/; D=/tmp/x; cd $D; git checkout .",
            "D=~/.config/lean-ctxZ; true; IFS=Z; cd $D; git checkout .",
            // Not blanks to the shell: `D` stays empty.
            "\u{a0}D=/tmp/x; cd $D; cd .config/lean-ctx; git checkout .",
            "\u{c}D=/tmp/x; cd $D; cd .config/lean-ctx; git checkout .",
            // zsh: two names of one value.
            "PS1=/tmp/x; PROMPT=~/.config; cd $PS1/lean-ctx; git checkout .",
            "MANPATH=/tmp/x; manpath=~/.config; cd $MANPATH/lean-ctx; git checkout .",
            // Setters that do not name themselves or the variable.
            "DI=/tmp/x; O=-v; printf $O D\"\"I %s ~/.config; cd $DI/lean-ctx; git checkout .",
            "DI=/tmp/x; re\"\"ad D\"\"I <<< ~/.config; cd $DI/lean-ctx; git checkout .",
            "DI=/tmp/x; set -A D\"\"I ~/.config; cd $DI/lean-ctx; git checkout .",
        ],
    );
}

/// #2376: the option with the host's time limit does not hide the command
/// it precedes.
#[test]
fn gh2376_the_timeout_option_keeps_the_inner_command_judged() {
    for run in runs() {
        let cmd = "lean-ctx -c --timeout-ms=590000 'git status'";
        gate_in(run, cmd, "").unwrap_or_else(|err| panic!("{cmd:?}: {err}"));
    }
    blocked(&[
        "lean-ctx -c --timeout-ms=590000 'cd ~/.config/lean-ctx && git commit -m x'",
        "lean-ctx -c --timeout-ms=590000 --raw 'cd ~/.config/lean-ctx && git commit -m x'",
    ]);
}

/// A function body and a `trap` action run where the line is when they are
/// called, not where they are written.
#[test]
fn functions_and_traps_are_judged_after_a_later_cd() {
    for cmd in [
        "f() { git checkout .; }; cd ~; f",
        "f() { git checkout .; }\ncd ~\nf",
        "f() ( git checkout . ); cd ~; f",
        "function f { git checkout .; }; (cd ~; f)",
        "{ f() { git checkout .; }; }; cd ~; f",
        "if true; then f() { git checkout .; }; fi; cd ~; f",
        "case a in a) f() { git checkout .; };; esac; cd ~; f",
        "f() { case a in a) git checkout .;; esac; }; cd ~; f",
        "f() { git checkout .; } 2>/dev/null; cd ~; f",
        "f() { echo a; } > .config/lean-ctx/config.toml; cd ~; f",
        "f() { rm -rf lean-ctx; }; cd ~/.config; f",
        "a b() { git checkout .; }; cd ~; a",
        "f() git checkout .; cd ~; f",
        "f() if true; then git checkout .; fi; cd ~; f",
        "f() for i in 1; do git checkout .; done; cd ~; f",
        "function f if true; then git checkout .; fi; cd ~; f",
        "f ( ) { git checkout .; } 2>/dev/null; cd ~; f",
        "f-g ( ) { git checkout .; }; cd ~; f-g",
        "function\tf { git checkout .; } 2>/dev/null; cd ~; f",
        "'f'() { git checkout .; }; cd ~; f",
        "function f { git checkout .; g() { :; }; } 2>/dev/null; cd ~; f",
        "function a b { git checkout .; g() { :; }; }; cd ~; a",
        "f() { git checkout .; }; echo $(cd ~; 'f')",
        "f() { git checkout .; }; c=f; echo $(cd ~; $c)",
        "f() { git add .; }; c=f; echo $(cd \"$D\"; 2>&1 $c)",
        "f() { git add .; }; c=f; echo $(cd \"$D\"; echo $($c))",
        "set -E; trap 'git add .' ERR; echo $(cd \"$D\"; false)",
        "trap 'git add .' EXIT DEBUG; echo $(cd \"$D\"; true)",
        "TRAPZERR() { git add .; }; echo $(cd \"$D\"; false)",
        "chpwd() { git add .; }; echo $(cd \"$D\"; true)",
        "f() { git add .; }; x='a[$(f)]'; echo $(cd \"$D\"; echo $((x)))",
        "f() { git add .; }; x='a[$(f)]'; echo $(cd \"$D\"; echo ${b[x]})",
        "f() { git add .; }; c=f; echo $(cd \"$D\"; echo ${ $c; })",
        "function l{s,x} { git add .; }; echo $(cd \"$D\"; ls)",
        "alias h=f\nf() { git add .; }\necho $(cd \"$D\"; h)",
        "function \"f\" { git checkout .; }; cd ~; f",
        "f() { git checkout .; }; echo $(cd ~; f)",
        "f() { git checkout .; }; cat <(cd ~; f)",
        "echo $(cd ~; git checkout .)",
        "echo \"$(cd ~ && echo $(git checkout .))\"",
        "chdir ~; git checkout .",
        "KEYBOARD_HACK=/tmp; cd $KEYBOARD_HACK/x; git checkout .",
        "trap 'git checkout .' EXIT; cd ~",
        "command -p trap 'git checkout .' EXIT; cd ~",
        "builtin trap 'git checkout .' EXIT; cd ~",
        "f() { trap 'git checkout .' EXIT; }; f; cd ~",
        "trap 'f() { git checkout .; }; f' EXIT; cd ~",
    ] {
        for list in ["", "ls,cat,echo,git,cd,true,rm,f,trap"] {
            assert!(
                gate_in(project(), cmd, list).is_err(),
                "{list:?} let {cmd:?} run"
            );
        }
    }
    for cmd in [
        "f() { git add .; }; cd /tmp/x; f",
        "f() { git checkout .; }; cd ..; f",
        "f() { git status; }; cd ~; f",
        "git add .; f() { echo hi; }; cd ~; f",
        "trap 'rm -f /tmp/x/t' EXIT; cd /tmp/x && git commit -m x",
        "f() { rm -rf /tmp/x/t; }; trap f EXIT; cd /tmp/x && git status",
        "trap 'echo bye' EXIT; cd ~; ls",
        "git commit -m 'a() { git checkout .; }'; cd ~",
        "git commit -m \"fix f() if x\"; cd /tmp/x; ls",
        "echo $(cd /tmp/x && git add .)",
        "echo \"$(cd \"$(git rev-parse --show-toplevel)\" && git status)\"",
        "f() { git add .; }; echo $(cd ..; ls)",
        "a=(); git add .; cd ~; ls",
        "trap 'rm -f out.log' EXIT; X=$(cd /tmp/x && ls); echo hi",
        "# f() { git checkout .; }\necho \"$(cd ~ && ls)\"",
        "true <<'EOF'\nf() { git add .; }\nEOF\necho \"$(cd ~ && true)\"",
    ] {
        for list in ["", "ls,cat,echo,git,cd,true,rm,f,trap"] {
            gate_in(project(), cmd, list).unwrap_or_else(|err| panic!("{list:?} {cmd:?}: {err}"));
        }
    }
    // An allowlist refuses this one: it cannot tell where the `cd` leads.
    let own_dir = "f() { git add .; }; X=\"$(cd \"$(dirname \"$0\")\" && pwd)\"; f";
    gate_in(project(), own_dir, "").unwrap_or_else(|err| panic!("{own_dir:?}: {err}"));
}

/// A substitution runs where the line is by then, however deep it sits. The
/// git rule itself must refuse these, not only the agent records check.
#[test]
fn substitutions_are_judged_where_the_line_is() {
    for allowlist in ["", "ls,cat,echo,git,cd,true"] {
        for command in [
            "cd ~; echo $(git checkout .)",
            "cd ~; echo \"`git checkout .`\"",
            "cd ~; cat <(git checkout .)",
            "cd ~; if true; then echo $(git checkout .); fi",
            "cd ~; echo $(case a in a) git checkout .;; esac)",
            "echo $(cd ~; echo $(git checkout .))",
            "echo $(cd ~; case a in a) git checkout .;; esac)",
            "f() { echo $(git checkout .); }; cd ~; f",
            "cd ~; cat <<E\nx $(git checkout .)\nE",
            "cd ~; echo $(timeout 5 git checkout .)",
        ] {
            let err = gate_in(project(), command, allowlist).expect_err(command);
            assert!(err.contains("`git checkout (run"), "{command}: {err}");
        }
        for command in [
            // Not `/tmp` itself: on Linux the test's state lies below it.
            "cd /tmp/x; echo $(git checkout .)",
            "cd ~; echo $(git status)",
            "cd ~; echo '$(git checkout .)'",
            "x=$(git checkout .); cd ~",
            "cd /tmp && echo $(case a in a) git status;; esac)",
            // Text of a quoted heredoc, and values the line sets itself.
            "cd ~; cat <<'E'\nrun `git checkout .` or `. x`\nE",
            "cd /tmp; for r in a b; do echo \"$r $(git -C $r log -1)\"; done",
        ] {
            let result = gate_in(project(), command, allowlist);
            assert!(result.is_ok(), "{command}: {result:?}");
        }
    }
}
