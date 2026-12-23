// SPDX-License-Identifier: Apache-2.0
use super::*;

#[cfg(not(feature = "no-jail"))]
#[test]
fn rejects_path_outside_root() {
    // Hermetic config (empty data dir => jail on) so a parallel test that
    // flips `path_jail` cannot leak into this enforcement check. The guard
    // holds the global test_env_lock, which also serializes against every
    // `LEAN_CTX_ALLOW_PATH` mutation (all of them go through that lock).
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(root.join("a.txt"), "ok").unwrap();
    std::fs::write(other.join("b.txt"), "no").unwrap();

    let ok = jail_path(&root.join("a.txt"), &root);
    assert!(ok.is_ok());

    let bad = jail_path(&other.join("b.txt"), &root);
    assert!(bad.is_err());
}

/// #475: a configured read-only root is readable but never writable. Reads
/// resolve (the root joins the allow-list like an extra_root), while the
/// single write choke point `enforce_writable` default-denies every write
/// inside it — including a not-yet-existing file, which inherits the
/// directory's read-only status. `isolated_data_dir` holds `test_env_lock`,
/// serialising the `LEAN_CTX_READ_ONLY_ROOTS` mutation against other tests.
#[cfg(not(feature = "no-jail"))]
#[test]
fn read_only_roots_deny_writes_but_allow_reads() {
    // `isolated_data_dir` already holds `test_env_lock` for its lifetime —
    // taking it again here would self-deadlock on a non-reentrant Mutex.
    let _iso = crate::core::data_dir::isolated_data_dir();

    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let refrepo = tmp.path().join("refrepo");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(refrepo.join("sub")).unwrap();
    std::fs::write(refrepo.join("lib.rs"), "pub fn x() {}\n").unwrap();

    // Canonicalize the configured root the same (symlink-resolving) way the
    // guard does, so macOS /var → /private/var can't defeat the prefix match.
    let ro_canon = canonicalize_secure(&refrepo);
    crate::test_env::set_var(
        "LEAN_CTX_READ_ONLY_ROOTS",
        ro_canon.to_string_lossy().as_ref(),
    );

    let existing = refrepo.join("lib.rs");
    let new_file = refrepo.join("sub").join("new.rs");
    let proj_file = project.join("main.rs");

    // Capture every decision while the env is live (it is cleared below).
    let read_existing = jail_path(&existing, &project);
    let deny_existing = enforce_writable(&existing);
    let deny_new = enforce_writable(&new_file);
    let allow_project = enforce_writable(&proj_file);
    let ro_existing = is_read_only_path(&existing);
    let ro_project = is_read_only_path(&proj_file);

    crate::test_env::remove_var("LEAN_CTX_READ_ONLY_ROOTS");

    assert!(
        deny_existing.is_err(),
        "write to an existing file in a read-only root must be denied"
    );
    assert!(
        deny_new.is_err(),
        "creating a new file in a read-only root must be denied"
    );
    assert!(
        allow_project.is_ok(),
        "writes into the project root must stay allowed: {allow_project:?}"
    );
    assert!(
        read_existing.is_ok(),
        "reads inside a read-only root must resolve (read allow-list): {read_existing:?}"
    );
    assert!(ro_existing, "the file is inside the read-only root");
    assert!(!ro_project, "the project file is not read-only");
}

/// #406 regression: a long-lived process (the MCP server) must honor
/// `path_jail = false` written to config after startup. The config cache is
/// now keyed on content, so even an edit that preserves the file mtime takes
/// effect — a path outside the jail root is accepted once the flag flips.
/// (With the former mtime-only cache the stale `None` kept the jail on.)
#[cfg(not(feature = "no-jail"))]
#[test]
fn honors_path_jail_false_after_mtime_preserving_edit() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    let cfg_path = crate::core::config::Config::path().unwrap();
    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "x").unwrap();

    // Warm the config cache with the jail on (no path_jail key).
    std::fs::write(&cfg_path, "# jail on\n").unwrap();
    let mtime0 = std::fs::metadata(&cfg_path).unwrap().modified().unwrap();
    assert_eq!(crate::core::config::Config::load().path_jail, None);

    // Flip path_jail=false but restore the original mtime, so any mtime-only
    // cache would keep serving the stale jail-on value.
    std::fs::write(&cfg_path, "path_jail = false\n").unwrap();
    filetime::set_file_mtime(&cfg_path, filetime::FileTime::from_system_time(mtime0)).unwrap();

    assert!(
        jail_path(&secret, &root).is_ok(),
        "path_jail=false must take effect without a fresh process (#406)"
    );
}

#[test]
fn allows_nonexistent_child_under_root() {
    // jail_path reads the protected-session env, which the macOS
    // protected_store tests set process-wide under this lock.
    let _env = crate::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "ok").unwrap();

    let p = root.join("new").join("file.txt");
    let ok = jail_path(&p, &root).unwrap();
    assert!(ok.to_string_lossy().contains("file.txt"));
}

#[cfg(not(feature = "no-jail"))]
#[test]
fn relative_candidate_resolves_against_root_not_cwd() {
    // Regression: in the daemon (CWD != project) a relative graph path like
    // `sub/file.rs` must resolve under the jail root, not the process CWD.
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("file.rs"), "ok").unwrap();

    let jailed = jail_path(Path::new("sub/file.rs"), &root)
        .expect("relative candidate should resolve under the jail root");
    assert!(jailed.ends_with("sub/file.rs"));
    assert!(
        is_under_prefix(&canonicalize_or_self(&jailed), &canonicalize_or_self(&root)),
        "resolved path must live under the jail root: {jailed:?}"
    );
}

/// The same with the jail off: `path_jail = false` (or the `no-jail` build)
/// returned the relative path as given, so callers opened it against the
/// process CWD.
#[test]
fn relative_candidate_resolves_against_root_with_the_jail_off() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    let cfg_path = crate::core::config::Config::path().unwrap();
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(&cfg_path, "path_jail = false\n").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("file.rs"), "ok").unwrap();

    let resolved = jail_path(Path::new("sub/file.rs"), &root).unwrap();

    assert_eq!(
        resolved,
        canonicalize_or_self(&root.join("sub").join("file.rs"))
    );
}

#[test]
fn ide_allow_dirs_are_registry_derived_and_skip_home() {
    use crate::core::editor_registry::{ConfigType, EditorTarget};

    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    // VS Code keeps its config outside a dotfile dir — the old hard-coded
    // list missed this entirely.
    std::fs::create_dir_all(h.join("Library/Application Support/Code/User")).unwrap();
    std::fs::create_dir_all(h.join(".cursor")).unwrap();

    let targets = vec![
        EditorTarget {
            name: "VS Code",
            agent_key: "vscode".into(),
            config_path: h.join("Library/Application Support/Code/User/mcp.json"),
            detect_path: h.join("Library/Application Support/Code"),
            config_type: ConfigType::VsCodeMcp,
        },
        EditorTarget {
            name: "Cursor",
            agent_key: "cursor".into(),
            config_path: h.join(".cursor/mcp.json"),
            detect_path: h.join(".cursor"),
            config_type: ConfigType::McpJson,
        },
        // A $HOME-level config file: its parent is $HOME and must be skipped.
        EditorTarget {
            name: "Claude Code",
            agent_key: "claude".into(),
            config_path: h.join(".claude.json"),
            detect_path: h.join(".no-such-dir"),
            config_type: ConfigType::McpJson,
        },
    ];

    let mut out = Vec::new();
    collect_ide_allow_dirs(h, &targets, &mut out);

    assert!(
        out.iter().any(|p| p.ends_with("Code/User")),
        "non-dotfile VS Code dir must be covered: {out:?}"
    );
    assert!(out.iter().any(|p| p.ends_with(".cursor")), "{out:?}");
    let home_canon = canonicalize_secure(h);
    assert!(
        !out.contains(&home_canon),
        "must never widen the jail to $HOME: {out:?}"
    );
}

// P0-10 (#422): foreign editor config dirs are opt-in. lean-ctx's own state
// dir is added by the caller via the data_dir root, NOT by `home_allow_dirs`,
// so the default home allow-list is empty and `~/.lean-ctx` (not an editor)
// never appears here.
#[test]
fn ide_config_dirs_are_excluded_by_default() {
    let home = tempfile::tempdir().unwrap();
    for d in [".lean-ctx", ".cursor", ".codex"] {
        std::fs::create_dir_all(home.path().join(d)).unwrap();
    }

    let denied = home_allow_dirs(home.path(), false);
    assert!(
        denied.is_empty(),
        "foreign editor dirs must stay jailed by default: {denied:?}"
    );

    // Opt-in exposes the editor dirs that actually exist under this home.
    // Entries are registry-derived (foreign real-$HOME paths are filtered out
    // by the in-home guard), so the result stays hermetic — and `~/.lean-ctx`
    // is never added here because it is not an editor.
    let allowed = home_allow_dirs(home.path(), true);
    assert!(
        allowed.iter().any(|p| p.ends_with(".cursor")),
        "opt-in must expose editor dirs: {allowed:?}"
    );
    assert!(
        !allowed.iter().any(|p| p.ends_with(".lean-ctx")),
        "lean-ctx's own dir is covered by the data_dir root, not home_allow_dirs: {allowed:?}"
    );
}

#[test]
fn canonicalize_or_self_strips_verbatim() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("project");
    std::fs::create_dir_all(&dir).unwrap();

    let result = canonicalize_or_self(&dir);
    let s = result.to_string_lossy();
    assert!(
        !s.starts_with(r"\\?\"),
        "canonicalize_or_self should strip verbatim prefix, got: {s}"
    );
}

#[test]
fn jail_path_accepts_same_dir_different_format() {
    let _env = crate::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file.rs"), "ok").unwrap();

    let result = jail_path(&root.join("file.rs"), &root);
    assert!(result.is_ok(), "same dir should be accepted: {result:?}");
}

#[cfg(not(feature = "no-jail"))]
#[test]
fn error_message_contains_escape_info() {
    // isolated_data_dir holds the global test_env_lock, serializing this
    // against any parallel `LEAN_CTX_ALLOW_PATH="/"` mutation.
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("b.txt"), "no").unwrap();

    let err = jail_path(&other.join("b.txt"), &root).unwrap_err();
    assert!(
        err.to_string().contains("path escapes project root"),
        "error should mention escape: {err}"
    );
}

// GH #887: over MCP (meta hints gated off) the rejection was bare, so
// agents shelled out to work around the jail instead of widening it via
// config. The agent-visible error must name the sanctioned config keys.
#[cfg(not(feature = "no-jail"))]
#[test]
fn escape_error_names_config_keys_without_meta() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    crate::test_env::remove_var("LEAN_CTX_META");
    crate::test_env::remove_var("LEAN_CTX_DIAGNOSTICS");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("b.txt"), "no").unwrap();

    let err = jail_path(&other.join("b.txt"), &root).unwrap_err();
    let msg = err.to_string();
    // One command that resolves it without a restart — never "open a new
    // IDE window" or an env var the running server cannot see.
    assert!(
        msg.contains("lean-ctx allow-path") && msg.contains("no restart"),
        "agent-visible escape error should hint at resolution: {msg}"
    );
    assert!(msg.contains("do not retry"), "{msg}");
    assert!(!msg.contains("LEAN_CTX_EXTRA_ROOTS="), "{msg}");
}

// GH #392: config entries like "$HOME/code" or "~/code" were taken
// literally and never matched.
#[test]
fn expand_user_path_expands_tilde_and_vars() {
    let _env_lock = crate::core::data_dir::test_env_lock();
    let home = dirs::home_dir().expect("home dir");
    // `$HOME` is the variable when it is set — on Windows `dirs::home_dir`
    // ignores it (the profile folder), so the two can differ there; the
    // profile folder only stands in for an unset `$HOME`.
    let env_home = std::env::var_os("HOME").map_or_else(|| home.clone(), PathBuf::from);
    let env_home_s = env_home.to_string_lossy().to_string();

    assert_eq!(expand_user_path("~"), home);
    assert_eq!(expand_user_path("~/code"), home.join("code"));
    assert_eq!(expand_user_path("$HOME/code"), env_home.join("code"));
    assert_eq!(expand_user_path("${HOME}/code"), env_home.join("code"));
    // Multiple variables in one entry.
    crate::test_env::set_var("LEAN_CTX_TEST_SUB", "sub");
    assert_eq!(
        expand_user_path("$HOME/$LEAN_CTX_TEST_SUB/x"),
        PathBuf::from(format!("{env_home_s}/sub/x"))
    );
    crate::test_env::remove_var("LEAN_CTX_TEST_SUB");
    // Absolute paths pass through untouched.
    assert_eq!(expand_user_path("/etc"), PathBuf::from("/etc"));
}

#[cfg(windows)]
#[test]
fn expand_user_path_home_falls_back_when_env_is_unset() {
    let _env_lock = crate::core::data_dir::test_env_lock();
    let expected_home = dirs::home_dir().expect("home dir");
    let previous_home = std::env::var_os("HOME");

    struct RestoreHome(Option<std::ffi::OsString>);

    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::test_env::set_var("HOME", value),
                None => crate::test_env::remove_var("HOME"),
            }
        }
    }

    let _restore_home = RestoreHome(previous_home);
    crate::test_env::remove_var("HOME");

    assert_eq!(std::env::var_os("HOME"), None);
    assert_eq!(expand_user_path("$HOME/code"), expected_home.join("code"));
    assert_eq!(expand_user_path("${HOME}/code"), expected_home.join("code"));
}

#[test]
fn expand_user_path_leaves_unset_vars_verbatim() {
    let _env_lock = crate::core::data_dir::test_env_lock();
    crate::test_env::remove_var("LEAN_CTX_TEST_UNSET_VAR");
    let p = expand_user_path("$LEAN_CTX_TEST_UNSET_VAR/code");
    assert_eq!(p, PathBuf::from("$LEAN_CTX_TEST_UNSET_VAR/code"));
}

// GH #392: `allow_paths = ["/"]` (via the same env-var channel) must grant
// access to any absolute path — "/" is a prefix of everything.
//
// Env-mutating tests here hold the process-global
// `data_dir::test_env_lock()` (directly, or via `isolated_data_dir()`
// which wraps it) — NOT a module-local mutex. test_env's SAFETY contract
// says *all* test env mutation serializes through that one lock; a local
// lock only serializes this module against itself, so e.g.
// `artifacts::external_corpus_requires_allow_list` (which holds the
// global lock) could observe this test's `LEAN_CTX_ALLOW_PATH="/"` and
// fail its jail-rejection assert (the pre-existing parallel-run flake
// reported in #695).
#[cfg(unix)]
#[test]
fn allow_path_root_slash_permits_everything() {
    let _guard = crate::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("b.txt"), "allowed").unwrap();

    crate::test_env::set_var("LEAN_CTX_ALLOW_PATH", "/");
    let result = jail_path(&other.join("b.txt"), &root);
    crate::test_env::remove_var("LEAN_CTX_ALLOW_PATH");

    assert!(result.is_ok(), "allow path '/' must permit all: {result:?}");
}

// Finding 3 (GH security audit): env-channel jail relaxations must be
// detectable so startup + doctor can surface them loudly.
#[test]
fn active_relaxations_detects_allow_path_env() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    crate::test_env::remove_var("LEAN_CTX_EXTRA_ROOTS");
    crate::test_env::remove_var("LEAN_CTX_ALLOW_IDE_DIRS");
    crate::test_env::set_var("LEAN_CTX_ALLOW_PATH", "/tmp");

    let relaxed = active_relaxations();

    crate::test_env::remove_var("LEAN_CTX_ALLOW_PATH");

    assert!(
        relaxed.iter().any(|r| r.source == "LEAN_CTX_ALLOW_PATH"),
        "LEAN_CTX_ALLOW_PATH must be reported as a jail relaxation: {relaxed:?}"
    );
}

#[cfg(not(feature = "no-jail"))]
#[test]
fn active_relaxations_empty_when_jail_intact() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    for var in [
        "LEAN_CTX_ALLOW_PATH",
        "LCTX_ALLOW_PATH",
        "LEAN_CTX_EXTRA_ROOTS",
        "LEAN_CTX_ALLOW_IDE_DIRS",
        "LEAN_CTX_PATH_JAIL_SCOPE",
    ] {
        crate::test_env::remove_var(var);
    }

    assert!(
        active_relaxations().is_empty(),
        "an intact jail (clean config, no relaxation env) must report no relaxations: {:?}",
        active_relaxations()
    );
}

#[test]
fn allow_path_env_permits_outside_root() {
    let _guard = crate::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("b.txt"), "allowed").unwrap();

    let canon = canonicalize_or_self(&other);
    crate::test_env::set_var("LEAN_CTX_ALLOW_PATH", canon.to_string_lossy().as_ref());
    let result = jail_path(&other.join("b.txt"), &root);
    crate::test_env::remove_var("LEAN_CTX_ALLOW_PATH");

    assert!(
        result.is_ok(),
        "LEAN_CTX_ALLOW_PATH should permit access: {result:?}"
    );
}

#[cfg(all(unix, not(feature = "no-jail")))]
#[test]
fn rejects_symlink_escape_on_unix() {
    use std::os::unix::fs::symlink;

    // isolated_data_dir holds the global test_env_lock — no parallel test
    // can set `LEAN_CTX_ALLOW_PATH="/"` and let this escape resolve.
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("secret.txt"), "no").unwrap();

    let link = root.join("link.txt");
    symlink(other.join("secret.txt"), &link).unwrap();

    let bad = jail_path(&link, &root);
    assert!(bad.is_err(), "symlink escape must be rejected: {bad:?}");
}

#[test]
fn rejects_null_byte_in_path() {
    let _env = crate::core::data_dir::test_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    let bad_path = PathBuf::from("file\0.txt");
    let result = jail_path(&bad_path, &root);
    assert!(result.is_err(), "null byte in path must be rejected");
    assert!(
        result.unwrap_err().to_string().contains("null byte"),
        "error must mention null byte"
    );
}

/// #403 Bug 1: an explicit path under a session-scoped `extra_root` (e.g. a
/// sibling git worktree from MCP `roots/list`) must resolve, while the same
/// path is rejected without it — and a path under *no* root is rejected even
/// when extra roots are present. Holds both env locks so neither a parallel
/// `path_jail` flip nor a `LEAN_CTX_ALLOW_PATH` mutation can leak in.
#[cfg(not(feature = "no-jail"))]
#[test]
fn extra_roots_permit_paths_outside_jail() {
    let _iso = crate::core::data_dir::isolated_data_dir();

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let worktree = tmp.path().join("worktree");
    let elsewhere = tmp.path().join("elsewhere");
    for d in [&root, &worktree, &elsewhere] {
        std::fs::create_dir_all(d).unwrap();
    }
    let in_worktree = worktree.join("a.txt");
    std::fs::write(&in_worktree, "x").unwrap();
    let outside = elsewhere.join("b.txt");
    std::fs::write(&outside, "y").unwrap();

    // Parity: with no extra roots, the worktree path escapes the jail.
    assert!(jail_path(&in_worktree, &root).is_err());
    assert!(jail_path_with_roots(&in_worktree, &root, &[]).is_err());

    // The session-scoped extra root permits it — via the slice alone, with
    // nothing in env/config.
    let extra = vec![worktree.to_string_lossy().to_string()];
    assert!(
        jail_path_with_roots(&in_worktree, &root, &extra).is_ok(),
        "path under a session extra_root must resolve (#403)"
    );

    // A path under neither the jail nor any extra root is still rejected.
    assert!(
        jail_path_with_roots(&outside, &root, &extra).is_err(),
        "paths outside ALL roots must still be rejected"
    );

    // Empty entries are ignored (no accidental allow-all).
    assert!(jail_path_with_roots(&outside, &root, &[String::new()]).is_err());
}

/// GH #1228: Claude Code auto-memory under `…/.claude/projects/<slug>/memory/`
/// must be readable/writable via ctx_* without a manual extra_roots edit.
#[cfg(not(feature = "no-jail"))]
#[test]
fn harness_auto_memory_path_is_allowed_without_extra_roots() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let old_home = std::env::var_os("HOME");
    crate::test_env::set_var("HOME", tmp.path());
    crate::test_env::remove_var("CLAUDE_CONFIG_DIR");
    // `dirs::home_dir()` ignores HOME on Windows (it asks the shell for the
    // profile folder), so name the harness config dir there instead.
    #[cfg(windows)]
    crate::test_env::set_var("CLAUDE_CONFIG_DIR", tmp.path().join(".claude"));
    let root = tmp.path().join("project");
    let memory = tmp
        .path()
        .join(".claude")
        .join("projects")
        .join("-tmp-project")
        .join("memory");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&memory).unwrap();
    let mem_file = memory.join("MEMORY.md");
    std::fs::write(&mem_file, "# index\n").unwrap();

    assert!(is_harness_auto_memory_path(&mem_file));
    assert!(is_harness_auto_memory_path(&memory));
    assert!(!is_harness_auto_memory_path(
        &tmp.path()
            .join(".claude")
            .join("projects")
            .join("-tmp-project")
            .join("session.jsonl")
    ));

    assert!(
        jail_path_with_roots(&mem_file, &root, &[]).is_ok(),
        "auto-memory file must pass PathJail without extra_roots"
    );

    // A look-alike `.claude/projects/<slug>/memory` outside the harness home
    // (a cloned repo, /tmp) is an ordinary path, not auto memory.
    let elsewhere = tempfile::tempdir().unwrap();
    let fake = elsewhere
        .path()
        .join(".claude/projects/-x/memory/MEMORY.md");
    std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
    std::fs::write(&fake, "x").unwrap();
    assert!(!is_harness_auto_memory_path(&fake));
    assert!(
        jail_path_with_roots(&fake, &root, &[]).is_err(),
        "look-alike memory dir outside ~ must stay jailed"
    );
    assert!(!is_harness_auto_memory_path(
        &memory.join("../../../../.ssh/id_ed25519")
    ));

    match old_home {
        Some(h) => crate::test_env::set_var("HOME", h),
        None => crate::test_env::remove_var("HOME"),
    }
    #[cfg(windows)]
    crate::test_env::remove_var("CLAUDE_CONFIG_DIR");
}

/// #820: lean-ctx state dir (tee files) is implicitly allowed by the jail.
#[test]
fn state_dir_tee_files_pass_jail() {
    let _lock = crate::core::data_dir::test_env_lock();
    let state = crate::core::paths::state_dir().expect("state_dir must be available");
    let tee_path = state.join("tee").join("some_command_deadbeef.log");
    // Use a root that is clearly NOT the state dir's parent
    let fake_root = std::env::temp_dir().join("pathjail_test_820_root");
    std::fs::create_dir_all(&fake_root).ok();
    // The tee path is outside the fake root, but the state dir allowance
    // should make it pass (the state dir itself exists on disk).
    let result = jail_path_with_roots(&tee_path, &fake_root, &[]);
    // If state_dir exists on disk (it does in dev), the path should be allowed.
    // If the tee file itself doesn't exist, canonicalize_existing_ancestor
    // resolves to the state_dir (which does exist) + remainder.
    if state.exists() {
        assert!(
            result.is_ok(),
            "tee-file path under lean-ctx state dir must be auto-allowed: {result:?}"
        );
    }
    std::fs::remove_dir_all(&fake_root).ok();
}

#[test]
fn detected_cache_hint_recognizes_go_cargo_python() {
    use std::path::Path;
    let go = detected_cache_hint(Path::new("/Users/x/go/pkg/mod/github.com/foo/bar/main.go"));
    assert!(go.is_some(), "Go module cache should be detected");
    assert!(go.unwrap().contains("Go module cache"));

    let cargo = detected_cache_hint(Path::new(
        "/home/x/.cargo/registry/src/crates.io/serde-1.0/lib.rs",
    ));
    assert!(cargo.is_some(), "Rust cargo registry should be detected");
    assert!(cargo.unwrap().contains("Rust crate registry"));

    let py = detected_cache_hint(Path::new(
        "/usr/lib/python3.12/site-packages/requests/api.py",
    ));
    assert!(py.is_some(), "Python site-packages should be detected");

    let normal = detected_cache_hint(Path::new("/home/x/projects/myapp/src/main.rs"));
    assert!(normal.is_none(), "Normal project path should not match");
}

#[test]
fn detect_cache_root_extracts_marker_dir() {
    let cases = [
        (
            "/Users/x/go/pkg/mod/github.com/foo/bar@v1.2.3/baz.go",
            "Go module cache",
            "/Users/x/go/pkg/mod",
        ),
        (
            "/home/u/.cargo/registry/src/index-abc/serde-1.0/src/lib.rs",
            "Rust crate registry",
            "/home/u/.cargo/registry",
        ),
        (
            "/opt/venv/lib/python3.12/site-packages/requests/api.py",
            "Python site-packages",
            "/opt/venv/lib/python3.12/site-packages",
        ),
        (
            "/w/app/node_modules/react/index.js",
            "Node modules",
            "/w/app/node_modules",
        ),
        (
            "/home/u/.pyenv/versions/3.12.4/lib/python3.12/json/__init__.py",
            "pyenv Python installations",
            "/home/u/.pyenv/versions",
        ),
    ];
    for (path, want_label, want_root) in cases {
        let (label, root) = detect_language_cache_root(Path::new(path))
            .unwrap_or_else(|| panic!("expected cache match for {path}"));
        assert_eq!(label, want_label, "label for {path}");
        assert_eq!(root, PathBuf::from(want_root), "root for {path}");
    }
    assert!(
        detect_language_cache_root(Path::new("/home/u/proj/src/main.rs")).is_none(),
        "a normal project path is not a cache"
    );
}

/// The core #899 guarantee: once a detected cache root is registered, a path
/// under it *reads* (jail resolves) but never *writes* (enforce_writable
/// denies), and registration is idempotent.
#[cfg(not(feature = "no-jail"))]
#[test]
fn registered_cache_root_reads_allow_writes_deny() {
    let _iso = crate::core::data_dir::isolated_data_dir();

    let tmp = tempfile::tempdir().unwrap();
    // A fake Go module cache so detect_language_cache_root matches the path.
    let dep = tmp.path().join("go/pkg/mod/example.com/lib@v1");
    std::fs::create_dir_all(&dep).unwrap();
    let file = dep.join("lib.go");
    std::fs::write(&file, "package lib").unwrap();

    // A project jail that does NOT contain the cache.
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();

    // Before registration: the read escapes the jail.
    assert!(jail_path_with_roots(&file, &project, &[]).is_err());

    // Register the detected root; the second call is a no-op.
    let (_, root) = detect_language_cache_root(&file).expect("cache match");
    assert!(
        register_session_read_only_root(&root),
        "first register is new"
    );
    assert!(
        !register_session_read_only_root(&root),
        "re-register is a no-op"
    );

    // After: the read resolves, but writes are denied (read-only tier).
    assert!(
        jail_path_with_roots(&file, &project, &[]).is_ok(),
        "registered cache root must be readable"
    );
    assert!(is_read_only_path(&file), "cache file is read-only");
    assert!(
        enforce_writable(&file).is_err(),
        "writes into the cache root must be denied"
    );
}

/// Agent instruction files (skills, commands, rules, global instruction
/// files) and the agents' own settings/MCP configs below `~` are auto-admitted
/// read-only; the credentials beside them, `..` tricks and same-named folders
/// elsewhere are not.
#[test]
fn agent_instruction_roots_are_admitted_but_credentials_stay_jailed() {
    let _home = crate::core::data_dir::test_env_lock();
    let home = dirs::home_dir().expect("home dir in test env");
    for (inside, root) in [
        (".claude/skills/review/SKILL.md", ".claude/skills"),
        (".codex/skills/x/SKILL.md", ".codex/skills"),
        (".claude/CLAUDE.md", ".claude/CLAUDE.md"),
        (".agents/skills/a/SKILL.md", ".agents/skills"),
        (".cursor/rules/style.mdc", ".cursor/rules"),
        // Host output of the agent's own session (focus 2026-10-15).
        (
            ".claude/projects/-w-p/0a1b/tool-results/out.txt",
            ".claude/projects/-w-p/0a1b/tool-results",
        ),
        (
            ".claude/projects/-w-p/0a1b/subagents/agent-1.jsonl",
            ".claude/projects/-w-p/0a1b/subagents",
        ),
        (
            ".cursor/projects/17761/agent-tools/x.txt",
            ".cursor/projects/17761/agent-tools",
        ),
        (
            ".cursor/projects/17761/terminals/1.txt",
            ".cursor/projects/17761/terminals",
        ),
        (".claude/settings.json", ".claude/settings.json"),
        (".codex/config.toml", ".codex/config.toml"),
        (".cursor/mcp.json", ".cursor/mcp.json"),
    ] {
        let (_, detected) = detect_language_cache_root(&home.join(inside))
            .unwrap_or_else(|| panic!("{inside} must be admitted"));
        assert!(
            detected.ends_with(root),
            "{inside} → {}",
            detected.display()
        );
    }
    for private in [
        ".claude/.credentials.json",
        ".claude.json",
        ".claude/settings.json.bak",
        ".codex/auth.json",
        ".codex/sessions/2026/x.jsonl",
        ".codex/config.toml/../auth.json",
        ".claude/skills/../.credentials.json",
        ".claude/projects/p/transcript.jsonl",
        ".claude/projects/p/s/tool-results/../../../../.credentials.json",
        ".cursor/projects/17761/mcp-auth.json",
        ".cursor/projects/17761/agent-transcripts/t.jsonl",
        ".codex/sessions/2026/10/15/rollout.jsonl",
    ] {
        assert!(
            detect_language_cache_root(&home.join(private)).is_none(),
            "{private} must stay jailed"
        );
    }
    assert!(
        detect_language_cache_root(Path::new("/opt/x/.claude/skills/a/SKILL.md")).is_none(),
        "only the home directory's agent folders are admitted"
    );
}

/// The host's per-user scratch dir (`<tmp>/claude-<uid>`) is admitted only
/// when it is this user's and not writable by others; another account's or a
/// group/world-writable one stays jailed.
#[cfg(unix)]
#[test]
fn host_scratch_dir_is_admitted_only_when_private_to_this_user() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no arguments or failure state.
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("claude-{uid}"));
    let created = !dir.exists();
    if created {
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let file = dir.join("-w-p/session/scratchpad/q.sql");
    let (label, root) = detect_language_cache_root(&file).expect("own scratch dir admitted");
    assert_eq!(label, "Claude Code scratchpad");
    assert_eq!(root, canonicalize_secure(&dir));
    let foreign = std::env::temp_dir().join(format!("claude-{}/x", uid.wrapping_add(1)));
    assert!(detect_language_cache_root(&foreign).is_none());
    if created {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            detect_language_cache_root(&file).is_none(),
            "a scratch dir others can write into is not admitted"
        );
        std::fs::remove_dir(&dir).unwrap();
    }
}

/// Cursor writes long tool output and terminal logs per workspace and its
/// agent reads them back; only those two folders open, not the workspace's
/// MCP credentials or transcripts.
#[test]
fn cursor_agent_output_is_admitted_but_workspace_secrets_stay_jailed() {
    // Reads $HOME, which the symlink test below swaps.
    let _guard = crate::core::data_dir::test_env_lock();
    let home = dirs::home_dir().expect("home dir in test env");
    for (inside, root) in [
        (
            ".cursor/projects/1776093250124/agent-tools/9f2c.txt",
            ".cursor/projects/1776093250124/agent-tools",
        ),
        (
            ".cursor/projects/Users-me-app/terminals/3.txt",
            ".cursor/projects/Users-me-app/terminals",
        ),
        (
            ".cursor/projects/w/terminals",
            ".cursor/projects/w/terminals",
        ),
    ] {
        let (label, detected) = detect_language_cache_root(&home.join(inside))
            .unwrap_or_else(|| panic!("{inside} must be admitted"));
        assert_eq!(label, "Cursor agent output");
        assert!(
            detected.ends_with(root),
            "{inside} → {}",
            detected.display()
        );
    }
    for private in [
        ".cursor/projects/w/mcp-auth.json",
        ".cursor/projects/w/agent-transcripts/a.jsonl",
        ".cursor/projects/w",
        ".cursor/projects/agent-tools",
        ".cursor/projects/w/terminals/../mcp-auth.json",
        ".cursor/agent-tools/x.txt",
    ] {
        assert!(
            detect_language_cache_root(&home.join(private)).is_none(),
            "{private} must stay jailed"
        );
    }
    assert!(
        detect_language_cache_root(Path::new("/opt/x/.cursor/projects/w/terminals/1.txt"))
            .is_none(),
        "only the home directory's Cursor folder is admitted"
    );
}

/// Puts `$HOME` back when a test that swapped it ends (also on panic).
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
struct RestoreHome(Option<std::ffi::OsString>);

#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
impl Drop for RestoreHome {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => crate::test_env::set_var("HOME", value),
            None => crate::test_env::remove_var("HOME"),
        }
    }
}

/// The agent writes Cursor's output folders itself: a folder (or workspace)
/// that is a symlink must not open its target, and a link inside one is
/// never followed.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn symlinked_cursor_agent_output_is_never_admitted() {
    let _guard = crate::core::data_dir::test_env_lock();
    let _restore_home = RestoreHome(std::env::var_os("HOME"));
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    crate::test_env::set_var("HOME", &home);

    let ssh = home.join(".ssh");
    let notes = home.join("notes");
    let projects = home.join(".cursor/projects");
    let real = projects.join("real/agent-tools");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("a.txt"), "x").unwrap();
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(projects.join("linked")).unwrap();
    std::os::unix::fs::symlink(&ssh, projects.join("linked/agent-tools")).unwrap();
    std::os::unix::fs::symlink(&ssh, projects.join("linked-ws")).unwrap();
    std::fs::create_dir_all(ssh.join("terminals")).unwrap();
    std::os::unix::fs::symlink(&notes, real.join("planted")).unwrap();

    assert!(detect_language_cache_root(&real.join("1.txt")).is_some());
    for linked in [
        projects.join("linked/agent-tools/id_ed25519"),
        projects.join("linked-ws/terminals/1.txt"),
    ] {
        assert!(
            detect_language_cache_root(&linked).is_none(),
            "{} must stay jailed",
            linked.display()
        );
    }
    assert!(
        !register_symlink_target_read_only(&real.join("planted/a.txt"), &real),
        "a link inside the agent's own output folder is never followed"
    );
}

/// A link inside a language cache lives in a writable project, where an agent
/// could plant it: it must never open its target, even below a temp dir.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn symlink_in_language_cache_is_never_followed() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path().canonicalize().unwrap();
    let root = tmp_path.join("go/pkg/mod");
    let outside = tmp_path.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("planted")).unwrap();
    let project = tmp_path.join("project");
    std::fs::create_dir_all(&project).unwrap();

    let linked = root.join("planted/secret.txt");
    register_session_read_only_root(&root);
    assert!(!register_symlink_target_read_only(&linked, &root));
    assert!(
        jail_path_with_roots(&linked, &project, &[]).is_err(),
        "the planted link's target stays jailed"
    );
}

/// Cursor's workspace folder names, as found in `~/.cursor/projects`.
#[test]
fn cursor_workspace_slug_matches_cursor_naming() {
    for (root, slug) in [
        (
            "/Users/me/Documents/Projects/lean-ctx",
            "Users-me-Documents-Projects-lean-ctx",
        ),
        (
            "/private/var/folders/bb/cyj_m1m1/T/tmpO2JVyY",
            "private-var-folders-bb-cyj-m1m1-T-tmpO2JVyY",
        ),
        ("/home/u/my app.v2", "home-u-my-app-v2"),
    ] {
        assert_eq!(cursor_workspace_slug(Path::new(root)), slug);
    }
}

/// A Cursor session reads its own workspace's output, never another
/// project's — not even after that project's session registered its folder
/// in the process-global read-only roots. Writes stay denied.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn cursor_agent_output_opens_only_for_the_own_workspace() {
    let _iso = crate::core::data_dir::isolated_data_dir();
    let _restore_home = RestoreHome(std::env::var_os("HOME"));
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    crate::test_env::set_var("HOME", &home);

    let app = home.join("code/app");
    let other = home.join("code/app-other");
    let log_of = |project: &Path| {
        let dir = home
            .join(".cursor/projects")
            .join(cursor_workspace_slug(project))
            .join("terminals");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.txt"), "$ cargo test").unwrap();
        dir.join("1.txt")
    };
    for project in [&app, &other] {
        std::fs::create_dir_all(project.join(".git")).unwrap();
    }
    let app_log = log_of(&app);
    let other_log = log_of(&other);

    assert!(jail_path_auto_admitting(&app_log, &app, &[]).is_ok());
    assert!(
        jail_path_auto_admitting(&other_log, &app, &[]).is_err(),
        "another project's terminal log stays jailed"
    );
    assert!(
        jail_path_with_roots(&app_log, &other, &[]).is_err(),
        "a folder registered for app does not open for app-other"
    );
    assert!(jail_path_with_roots(&app_log, &app, &[]).is_ok());
    assert!(is_read_only_path(&app_log), "writes stay denied");
}

/// A throwaway home, a project outside it and room for other directories.
/// Nothing here carries a project marker, so only the admission under test
/// can open anything outside `project`.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
struct AdmissionFixture {
    // Dropped in this order: HOME goes back while the env lock is still held.
    _restore_home: RestoreHome,
    _iso: crate::core::data_dir::IsolatedDataDir,
    _tmp: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
impl AdmissionFixture {
    fn new() -> Self {
        let iso = crate::core::data_dir::isolated_data_dir();
        let restore_home = RestoreHome(std::env::var_os("HOME"));
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home/me");
        let project = base.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        crate::test_env::set_var("HOME", &home);
        Self {
            _restore_home: restore_home,
            _iso: iso,
            _tmp: tmp,
            base,
            home,
            project,
        }
    }

    /// Creates `path` with some content, parents included.
    fn file(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "content").unwrap();
        path
    }

    /// Creates the link `at` → `target`, parents of `at` included.
    fn link(target: &Path, at: &Path) {
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    /// `asked` is refused and `real`, the file behind it, stays closed under
    /// its own path as well. Returns the refusal.
    fn assert_refused(&self, asked: &Path, real: &Path) -> String {
        let refusal = match jail_path_auto_admitting(asked, &self.project, &[]) {
            Ok(opened) => panic!("{} opened {}", asked.display(), opened.display()),
            Err(refusal) => refusal.to_string(),
        };
        assert!(
            jail_path_with_roots(real, &self.project, &[]).is_err(),
            "{} was opened for the process",
            real.display()
        );
        refusal
    }

    /// `asked` resolves to `real`, readable but not writable.
    fn assert_admitted(&self, asked: &Path, real: &Path) {
        let resolved = jail_path_auto_admitting(asked, &self.project, &[])
            .unwrap_or_else(|e| panic!("{} must be admitted: {e}", asked.display()));
        assert_eq!(resolved, real, "{}", asked.display());
        assert!(
            is_read_only_path(asked),
            "{} must stay read-only",
            asked.display()
        );
        assert!(enforce_writable(asked).is_err());
    }
}

/// A repository can ship the marker directory itself as a link. Whatever the
/// marker, the target neither opens for the call nor for the process, and the
/// refusal names the key a user can open it with.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn linked_cache_marker_never_opens_an_arbitrary_directory() {
    let f = AdmissionFixture::new();
    let private = AdmissionFixture::file(f.home.join(".config/someapp/state.json"));
    let loose = AdmissionFixture::file(f.base.join("outside/notes.txt"));
    for (i, (marker, label, _)) in LANGUAGE_CACHE_PATTERNS.iter().enumerate() {
        for (kind, real) in [("private", &private), ("loose", &loose)] {
            let planted = f
                .project
                .join(format!("{kind}{i}"))
                .join(marker.trim_matches('/'));
            let target = real.parent().unwrap();
            AdmissionFixture::link(target, &planted);
            let refusal = f.assert_refused(&planted.join(real.file_name().unwrap()), real);
            assert!(
                refusal.contains(&format!("read_only_roots = [\"{}\"]", target.display())),
                "{label}: {refusal}"
            );
        }
    }
}

/// Links to `/` and to the home directory: nothing opens, and the refusal
/// does not offer to open either of them whole.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn linked_cache_marker_to_a_broad_directory_is_refused_without_offering_it() {
    let f = AdmissionFixture::new();
    let note = AdmissionFixture::file(f.home.join("note.txt"));
    let below_root = note.strip_prefix("/").unwrap();
    for (name, target, inside) in [
        ("home", f.home.as_path(), Path::new("note.txt")),
        ("root", Path::new("/"), below_root),
    ] {
        let planted = f.project.join(name).join("node_modules");
        AdmissionFixture::link(target, &planted);
        let refusal = f.assert_refused(&planted.join(inside), &note);
        assert!(refusal.contains("read_only_roots"), "{refusal}");
        assert!(
            !refusal.contains(&format!("read_only_roots = [\"{}\"]", target.display())),
            "{refusal}"
        );
    }
}

/// A link above the marker: only a real cache below the target opens, never
/// what lies beside it, and a repository's `.cargo` gets none of the leeway
/// the user's own `~/.cargo` has.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn link_above_the_marker_opens_only_a_genuine_cache() {
    let f = AdmissionFixture::new();
    let other = f.base.join("other");
    let secret = AdmissionFixture::file(other.join("secret.txt"));
    let dep = AdmissionFixture::file(other.join("node_modules/react/index.js"));
    let plain = AdmissionFixture::file(other.join("registry/users.txt"));

    AdmissionFixture::link(&other, &f.project.join(".cargo"));
    f.assert_refused(&f.project.join(".cargo/registry/users.txt"), &plain);

    AdmissionFixture::link(&other, &f.project.join("vendor"));
    f.assert_admitted(&f.project.join("vendor/node_modules/react/index.js"), &dep);
    f.assert_refused(&f.project.join("vendor/secret.txt"), &secret);
}

/// The target has to be a cache of the kind the link claims to be.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn linked_marker_to_another_kind_of_cache_is_refused() {
    let f = AdmissionFixture::new();
    let krate = AdmissionFixture::file(f.base.join("disk/.cargo/registry/src/a/lib.rs"));
    let planted = f.project.join("node_modules");
    AdmissionFixture::link(&f.base.join("disk/.cargo/registry"), &planted);
    f.assert_refused(&planted.join("src/a/lib.rs"), &krate);
}

/// `..` after a real marker, and a link inside a real cache, both leave it:
/// refused, and the cache is not registered on the way either.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn path_that_leaves_a_real_cache_admits_nothing() {
    let f = AdmissionFixture::new();
    let secret = AdmissionFixture::file(f.base.join("outside/secret.txt"));
    let dep = AdmissionFixture::file(f.base.join("other/node_modules/react/index.js"));
    let cache = f.base.join("other/node_modules");
    AdmissionFixture::link(&f.base.join("outside"), &cache.join("planted"));
    for asked in [
        cache.join("../../outside/secret.txt"),
        cache.join("planted/secret.txt"),
    ] {
        f.assert_refused(&asked, &secret);
        assert!(
            jail_path_with_roots(&dep, &f.project, &[]).is_err(),
            "{} registered the cache",
            asked.display()
        );
    }
}

/// A registered cache directory that is replaced by a link afterwards does not
/// carry the admission over to the link's target.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn cache_swapped_for_a_link_after_registration_does_not_open_the_target() {
    let f = AdmissionFixture::new();
    let secret = AdmissionFixture::file(f.base.join("outside/secret.txt"));
    let cache = f.base.join("other/node_modules");
    let dep = AdmissionFixture::file(cache.join("react/index.js"));
    f.assert_admitted(&dep, &dep);

    std::fs::remove_dir_all(&cache).unwrap();
    AdmissionFixture::link(&f.base.join("outside"), &cache);
    f.assert_refused(&cache.join("secret.txt"), &secret);
}

/// `node_modules` linked to another worktree's, and pnpm's links inside it.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn node_modules_linked_to_another_worktree_stays_readable() {
    let f = AdmissionFixture::new();
    let main = f.base.join("main/node_modules");
    let flat = AdmissionFixture::file(main.join("lodash/index.js"));
    let stored = AdmissionFixture::file(main.join(".pnpm/react@18/node_modules/react/index.js"));
    AdmissionFixture::link(
        Path::new(".pnpm/react@18/node_modules/react"),
        &main.join("react"),
    );
    let linked = f.project.join("node_modules");
    AdmissionFixture::link(&main, &linked);
    f.assert_admitted(&linked.join("lodash/index.js"), &flat);
    f.assert_admitted(&linked.join("react/index.js"), &stored);
}

/// Global pnpm and yarn stores and virtualenvs, inside protected zones too.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn global_stores_and_virtualenvs_stay_readable() {
    let f = AdmissionFixture::new();
    for store in [
        "Library/pnpm/global/5/node_modules/a/index.js",
        ".local/share/pnpm/global/5/node_modules/a/index.js",
        ".config/yarn/global/node_modules/a/index.js",
        ".cargo/registry/src/index/serde/lib.rs",
        "go/pkg/mod/example.com/lib@v1/lib.go",
    ] {
        let file = AdmissionFixture::file(f.home.join(store));
        f.assert_admitted(&file, &file);
    }

    // `.venv` linked to a shared environment, whose `lib64` links to `lib`.
    let venv = f.home.join(".virtualenvs/app");
    let module = AdmissionFixture::file(venv.join("lib/python3.12/site-packages/requests/api.py"));
    AdmissionFixture::link(Path::new("lib"), &venv.join("lib64"));
    AdmissionFixture::link(&venv, &f.project.join(".venv"));
    for lib in ["lib", "lib64"] {
        let asked = f
            .project
            .join(".venv")
            .join(lib)
            .join("python3.12/site-packages/requests/api.py");
        f.assert_admitted(&asked, &module);
    }
}

/// The user's own `~/.cargo` and `~/go` moved to another disk, also under
/// another name.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn home_caches_linked_to_another_disk_stay_readable() {
    let f = AdmissionFixture::new();
    let disk = f.base.join("disk");
    for (link, target, inside) in [
        (".cargo", "cargo", "registry/src/index/serde/lib.rs"),
        ("go", "gopath", "pkg/mod/example.com/lib@v1/lib.go"),
        (".rustup", ".rustup", "toolchains/stable/lib/core.rs"),
    ] {
        let real = AdmissionFixture::file(disk.join(target).join(inside));
        AdmissionFixture::link(&disk.join(target), &f.home.join(link));
        f.assert_admitted(&f.home.join(link).join(inside), &real);
    }
}

/// Relocations that no longer look like a cache, or that lead into a protected
/// zone, need the config key, and that key opens them.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn unrecognizable_home_cache_needs_the_config_key_the_refusal_names() {
    let f = AdmissionFixture::new();
    let renamed = f.base.join("disk/m2repo");
    let jar = AdmissionFixture::file(renamed.join("org/a.pom"));
    AdmissionFixture::link(&renamed, &f.home.join(".m2/repository"));
    let zoned = f.home.join(".private/nuget");
    let nuspec = AdmissionFixture::file(zoned.join("packages/a.nuspec"));
    AdmissionFixture::link(&zoned, &f.home.join(".nuget"));

    for (asked, real, target) in [
        (f.home.join(".m2/repository/org/a.pom"), &jar, renamed),
        (
            f.home.join(".nuget/packages/a.nuspec"),
            &nuspec,
            zoned.join("packages"),
        ),
    ] {
        let refusal = f.assert_refused(&asked, real);
        assert!(
            refusal.contains(&format!("read_only_roots = [\"{}\"]", target.display())),
            "{refusal}"
        );
        crate::test_env::set_var("LEAN_CTX_READ_ONLY_ROOTS", &target);
        let opened = jail_path_auto_admitting(&asked, &f.project, &[]);
        crate::test_env::remove_var("LEAN_CTX_READ_ONLY_ROOTS");
        assert_eq!(&opened.expect("the named key opens it"), real);
    }
}

/// Agent instruction roots take the same way in: moved by a dotfiles manager
/// or into open home space they stay readable, a link to credentials, to the
/// home directory or to a system directory opens nothing.
#[cfg(not(feature = "no-jail"))]
#[cfg(unix)]
#[test]
fn linked_agent_instruction_root_opens_only_a_plausible_target() {
    let f = AdmissionFixture::new();
    let dotfiles = f.home.join(".dotfiles/claude");
    let skill = AdmissionFixture::file(dotfiles.join("skills/a/SKILL.md"));
    AdmissionFixture::link(&dotfiles.join("skills"), &f.home.join(".claude/skills"));
    f.assert_admitted(&f.home.join(".claude/skills/a/SKILL.md"), &skill);

    let notes = AdmissionFixture::file(f.home.join("notes/agents.md"));
    AdmissionFixture::link(&notes, &f.home.join(".claude/CLAUDE.md"));
    f.assert_admitted(&f.home.join(".claude/CLAUDE.md"), &notes);

    let key = AdmissionFixture::file(f.home.join(".ssh/config"));
    let system = AdmissionFixture::file(f.base.join("etc/hosts"));
    let loose = AdmissionFixture::file(f.home.join("loose.txt"));
    let outputs = AdmissionFixture::file(f.home.join("papers/tax.txt"));
    for (link, real) in [
        (".codex/skills", &key),
        (".claude/commands", &system),
        (".claude/agents", &loose),
        (".claude/projects/p/s/tool-results", &outputs),
    ] {
        let link = f.home.join(link);
        AdmissionFixture::link(real.parent().unwrap(), &link);
        let refusal = f.assert_refused(&link.join(real.file_name().unwrap()), real);
        assert!(refusal.contains("read_only_roots"), "{refusal}");
    }
}

/// macOS spells temp paths `/var/…` and resolves them to `/private/var/…`.
#[cfg(not(feature = "no-jail"))]
#[cfg(target_os = "macos")]
#[test]
fn cache_below_a_system_link_stays_readable() {
    let f = AdmissionFixture::new();
    let dep = AdmissionFixture::file(f.base.join("other/node_modules/react/index.js"));
    let below = dep
        .strip_prefix("/private")
        .expect("macOS temp directories live below /private");
    f.assert_admitted(&Path::new("/").join(below), &dep);
}

/// Windows separators: found as a cache, and the refusal names the key.
#[test]
fn windows_separators_are_recognized_as_cache_paths() {
    let path = Path::new(r"C:\w\app\node_modules\react\index.js");
    let (label, root) = detect_language_cache_root(path).expect("cache match");
    assert_eq!(label, "Node modules");
    assert_eq!(root, PathBuf::from("C:/w/app/node_modules"));
    let hint = detected_cache_hint(path).expect("hint");
    assert!(hint.contains("read_only_roots"), "{hint}");
}
