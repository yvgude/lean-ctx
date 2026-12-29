// SPDX-License-Identifier: Apache-2.0
//! #2319: a word whose value comes from a command substitution
//! (`d=$(echo /tmp); ls $d/*.go`) stands for lean-ctx's data directory in
//! the agent records check, which fails closed. The refusal stays, but it
//! named that directory as if the command had written it and told the
//! agent to use `ctx_agent`. It now names the word as written and says its
//! value could not be determined. A command that names the records itself
//! keeps the records message.

use super::*;

const REPRO: &str = "d=$(echo /tmp); ls $d/*.go";

fn refusal(cmd: &str) -> String {
    check_unconditional_blocked_only(cmd)
        .expect_err("must stay refused")
        .to_string()
}

#[test]
fn gh2319_unresolved_word_is_named_as_written() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let err = refusal(REPRO);
    assert!(err.starts_with("[BLOCKED — DO NOT RETRY]"), "{err}");
    assert!(err.contains("`$d/*.go`"), "{err}");
    assert!(err.contains("could not be determined"), "{err}");
    assert!(err.contains("command substitution"), "{err}");
    assert!(!err.contains("ctx_agent"), "{err}");
    assert!(!err.contains("lean-ctx/"), "{err}");
    let data = lean_ctx::core::paths::data_dir_read_only().expect("data dir");
    assert!(!err.contains(&data.display().to_string()), "{err}");
    if let Some(home) = lean_ctx::core::config::shell_policy::real_user_home() {
        assert!(!err.contains(&home.display().to_string()), "{err}");
    }
    // Deterministic: the same line gives the same text.
    assert_eq!(err, refusal(REPRO));
}

/// #2374: a line that never names the records is refused for its unknown
/// value, not for reading them; one that names them still is.
#[test]
fn gh2374_run_time_value_is_named_as_the_reason() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let cmd = "g=$(echo /tmp); grep -rn \"x\" $g/*.go";
    let err = refusal(cmd);
    assert!(err.contains("could not be determined"), "{err}");
    assert!(!err.contains("ctx_agent"), "{err}");
    assert!(check_unconditional_blocked_only("g=/tmp; grep -rn \"x\" $g/impl/*.go").is_ok());
    let data = lean_ctx::core::paths::data_dir_read_only().expect("data dir");
    // An unquoted `\` is an escape, also in a Windows path.
    let data = data.display().to_string().replace('\\', "/");
    let named = format!("g=$(echo x); cat {data}/agents/$g");
    assert!(refusal(&named).contains("ctx_agent"));
}

#[test]
fn gh2319_unresolved_word_with_an_allowlist() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let err = check_all_segments(REPRO, &allow(&["ls", "echo"]))
        .expect_err("must stay refused")
        .to_string();
    assert!(err.contains("`$d/*.go`"), "{err}");
    assert!(!err.contains("ctx_agent"), "{err}");
}

#[test]
fn gh2319_literal_values_run() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    for cmd in ["d=/tmp; ls $d/*.go", "ls /tmp/*.go"] {
        let bare = check_unconditional_blocked_only(cmd);
        assert!(bare.is_ok(), "must run: {cmd}: {bare:?}");
        let listed = check_all_segments(cmd, &allow(&["ls"]));
        assert!(
            listed.is_ok(),
            "must run with an allowlist: {cmd}: {listed:?}"
        );
    }
}

/// Unix only: a Windows data dir spells `\` separators, which POSIX
/// shell text reads as escapes, so the literal path never reaches the check.
#[cfg(unix)]
#[test]
fn gh2319_literal_records_read_keeps_the_records_message() {
    let _lock = lean_ctx::core::data_dir::test_env_lock();
    let records = lean_ctx::core::paths::data_dir_read_only()
        .expect("data dir")
        .join("agents");
    let cmd = format!("cat {}/directives.json", records.display());
    let err = refusal(&cmd);
    assert!(err.contains("names lean-ctx's agent records"), "{err}");
    assert!(err.contains("ctx_agent"), "{err}");
    assert!(!err.contains("could not be determined"), "{err}");
}
