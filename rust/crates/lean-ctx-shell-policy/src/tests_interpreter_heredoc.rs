// SPDX-License-Identifier: Apache-2.0
//! GHSA-hqgc-cjh7-q3w4: a heredoc or here-string into an interpreter is
//! inline code, refused like `python3 -c` while inline scripts are not
//! allowed. A heredoc into a program that only reads data (`cat`) still runs.

use super::enforce_shell_allowlist;

const ALLOWLIST: &str = "echo,cat,python3,node,ruby,perl,bash,sh,env";

fn judged(commands: &[&'static str]) -> Vec<(&'static str, Result<(), String>)> {
    // An isolated config: the real one may allow inline scripts.
    let _data = lean_ctx::core::data_dir::isolated_data_dir();
    lean_ctx::test_env::set_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", ALLOWLIST);
    lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOW_INLINE_SCRIPTS");
    let results = commands
        .iter()
        .map(|cmd| {
            (
                *cmd,
                enforce_shell_allowlist(cmd).map_err(|e| e.message().to_owned()),
            )
        })
        .collect();
    lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE");
    results
}

#[test]
fn interpreter_heredocs_are_refused_as_inline_code() {
    let commands = [
        "python3 <<'EOF'\nimport os\nprint('X'+os.getcwd())\nEOF",
        "python3 <<EOF\nprint(1)\nEOF",
        "python3 - <<\"EOF\"\nprint(1)\nEOF",
        "python3 <<-EOF\n\tprint(1)\n\tEOF",
        "python3<<EOF\nprint(1)\nEOF",
        "python3 0<<EOF\nprint(1)\nEOF",
        "/usr/bin/python3 <<EOF\nprint(1)\nEOF",
        "env python3 <<EOF\nprint(1)\nEOF",
        "node <<'JS'\nconsole.log(1)\nJS",
        "ruby <<EOF\nputs 1\nEOF",
        "perl <<EOF\nprint 1\nEOF",
        "bash <<'SH'\nid\nSH",
        "sh -s <<EOF\nid\nEOF",
        "python3 <<<'print(1)'",
        "python3 <<EOF\nprint(1)\nEOF\necho done",
        "echo hi && python3 <<EOF\nprint(1)\nEOF",
    ];
    for (cmd, result) in judged(&commands) {
        let message = result.expect_err(cmd);
        assert!(
            message.contains("BLOCKED"),
            "refused as a policy block: {cmd:?} -> {message}"
        );
    }
}

#[test]
fn heredocs_into_data_readers_still_run() {
    let commands = [
        "cat <<'EOF'\nimport os\nprint(1)\nEOF",
        "cat <<EOF\nhello\nEOF",
        "cat <<-EOF\n\thello\n\tEOF",
        "echo start && cat <<'EOF'\nx\nEOF",
    ];
    for (cmd, result) in judged(&commands) {
        assert!(result.is_ok(), "{cmd:?} -> {result:?}");
    }
}
