// SPDX-License-Identifier: Apache-2.0
//! #2320: `p=a/3; gh pr view ${p#*/} -R o/${p%/*}` was refused as running a
//! program on lean-ctx's own state. Every operator on a bound variable stood
//! for the state directory, and once one word held it inside other text
//! (`o/${p%/*}`, read as a glob) the whole command lost the lenient reading
//! of a run-time value, so the other word (`${p#*/}`) was judged as the state
//! directory itself. Prefix and suffix removals (`#`, `##`, `%`, `%%`) on
//! literal values are now worked out per value; every other value keeps the
//! fail-closed reading, and its refusal names the parameter expansion.

use super::check_all_segments;
use super::tests::allow;

fn gate(cmd: &str) -> Result<(), String> {
    check_all_segments(cmd, &allow(&["gh", "echo", "rm", "python3"])).map_err(|e| e.to_string())
}

fn state() -> String {
    lean_ctx::core::paths::data_dir_read_only()
        .expect("data dir")
        .display()
        .to_string()
}

#[test]
fn gh2320_repro_and_controls_run() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    for cmd in [
        "p=a/3; gh pr view ${p#*/} -R o/${p%/*}",
        "for p in a/3 b/4; do gh pr view ${p#*/} -R o/${p%/*}; done",
        // The issue's controls.
        "p=a/3; echo ${p#*/} o/${p%/*}",
        "p=a/3; gh pr view ${p#*/} -R o/repo",
        "p=a/3; gh pr view 3 -R o/${p%/*}",
        "p=a/3; gh pr view ${p#*/} -R ${p%/*}x",
        // Longest matches and bracket patterns.
        "p=o/r/9; gh pr view ${p##*/} -R ${p%/*}",
        "p=o/r/9; gh pr view ${p##*/} -R ${p%%/[0-9]}",
        "p=a/3; gh pr view \"${p#*/}\" -R \"o/${p%/*}\"",
    ] {
        assert_eq!(gate(cmd), Ok(()), "must run: {cmd}");
    }
}

/// A removal worked out on a literal value that lands in lean-ctx's state
/// is refused like the literal path.
/// Unix only: a Windows data dir spells `\` separators, which POSIX
/// shell text reads as escapes, so the literal path never reaches the check.
#[cfg(unix)]
#[test]
fn gh2320_worked_out_value_naming_the_state_is_refused() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let s = state();
    for cmd in [
        format!("p={s}/x; gh api ${{p%/*}}"),
        format!("p={s}/x; gh api o/repo ${{p%/*}}"),
        format!("p={s}/x; gh api ${{p%/[a-z]}}"),
        format!("p={s}x; gh api ${{p%x}}"),
        format!("p=x/{s}; gh api ${{p##x/}}"),
        format!("p={s}/x; rm -rf ${{p%/*}}"),
        format!("for p in a/3 {s}/x; do gh api ${{p%/*}}; done"),
    ] {
        let err = gate(&cmd).expect_err(&cmd);
        assert!(err.contains("lean-ctx's own state"), "{cmd}: {err}");
    }
}

/// Values this check cannot work out keep the fail-closed reading.
#[test]
fn gh2320_values_that_cannot_be_worked_out_stay_refused() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    for cmd in [
        "p=~/.local/share/lean-ctx/x; rm -rf ${p%/*}",
        "p=$(gh api x); rm -rf ${p%/*}",
        "p=$(gh api x); rm -rf o/${p%/*} ${p#*/}",
        "p=$(gh api x); gh pr view ${p#*/} -R o/${p%/*}",
        "p=$(gh api x); python3 x.py o/${p%/*} ${p#*/}",
        "p=a/3; q=$(gh api x); rm -rf ${p%${q}}",
        "p=a/3; rm -rf ${HOME%/}/.local/share/lean-ctx",
    ] {
        let err = gate(cmd).expect_err(cmd);
        assert!(err.contains("lean-ctx's own state"), "{cmd}: {err}");
    }
}

/// The refusal names the parameter expansion it could not work out, not
/// lean-ctx's state, and gives no file-reading hint for a program like gh.
#[test]
fn gh2320_refusal_names_the_parameter_expansion() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let err = gate("p=$(gh api x); gh pr view ${p#*/} -R o/${p%/*}").expect_err("refused");
    assert!(err.starts_with("[BLOCKED — DO NOT RETRY]"), "{err}");
    assert!(err.contains("the parameter expansion `${p#*/}`"), "{err}");
    assert!(
        !err.contains("runs a program on lean-ctx's own state"),
        "{err}"
    );
    assert!(!err.contains("To read the file"), "{err}");
    assert!(!err.contains(&state()), "{err}");
    assert_eq!(
        gate("p=$(gh api x); gh pr view ${p#*/} -R o/${p%/*}"),
        Err(err),
        "deterministic"
    );
}

/// A pattern with many stars on a long value is worked out in bounded time:
/// a check that backtracks over every star would hang the command.
#[test]
fn gh2320_many_star_pattern_is_bounded() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let value = "a".repeat(400);
    let cmd = format!("p={value}; gh pr view ${{p%*a*a*a*a*a*a*a*b}} -R o/${{p%a}}");
    let started = std::time::Instant::now();
    assert_eq!(gate(&cmd), Ok(()), "must run: {cmd}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}
