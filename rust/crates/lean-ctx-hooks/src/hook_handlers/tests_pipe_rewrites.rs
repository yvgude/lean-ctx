// SPDX-License-Identifier: Apache-2.0
//! gh-2277: `cd <dir> &&` prefixes, `sed -n` / `head` / `tail` line ranges and
//! `cat <file> | head|tail` in the rewrite hook — and every near miss that
//! must stay untouched.
use super::*;
use crate::hook_handlers::pipe_rewrite::rewrite_cat_pipe_read;

fn pipe(cmd: &str) -> Option<String> {
    rewrite_cat_pipe_read(cmd, "lean-ctx")
}

/// The hook under `enforce` with a pinned allowlist that holds every program
/// the requested shapes and their rewrites run (and not `rm`).
fn enforced<T>(body: impl FnOnce() -> T) -> T {
    with_test_allowlist(|| {
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_SECURITY", "enforce");
        lean_ctx::test_env::set_var(
            "LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE",
            "git,head,tail,cat,sed,cd,grep,lean-ctx",
        );
        let out = body();
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_SECURITY");
        out
    })
}

#[test]
fn cat_pipe_head_tail_maps_to_a_read_range() {
    for (cmd, want) in [
        (
            "cat src/main.rs | head",
            "lean-ctx read src/main.rs -m lines:1-10",
        ),
        (
            "cat src/main.rs | head -20",
            "lean-ctx read src/main.rs -m lines:1-20",
        ),
        (
            "cat src/main.rs | head -n 20",
            "lean-ctx read src/main.rs -m lines:1-20",
        ),
        (
            "cat src/main.rs | head -n20",
            "lean-ctx read src/main.rs -m lines:1-20",
        ),
        (
            "cat src/main.rs | tail",
            "lean-ctx read src/main.rs -m lines:-10",
        ),
        (
            "cat src/main.rs | tail -5",
            "lean-ctx read src/main.rs -m lines:-5",
        ),
        (
            "cat src/main.rs | tail -n 5",
            "lean-ctx read src/main.rs -m lines:-5",
        ),
        (
            "cat src/main.rs | tail -n +7",
            "lean-ctx read src/main.rs -m lines:7",
        ),
        (
            "cat 'my file.rs' | head -3",
            "lean-ctx read 'my file.rs' -m lines:1-3",
        ),
    ] {
        assert_eq!(pipe(cmd).as_deref(), Some(want), "{cmd}");
    }
}

#[test]
fn cd_prefix_is_kept_in_front_of_the_cat_pipe_read() {
    for (cmd, want) in [
        (
            "cd src && cat main.rs | head -5",
            "cd src && lean-ctx read main.rs -m lines:1-5",
        ),
        (
            "cd src; cat main.rs | tail -n 3",
            "cd src; lean-ctx read main.rs -m lines:-3",
        ),
        (
            "cd 'my dir' && cat a.rs | head",
            "cd 'my dir' && lean-ctx read a.rs -m lines:1-10",
        ),
    ] {
        assert_eq!(pipe(cmd).as_deref(), Some(want), "{cmd}");
    }
}

#[test]
fn cat_pipe_near_misses_are_not_rewritten() {
    for cmd in [
        // cat: one plain operand only.
        "cat a.rs b.rs | head",
        "cat -n a.rs | head",
        "cat - | head",
        "cat | head",
        // sink: head/tail with at most one line count, nothing else.
        "cat a.rs | head -c 10",
        "cat a.rs | head --bytes=10",
        "cat a.rs | head -n -5",
        "cat a.rs | head -n 0",
        "cat a.rs | tail -n 0",
        "cat a.rs | head -n +5",
        "cat a.rs | tail +5",
        "cat a.rs | tail -f",
        "cat a.rs | tail -F -n 5",
        "cat a.rs | head -v",
        "cat a.rs | head -q -n 5",
        "cat a.rs | head --lines=5",
        "cat a.rs | head -5 b.rs",
        "cat a.rs | head -n",
        "cat a.rs | sort",
        "cat a.rs | grep foo",
        // exactly one pipe, nothing after the sink.
        "cat a.rs | head -5 | wc -l",
        "cat a.rs | sort | head",
        "cat a.rs | head -5 && rm x",
        "cat a.rs | head -5; rm x",
        "cat a.rs | head -5 || rm x",
        "cat a.rs |& head",
        "cat a.rs || head",
        // redirects, expansion, substitution, globs, escapes, background.
        "cat a.rs | head -5 > out.txt",
        "cat a.rs | head -5 2>/dev/null",
        "cat < a.rs | head",
        "cat $F | head",
        "cat \"$F\" | head",
        "cat `x` | head",
        "cat $(x) | head",
        "cat *.rs | head",
        "cat a?.rs | head",
        "cat a\\ b.rs | head",
        "cat a.rs | head & ",
        "cat a.rs | head\nrm x",
        // outside the jail.
        "cat ~/.ssh/id_rsa | head",
        "cat /tmp/x | head",
    ] {
        assert_eq!(pipe(cmd), None, "{cmd:?}");
    }
    // Refused by the jailed read; with `no-jail` the read takes it (#1903).
    // Unix only: on Windows `/etc` is a drive-relative path, not a system one.
    if cfg!(unix) {
        let jailed = !cfg!(feature = "no-jail");
        assert_eq!(pipe("cat /etc/hosts | head").is_none(), jailed);
    }
}

#[test]
fn cd_prefix_near_misses_are_not_rewritten() {
    for cmd in [
        "cd a; cd b && cat f.rs | head",
        "cd a && cd b && cat f.rs | head",
        "cd && cat f.rs | head",
        "cd - && cat f.rs | head",
        "cd -P src && cat f.rs | head",
        "cd ~ && cat f.rs | head",
        "cd ~/src && cat f.rs | head",
        "cd .. && cat f.rs | head",
        "cd src/../.. && cat f.rs | head",
        "cd src && cat ../f.rs | head",
        "cd a b && cat f.rs | head",
        "cd \"$(evil)\" && cat f.rs | head",
        "cd $(evil) && cat f.rs | head",
        "cd `evil` && cat f.rs | head",
        "cd $HOME && cat f.rs | head",
        "cd src* && cat f.rs | head",
        "cd src || cat f.rs | head",
        "pushd src && cat f.rs | head",
        "true && cat f.rs | head",
    ] {
        assert_eq!(pipe(cmd), None, "{cmd:?}");
    }
    if cfg!(unix) {
        let jailed = !cfg!(feature = "no-jail");
        assert_eq!(pipe("cd /etc && cat hosts | head").is_none(), jailed);
    }
}

/// The hook's full decision for the requested shapes: a `cd` prefix in front
/// of a wrappable command, `sed -n`, `head` and `tail` on one file, and the
/// cat pipe, each with the near misses that must not take a direct form.
#[test]
fn hook_rewrites_each_requested_shape() {
    let got = enforced(|| {
        [
            "cd src && git status",
            "cd src; git status",
            "cd src && sed -n 1,20p main.rs",
            "sed -n 1,200p src/main.rs",
            "head -n 5 src/main.rs",
            "tail -n 5 src/main.rs",
            "cat src/main.rs | head -n 20",
            "cd src && cat main.rs | head -5",
        ]
        .map(|cmd| rewrite_candidate(cmd, "lean-ctx"))
    });
    let want = [
        Some(expect_wrapped("cd src && git status", "lean-ctx")),
        Some(expect_wrapped("cd src; git status", "lean-ctx")),
        Some("cd src && lean-ctx read main.rs -m lines:1-20".to_owned()),
        Some("lean-ctx read src/main.rs -m lines:1-200".to_owned()),
        Some("lean-ctx read src/main.rs -m lines:1-5".to_owned()),
        Some("lean-ctx read src/main.rs -m lines:-5".to_owned()),
        Some("lean-ctx read src/main.rs -m lines:1-20".to_owned()),
        Some("cd src && lean-ctx read main.rs -m lines:1-5".to_owned()),
    ];
    assert_eq!(got, want);
}

#[test]
fn hook_never_gives_near_misses_a_direct_form() {
    let got = enforced(|| {
        [
            "cd a && rm x",
            "sed -n 1p a b",
            "sed -i 1p a",
            "sed -i -n 1,2p a",
            "sed -n 1,2p a > out",
            "sed -n '1,2p;5p' a",
            "sed -n 1,2p *.rs",
            "head -n 5 a b",
            "cd a; cd b && cat f | head",
            "cat a b | head",
        ]
        .map(|cmd| (cmd, rewrite_candidate(cmd, "lean-ctx")))
    });
    for (cmd, out) in got {
        assert_eq!(out, None, "{cmd}");
    }
    // A substitution in the `cd` operand never reaches a direct form: the line
    // is left alone or wrapped whole, so the gate sees the substitution.
    let cmd = r#"cd "$(evil)" && git status"#;
    let out = enforced(|| rewrite_candidate(cmd, "lean-ctx"));
    assert!(
        out.as_ref()
            .is_none_or(|r| *r == expect_wrapped(cmd, "lean-ctx")),
        "{out:?}"
    );
    let cmd = r#"cd "$(evil)" && cat f.rs | head"#;
    let out = enforced(|| rewrite_candidate(cmd, "lean-ctx"));
    assert!(
        out.as_ref()
            .is_none_or(|r| *r == expect_wrapped(cmd, "lean-ctx")),
        "{out:?}"
    );
}

/// A rewritten cat pipe is read-only exactly when the original is, so hosts
/// that approve with the rewrite (Cursor, Copilot) get it only for those.
#[test]
fn cat_pipe_safety_mirrors_the_original() {
    let (plain, cd) = enforced(|| {
        (
            file_rewrite::classify_rewrite("cat src/main.rs | head -5", "lean-ctx"),
            file_rewrite::classify_rewrite("cd src && cat main.rs | head -5", "lean-ctx"),
        )
    });
    assert_eq!(plain.map(|r| r.safety), Some(RewriteSafety::ReadOnly));
    assert_eq!(cd.map(|r| r.safety), Some(RewriteSafety::Arbitrary));
}
