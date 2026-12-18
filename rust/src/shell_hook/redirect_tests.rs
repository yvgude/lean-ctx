// SPDX-License-Identifier: Apache-2.0
//! The #2344 redirect tests: the generated zshenv/bashenv block keeps the
//! invocation (positional arguments, `$0`, the started shell).

use super::tests::test_stamp;
use super::*;

#[test]
fn zsh_redirect_requires_no_positional_args_and_default_argzero() {
    let block = redirect_block(RedirectShell::Zsh, "true");
    let exec_pos = block.find("exec lean-ctx").unwrap();
    let args_pos = block
        .find(r#"[[ $# -eq 0 && "${ZSH_ARGZERO:t}" == zsh ]]"#)
        .expect("zsh block must require $# == 0 and the default $0");
    assert!(args_pos < exec_pos);
    let shell_pos = block
        .find(r#"export LEAN_CTX_SHELL="$ZSH_ARGZERO""#)
        .expect("zsh block must keep the started zsh");
    assert!(shell_pos < exec_pos);
    assert!(block.contains(r#"exec lean-ctx -c "$ZSH_EXECUTION_STRING""#));
    assert!(!block.contains("DEBUG"), "zsh needs no deferred trap");
}

#[test]
fn bash_redirect_defers_to_first_command_and_keeps_bash() {
    let block = redirect_block(RedirectShell::Bash, "true");
    let exec_pos = block.find("exec lean-ctx").unwrap();
    for guard in [
        r#"[[ "$1" -eq 0 && "${2##*/}" == bash ]] || return 0"#,
        r#"[[ "${BASHPID:-$$}" == "$$" ]] || return 0"#,
        r#"[[ "$(command -v -- "$2")" == "$BASH" ]] || return 0"#,
        r#"[[ -n "$3" && "$__lc_cmd" == "$3"* ]] || return 0"#,
        r#"export LEAN_CTX_SHELL="$2""#,
    ] {
        let pos = block
            .find(guard)
            .unwrap_or_else(|| panic!("bash block must contain {guard:?}:\n{block}"));
        assert!(pos < exec_pos, "{guard:?} must precede the exec");
    }
    assert!(block.contains(r#"exec lean-ctx -c "$BASH_EXECUTION_STRING""#));
    assert!(block.contains(
        r#"trap 'trap - DEBUG; __lean_ctx_redirect "$#" "$0" "$BASH_COMMAND"; unset -f __lean_ctx_redirect' DEBUG"#
    ));
}

/// Upgrade path: `setup`/`update` replace a block an older build wrote
/// (the unguarded #2344 redirect) with the current one, once; the user's
/// own lines stay (`marked_block::upsert` re-appends the block).
#[test]
fn install_replaces_pre_2344_block_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let old = format!(
        "export A=1\n{MARKER_START}\nif [[ -n \"$ZSH_EXECUTION_STRING\" ]]; then\n  exec lean-ctx -c \"$ZSH_EXECUTION_STRING\"\nfi\n{MARKER_END}\nexport B=2\n"
    );
    std::fs::write(tmp.path().join(".zshenv"), old).unwrap();
    install_zshenv(tmp.path(), true, Style::Auto, &test_stamp());
    install_zshenv(tmp.path(), true, Style::Auto, &test_stamp());
    let body = std::fs::read_to_string(tmp.path().join(".zshenv")).unwrap();
    assert_eq!(body.matches(MARKER_START).count(), 1, "{body}");
    assert_eq!(body.matches("exec lean-ctx").count(), 1, "{body}");
    assert!(body.contains(r#"[[ $# -eq 0 && "${ZSH_ARGZERO:t}" == zsh ]]"#));
    assert!(body.starts_with("export A=1\n"), "{body}");
    assert!(body.contains("\nexport B=2\n"), "{body}");
    assert!(!body.contains("if [[ -n \"$ZSH_EXECUTION_STRING\" ]]; then"));
}

/// Real-shell checks: run zsh/bash with the generated block as their env
/// file, an agent variable set, and a fake `lean-ctx` on `PATH` that
/// reports what it was asked to run instead of running it.
#[cfg(unix)]
mod real_shell {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let fake = bin.join("lean-ctx");
            std::fs::write(
                &fake,
                "#!/bin/sh\nprintf 'REDIRECT shell=[%s] cmd=[%s]\\n' \"$LEAN_CTX_SHELL\" \"$2\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
            install_zshenv(dir.path(), true, Style::Inline, &test_stamp());
            install_bashenv(dir.path(), true, Style::Inline, &test_stamp());
            Self { dir }
        }

        fn run(&self, shell: &str, args: &[&str]) -> String {
            let path = format!(
                "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                self.dir.path().join("bin").display()
            );
            let out = Command::new(shell)
                .args(args)
                .env_clear()
                // bash 3.2 skips BASH_ENV entirely without SHLVL.
                .env("SHLVL", "1")
                .env("PATH", path)
                .env("HOME", self.dir.path())
                .env("ZDOTDIR", self.dir.path())
                .env("BASH_ENV", self.dir.path().join(".bashenv"))
                .env("CLAUDECODE", "1")
                .current_dir(self.dir.path())
                .output()
                .unwrap();
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            text
        }
    }

    fn find(shell: &str) -> Option<&'static str> {
        let candidates: &[&'static str] = match shell {
            "zsh" => &["/bin/zsh", "/usr/bin/zsh"],
            _ => &["/bin/bash", "/usr/bin/bash"],
        };
        candidates.iter().copied().find(|p| Path::new(p).exists())
    }

    const PRINT: &str = r#"echo "[$0] [$1] [$2]""#;

    #[test]
    fn zsh_keeps_positional_args() {
        let Some(zsh) = find("zsh") else { return };
        let fx = Fixture::new();
        let out = fx.run(zsh, &["-c", PRINT, "arg0", "one", "two"]);
        assert_eq!(out, "[arg0] [one] [two]\n");
    }

    #[test]
    fn zsh_keeps_explicit_argzero() {
        let Some(zsh) = find("zsh") else { return };
        let fx = Fixture::new();
        let out = fx.run(zsh, &["-c", PRINT, "sh"]);
        assert_eq!(out, "[sh] [] []\n");
    }

    #[test]
    fn zsh_without_args_still_redirects_to_the_same_zsh() {
        let Some(zsh) = find("zsh") else { return };
        let fx = Fixture::new();
        let out = fx.run(zsh, &["-c", PRINT]);
        assert_eq!(out, format!("REDIRECT shell=[{zsh}] cmd=[{PRINT}]\n"));
    }

    #[test]
    fn bash_keeps_positional_args() {
        let Some(bash) = find("bash") else { return };
        let fx = Fixture::new();
        let out = fx.run(bash, &["-c", PRINT, "arg0", "one", "two"]);
        assert_eq!(out, "[arg0] [one] [two]\n");
        let out = fx.run(bash, &["-c", PRINT, "sh"]);
        assert_eq!(out, "[sh] [] []\n");
    }

    #[test]
    fn bash_without_args_still_redirects_to_the_same_bash() {
        let Some(bash) = find("bash") else { return };
        let fx = Fixture::new();
        let out = fx.run(bash, &["-c", PRINT]);
        assert_eq!(out, format!("REDIRECT shell=[{bash}] cmd=[{PRINT}]\n"));
        // Leading whitespace and compound commands still redirect.
        let out = fx.run(bash, &["-c", "  for i in 1; do echo $i; done"]);
        assert_eq!(
            out,
            format!("REDIRECT shell=[{bash}] cmd=[  for i in 1; do echo $i; done]\n")
        );
    }

    #[test]
    fn bash_never_reruns_a_command_that_already_started() {
        let Some(bash) = find("bash") else { return };
        let fx = Fixture::new();
        // A leading subshell runs before any trap fires; re-running the
        // string would run it twice, so the redirect must stand down.
        let out = fx.run(bash, &["-c", "(echo first); echo second"]);
        assert_eq!(out, "first\nsecond\n");
        // The one-shot trap and helper leave no trace in the command.
        let out = fx.run(
            bash,
            &[
                "-c",
                "trap -p DEBUG; type __lean_ctx_redirect >/dev/null 2>&1 || echo gone",
                "x",
            ],
        );
        assert_eq!(out, "gone\n");
    }

    #[test]
    fn redirect_stands_down_without_agent_marker() {
        let Some(bash) = find("bash") else { return };
        let fx = Fixture::new();
        let out = Command::new(bash)
            .args(["-c", PRINT])
            .env_clear()
            .env("SHLVL", "1")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", fx.dir.path().join("bin").display()),
            )
            .env("BASH_ENV", fx.dir.path().join(".bashenv"))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("[{bash}] [] []\n")
        );
    }
}
