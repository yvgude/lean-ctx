// SPDX-License-Identifier: Apache-2.0
//! Which process may refresh the installed hooks when it merely starts.
//!
//! An MCP server start brings hook entries up to date after a package-manager
//! upgrade. Any other build that starts (a test binary, a renamed copy, a
//! worktree build) must not take the registration over: `LEAN_CTX_*`
//! directories isolate LeanCTX's own state, but the agent configs belong to the
//! real `HOME`. Changing which binary is registered is left to `init`, `setup`
//! and `update`.

use std::path::{Path, PathBuf};

use lean_ctx::core::portable_binary;

/// Whether this process is the installed LeanCTX of the current home.
pub fn may_refresh_at_start() -> bool {
    let Ok(running) = std::env::current_exe() else {
        return false;
    };
    // A test harness never does, whatever it would register.
    if portable_binary::is_transient_build_binary(&running.to_string_lossy()) {
        return false;
    }
    // An explicit `hook_binary` names the registration, whoever writes it.
    if portable_binary::hook_binary_override().is_some() {
        return true;
    }
    let Some(home) = lean_ctx::core::home::resolve_home_dir() else {
        return false;
    };
    let binary = super::resolve_binary_path();
    let allowed = is_installed_binary(
        &running,
        &binary,
        &registered_programs(&home),
        &portable_binary::path_dirs(),
    );
    if !allowed {
        tracing::debug!(
            "hook refresh skipped: {binary} is not the registered lean-ctx; \
             run `lean-ctx setup` with it to register it"
        );
    }
    allowed
}

/// The decision behind [`may_refresh_at_start`].
///
/// `binary` is what a refresh would register. For a build in a cargo directory
/// that is the installed copy on `PATH`, so `running` must be that same file.
///
/// A registration that still exists on disk decides: `binary` must be it. When
/// it is gone (a versioned directory removed by an upgrade), is a bare
/// `lean-ctx`, or names several builds, the `lean-ctx` a shell finds on `PATH`
/// decides. Without one (a GUI host's minimal `PATH`) only a file really named
/// `lean-ctx` may heal a dead registration.
fn is_installed_binary(
    running: &Path,
    binary: &str,
    registered: &[String],
    path_dirs: &[PathBuf],
) -> bool {
    let Ok(target) = std::fs::canonicalize(running) else {
        return false;
    };
    if !portable_binary::launcher_runs(Path::new(binary), &target) {
        return false;
    }
    let bash_form = super::to_bash_compatible_path(binary);
    let runs_us = |program: &str| {
        program == binary
            || program == bash_form
            || portable_binary::launcher_runs(Path::new(program), &target)
    };
    let mut live = registered
        .iter()
        .filter(|p| runs_us(p) || (Path::new(p).is_absolute() && Path::new(p).is_file()))
        .peekable();
    let registered_somewhere = live.peek().is_some();
    let (ours, others): (Vec<_>, Vec<_>) = live.partition(|p| runs_us(p));
    if !ours.is_empty() && others.is_empty() {
        return true;
    }
    if ours.is_empty() && registered_somewhere {
        return false;
    }
    match portable_binary::launchers_on_path(path_dirs).first() {
        Some(launcher) => portable_binary::launcher_runs(launcher, &target),
        None => !registered_somewhere && has_install_name(binary),
    }
}

/// True for a file called `lean-ctx`, the name every installer uses.
fn has_install_name(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name.eq_ignore_ascii_case("lean-ctx") || name.eq_ignore_ascii_case("lean-ctx.exe")
}

/// The LeanCTX programs the JSON hook configs under `home` run. Builds under
/// another name are left out: they only got there by starting.
fn registered_programs(home: &Path) -> Vec<String> {
    let codex = lean_ctx::core::home::resolve_codex_dir().unwrap_or_else(|| home.join(".codex"));
    let mut programs = Vec::new();
    for path in [
        lean_ctx::core::editor_registry::claude_state_dir(home).join("settings.json"),
        lean_ctx::core::editor_registry::codebuddy_state_dir(home).join("settings.json"),
        home.join(".cursor/hooks.json"),
        home.join(".gemini/settings.json"),
        codex.join("hooks.json"),
    ] {
        collect_programs(
            &lean_ctx::core::governor_hosts::load_json(&path)["hooks"],
            &mut programs,
        );
    }
    programs
}

fn collect_programs(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(object) => {
            if let Some((program, _)) = super::hook_command_line(value)
                .as_deref()
                .and_then(|line| line.rsplit_once(" hook "))
            {
                let program = program.trim().trim_matches(['"', '\'']);
                if has_install_name(program) && !out.iter().any(|p| p == program) {
                    out.push(program.to_string());
                }
            }
            object.values().for_each(|v| collect_programs(v, out));
        }
        serde_json::Value::Array(array) => array.iter().for_each(|v| collect_programs(v, out)),
        _ => {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A started build refreshes the hooks only when it is the registered one,
    /// or when the registration is dead and `PATH` names it.
    #[test]
    fn only_the_installed_binary_refreshes_at_start() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |rel: &str| {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"\x7fELF").unwrap();
            path.to_string_lossy().into_owned()
        };
        let installed = file("bin/lean-ctx");
        let worktree = file("wt/target/release/lean-ctx");
        let renamed = file("tmp/lean-ctx-test");
        let gone = tmp.path().join("Cellar/1/lean-ctx").display().to_string();
        let bare = "lean-ctx".to_string();
        let on_path = [tmp.path().join("bin")];

        for (name, binary, registered, path, expected) in [
            ("registered", &installed, vec![&installed], &[][..], true),
            ("renamed", &renamed, vec![&installed], &[][..], false),
            ("other build", &worktree, vec![&installed], &[][..], false),
            (
                "other build, bare",
                &worktree,
                vec![&bare],
                &on_path[..],
                false,
            ),
            ("upgrade heals", &installed, vec![&gone], &on_path[..], true),
            ("upgrade, no PATH", &installed, vec![&gone], &[][..], true),
            ("renamed, dead entry", &renamed, vec![&gone], &[][..], false),
            (
                "explicit choice off PATH",
                &worktree,
                vec![&worktree],
                &on_path[..],
                true,
            ),
            (
                "two, PATH wins",
                &installed,
                vec![&worktree, &installed],
                &on_path[..],
                true,
            ),
            (
                "two, not on PATH",
                &worktree,
                vec![&worktree, &installed],
                &on_path[..],
                false,
            ),
        ] {
            let registered: Vec<String> = registered.into_iter().cloned().collect();
            assert_eq!(
                is_installed_binary(Path::new(binary), binary, &registered, path),
                expected,
                "{name}"
            );
        }
        // A cargo build resolves to the installed copy but is not it.
        assert!(!is_installed_binary(
            Path::new(&worktree),
            &installed,
            std::slice::from_ref(&installed),
            &on_path,
        ));
    }
}
