// SPDX-License-Identifier: Apache-2.0
use super::server::LeanCtxServer;

#[derive(Clone, Debug, Default)]
pub(super) struct StartupContext {
    pub(super) project_root: Option<String>,
    pub(super) shell_cwd: Option<String>,
}

/// Creates a new `LeanCtxServer` with default configuration.
pub fn create_server() -> LeanCtxServer {
    LeanCtxServer::new()
}

pub(super) fn has_project_marker(dir: &std::path::Path) -> bool {
    lean_ctx::core::pathutil::has_project_marker(dir)
}

pub(crate) use lean_ctx::core::pathutil::is_suspicious_root;

pub(super) fn canonicalize_path(path: &std::path::Path) -> String {
    lean_ctx::core::pathutil::safe_canonicalize_or_self(path)
        .to_string_lossy()
        .to_string()
}

pub(super) fn detect_startup_context(
    explicit_project_root: Option<&str>,
    startup_cwd: Option<&std::path::Path>,
) -> StartupContext {
    let shell_cwd = startup_cwd.map(canonicalize_path);
    let project_root = explicit_project_root
        .map(|root| canonicalize_path(std::path::Path::new(root)))
        .or_else(|| {
            startup_cwd
                .and_then(maybe_derive_project_root_from_absolute)
                .map(|p| canonicalize_path(&p))
        });

    let shell_cwd = match (shell_cwd, project_root.as_ref()) {
        (Some(cwd), Some(root))
            if std::path::Path::new(&cwd).starts_with(std::path::Path::new(root)) =>
        {
            Some(cwd)
        }
        (_, Some(root)) => Some(root.clone()),
        (cwd, None) => cwd,
    };

    StartupContext {
        project_root,
        shell_cwd,
    }
}

/// The project an absolute path belongs to: the same rule as the CLI's
/// (`project_root_of`, #1315) — nearest git root, else the outermost project
/// marker (#1437), never a broad root, canonical.
pub(super) fn maybe_derive_project_root_from_absolute(
    abs: &std::path::Path,
) -> Option<std::path::PathBuf> {
    lean_ctx::core::command_root::project_root_of(abs)
}

/// Incremental background consolidation: import only session items newer than the
/// per-session watermark, advancing it after a successful save. Delegates to the
/// canonical engine ([`crate::tools::ctx_knowledge::consolidate_project_knowledge_with`]),
/// which loads the session for the *requested* project root (cwd bug #2362), runs
/// under the shared knowledge lock (#326) and reclaims history losslessly (#995).
pub(crate) fn auto_consolidate_knowledge(project_root: &str) {
    let _ = crate::tools::ctx_knowledge::consolidate_project_knowledge_with(
        project_root,
        &lean_ctx::core::consolidation_engine::ConsolidateOptions::incremental_auto(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_root_promotes_to_outermost_marker_in_monorepo() {
        // #1437: in a monorepo where sub-packages carry their own package.json,
        // the derived root must be the outermost marker (repo root with .git),
        // not the nearest sub-package marker.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let sub = repo.join("modules").join("payroll");
        std::fs::create_dir_all(&sub).unwrap();
        // Repo root has .git + package.json
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("package.json"), "{}").unwrap();
        // Sub-package has only package.json (no .git)
        std::fs::write(sub.join("package.json"), "{}").unwrap();

        let result = maybe_derive_project_root_from_absolute(&sub);
        assert!(result.is_some(), "should find a root");
        let root = result.unwrap();
        let canonical_repo = lean_ctx::core::pathutil::safe_canonicalize_or_self(&repo);
        assert_eq!(
            root, canonical_repo,
            "should return repo root, not sub-package"
        );
    }

    #[test]
    fn derive_root_returns_nearest_when_no_outer_marker() {
        // When there is no outer marker (standalone sub-package), the nearest
        // marker is the correct root.
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("standalone");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), "{}").unwrap();

        let result = maybe_derive_project_root_from_absolute(&pkg);
        assert!(result.is_some());
        let root = result.unwrap();
        let canonical = lean_ctx::core::pathutil::safe_canonicalize_or_self(&pkg);
        assert_eq!(root, canonical);
    }

    /// #1315 (rc3-49): the CLI and the MCP server name the same project from
    /// the same working directory — a marker without `.git`, a symlinked
    /// checkout, a monorepo sub-package — so `lean-ctx tasks` and
    /// `ctx_tasks` open one local task store.
    #[test]
    fn cli_and_mcp_open_the_same_task_store() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let _pin = lean_ctx::test_env::VarGuard::set("LEAN_CTX_PROJECT_ROOT", "");
        let tmp = tempfile::tempdir().unwrap();
        let marker_only = tmp.path().join("marker-only");
        std::fs::create_dir_all(marker_only.join("src")).unwrap();
        std::fs::write(marker_only.join("Cargo.toml"), "[package]\n").unwrap();
        let repo = tmp.path().join("repo");
        let package = repo.join("packages").join("ui");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(package.join("package.json"), "{}").unwrap();
        // Only the unix symlink case below pushes; Windows builds it as is.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut cwds = vec![marker_only.join("src"), package];
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&repo, &link).unwrap();
            cwds.push(link.join("packages"));
        }

        for cwd in cwds {
            let cli = lean_ctx::core::command_root::detect_project_root_in(&[], Some(&cwd));
            let mcp = detect_startup_context(None, Some(&cwd))
                .project_root
                .expect("the MCP server finds the project");
            assert_eq!(cli, mcp, "one project root for {}", cwd.display());
            assert_eq!(
                lean_ctx_cloud::tasks::local::store_dir(std::path::Path::new(&cli)).unwrap(),
                lean_ctx_cloud::tasks::local::store_dir(std::path::Path::new(&mcp)).unwrap(),
            );
        }
    }
}
