// SPDX-License-Identifier: Apache-2.0
use crate::server::tool_trait::ShellOutcome;
use lean_ctx::core::tokens::count_tokens;
use lean_ctx_ext::core::sandbox::{self, SandboxResult};

/// The grant key of an approval to run `language` code in `ctx_execute`. It
/// cannot match a program a `ctx_shell` grant names (no `:` in those).
pub(crate) fn approval_key(language: &str) -> String {
    format!("ctx_execute:{language}")
}

/// The canonical languages among `languages` that run only with the user's
/// approval (GHSA-rxv5-4c3x-g4q6): every runtime but shell, which follows the
/// shell allowlist instead. None while `shell_security` is not `enforce`
/// (nothing is refused then, as in `ctx_shell`) and none the user allowed
/// for good in `execute_allowed_languages`. In first-seen order, deduplicated.
pub(crate) fn languages_needing_approval<'a>(
    languages: impl IntoIterator<Item = &'a str>,
) -> Vec<&'static str> {
    use lean_ctx_shell_policy::ShellSecurity;
    if ShellSecurity::resolve() != ShellSecurity::Enforce {
        return Vec::new();
    }
    let allowed = lean_ctx::core::config::Config::load().execute_allowed_languages;
    let mut needed = Vec::new();
    for language in languages {
        let Some(canonical) = sandbox::canonical_language(language) else {
            continue;
        };
        if canonical != "shell"
            && !needed.contains(&canonical)
            && !allowed
                .iter()
                .any(|a| sandbox::canonical_language(a) == Some(canonical))
        {
            needed.push(canonical);
        }
    }
    needed
}

/// Refuses code in a language that needs approval and has none in this
/// dispatch (`server::shell_approval`), before anything runs.
pub(crate) fn refuse_unapproved<'a>(
    languages: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let grant = crate::server::shell_approval::current_grant();
    let missing: Vec<&str> = languages_needing_approval(languages)
        .into_iter()
        .filter(|language| !grant.contains(&approval_key(language)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let list = missing.join(", ");
    let entries = missing
        .iter()
        .map(|l| format!("\"{l}\""))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "[BLOCKED] ctx_execute runs {list} code only after the user approves it, and it was \
         not approved (the client cannot show approval prompts, approval is off, or another \
         prompt is open). Ask the user; they can allow it for good with \
         execute_allowed_languages = [{entries}] in the global lean-ctx config."
    ))
}

/// Executes a code snippet in a sandboxed environment.
/// Returns the formatted output plus the structured outcome so the MCP layer
/// can set `isError`/`structuredContent` on failures (GitHub #389).
pub fn handle(
    language: &str,
    code: &str,
    intent: Option<&str>,
    timeout: Option<u64>,
) -> (String, ShellOutcome) {
    handle_in(language, code, intent, timeout, None)
}

/// Same as [`handle`], but runs the snippet in `cwd` (GH #1666).
///
/// `ctx_shell` reroutes an interpreter heredoc here and has already resolved a
/// working directory for the rest of the same call; passing it on is what keeps
/// both halves of that call in one directory.
pub fn handle_in(
    language: &str,
    code: &str,
    intent: Option<&str>,
    timeout: Option<u64>,
    cwd: Option<&std::path::Path>,
) -> (String, ShellOutcome) {
    let checked = if sandbox::is_shell_language(language) {
        lean_ctx_shell_policy::with_dialect(execute_dialect(), || {
            lean_ctx_shell_policy::check_shell_allowlist(code)
        })
    } else {
        lean_ctx_shell_policy::refuse_redaction_marker(code)
    };
    if let Err(message) = checked {
        return (message.to_string(), ShellOutcome::Blocked);
    }
    let result = sandbox::execute_in(language, code, timeout, cwd);
    (
        format_result(&result, intent),
        ShellOutcome::Exit(result.exit_code),
    )
}

/// Summarize admitted file content as data, without executing it or creating
/// a plaintext temporary copy. Source rules run before statistics or previews.
pub fn handle_file(
    path: &str,
    intent: Option<&str>,
    project_root: Option<&str>,
) -> (String, ShellOutcome) {
    let root = match project_root {
        Some(root) => std::path::PathBuf::from(root),
        None => match std::env::current_dir() {
            Ok(root) => root,
            Err(_) => return ("Source project unavailable".into(), ShellOutcome::Blocked),
        },
    };
    let result =
        lean_ctx::core::policy::runtime::with_project_source_view(&root.to_string_lossy(), || {
            handle_file_in_view(path, intent, &root)
        });
    match result {
        Ok((text, outcome, authority)) => {
            if let Some(authority) = authority {
                authority.publish();
            }
            (text, outcome)
        }
        Err(_) => (
            "File processing withheld: source authority changed or could not be verified.".into(),
            ShellOutcome::Blocked,
        ),
    }
}

fn handle_file_in_view(
    path: &str,
    intent: Option<&str>,
    root: &std::path::Path,
) -> (
    String,
    ShellOutcome,
    Option<lean_ctx::core::archive::authority::ArchiveAuthority>,
) {
    let mut remaining = lean_ctx::core::limits::max_read_bytes();
    let read = match crate::tools::ctx_read::read_file_for_tool_rooted_with_path(
        path,
        &root.to_string_lossy(),
        "ctx_execute",
        &mut remaining,
    ) {
        Ok(content) => content,
        Err(error) => {
            return (
                format!("File processing refused: {error}"),
                ShellOutcome::Blocked,
                None,
            );
        }
    };
    let authority = lean_ctx::core::archive::authority::ArchiveAuthority::file(
        root,
        &read.canonical_path,
        "ctx_execute",
        &read.content,
    );
    (
        summarize_file_content(&read.content, intent),
        ShellOutcome::Exit(0),
        authority,
    )
}

fn summarize_file_content(content: &str, intent: Option<&str>) -> String {
    let lines = content.lines();
    let count = lines.clone().count();
    let mut output = format!(
        "Admitted text: {count} lines, {} bytes, {} words (after decoding and filtering)\n",
        content.len(),
        content.split_whitespace().count(),
    );
    if let Some(intent) = intent {
        output.push_str(&format!("Intent: {}\n", sanitize_intent(intent)));
    }
    // At most six lines of 1024 Unicode characters each; do not collect the
    // entire source into a second line buffer just to produce a preview.
    let append = |output: &mut String, line: &str| {
        if let Some((end, _)) = line.char_indices().nth(1024) {
            output.push_str(&line[..end]);
            output.push_str(" [line truncated]");
        } else {
            output.push_str(line);
        }
        output.push('\n');
    };
    if count <= 6 {
        for line in lines {
            append(&mut output, line);
        }
    } else {
        for line in lines.clone().take(3) {
            append(&mut output, line);
        }
        output.push_str(&format!("... {} middle lines omitted ...\n", count - 6));
        let tail: Vec<_> = lines.rev().take(3).collect();
        for line in tail.into_iter().rev() {
            append(&mut output, line);
        }
    }
    output
}

/// Executes multiple (language, code) pairs in parallel and returns aggregated
/// results. The outcome carries the first non-zero exit code (0 when all
/// tasks succeeded), so one failing task marks the whole batch as failed.
pub fn handle_batch(items: &[(String, String)]) -> (String, ShellOutcome) {
    handle_batch_in(items, None)
}

/// Same as [`handle_batch`], but every task runs in `cwd`.
pub fn handle_batch_in(
    items: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> (String, ShellOutcome) {
    for (index, (language, code)) in items.iter().enumerate() {
        let checked = if sandbox::is_shell_language(language) {
            lean_ctx_shell_policy::with_dialect(execute_dialect(), || {
                lean_ctx_shell_policy::check_shell_allowlist(code)
            })
        } else {
            lean_ctx_shell_policy::refuse_redaction_marker(code)
        };
        if let Err(message) = checked {
            return (
                format!(
                    "batch item {} blocked by shell policy:\n{message}",
                    index + 1
                ),
                ShellOutcome::Blocked,
            );
        }
    }
    let results = sandbox::batch_execute_in(items, cwd);
    let mut output = Vec::new();

    for (i, result) in results.iter().enumerate() {
        let label = format!("[{}/{}] {}", i + 1, results.len(), result.language);
        if result.exit_code == 0 {
            let stdout = result.stdout.trim();
            if stdout.is_empty() {
                output.push(format!("{label}: (no output) [{} ms]", result.duration_ms));
            } else {
                output.push(format!("{label}: {stdout} [{} ms]", result.duration_ms));
            }
        } else {
            let stderr = result.stderr.trim();
            output.push(format!(
                "{label}: EXIT {} — {stderr} [{} ms]",
                result.exit_code, result.duration_ms
            ));
        }
    }

    let total_ms: u64 = results.iter().map(|r| r.duration_ms).sum();
    output.push(format!("\n{} tasks, {} ms total", results.len(), total_ms));
    let first_failure = results
        .iter()
        .map(|r| r.exit_code)
        .find(|c| *c != 0)
        .unwrap_or(0);
    (output.join("\n"), ShellOutcome::Exit(first_failure))
}

fn format_result(result: &SandboxResult, intent: Option<&str>) -> String {
    let mut parts = Vec::new();

    if result.exit_code == 0 {
        let stdout = result.stdout.trim();
        if stdout.is_empty() {
            parts.push("(no output)".to_string());
        } else {
            let raw_tokens = count_tokens(stdout);
            parts.push(stdout.to_string());

            if let Some(intent_desc) = intent
                && raw_tokens > 50
            {
                parts.push(format!("[intent: {intent_desc}]"));
            }
        }
    } else {
        if !result.stdout.is_empty() {
            parts.push(result.stdout.trim().to_string());
        }
        parts.push(format!(
            "EXIT {} — {}",
            result.exit_code,
            result.stderr.trim()
        ));
    }

    parts.push(format!("[{} | {} ms]", result.language, result.duration_ms));
    parts.join("\n")
}

fn sanitize_intent(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_' || *c == '.')
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_simple_python() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let (result, outcome) = handle("python", "print(2 + 2)", None, None);
        assert!(result.contains('4'));
        assert!(result.contains("python"));
        assert_eq!(outcome, ShellOutcome::Exit(0), "success must report exit 0");
    }

    #[test]
    fn handle_with_intent() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let (result, _) = handle(
            "python",
            "print('found 5 errors')",
            Some("count errors"),
            None,
        );
        assert!(result.contains("found 5 errors"));
    }

    #[test]
    fn handle_error_shows_stderr() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let (result, outcome) = handle("python", "raise Exception('boom')", None, None);
        assert!(result.contains("EXIT"));
        assert!(result.contains("boom"));
        assert!(
            outcome.is_error(),
            "non-zero sandbox exit must surface as a tool error (#389)"
        );
    }

    #[test]
    #[serial_test::serial]
    fn shell_execution_cannot_bypass_ctx_shell_allowlist() {
        // Both guards are needed: `#[serial]` and `test_env_lock` are separate
        // mutexes. The override below replaces the allowlist wholesale, which
        // broke `gh391_strict_mode_blocks_substitution_in_args` — a test that
        // serializes on the lock, not on `#[serial]`.
        let _env_lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", "echo");
        let (result, outcome) = handle("shell", "definitely_not_allowed_command", None, None);
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE");
        assert_eq!(outcome, ShellOutcome::Blocked);
        assert!(
            result.contains("shell allowlist"),
            "unexpected result: {result}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn every_language_but_shell_needs_an_approval_under_enforce() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_SECURITY", "enforce");
        assert_eq!(
            languages_needing_approval(["py", "bash", "PYTHON", "node", "sh", "shell", "cobol"]),
            ["python", "javascript"]
        );
        let refused = refuse_unapproved(["ts"]).unwrap_err();
        assert!(refused.contains("typescript code"), "{refused}");
        assert!(refuse_unapproved(["shell", "bash"]).is_ok());

        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_SECURITY", "warn");
        assert!(
            languages_needing_approval(["python"]).is_empty(),
            "nothing is refused outside enforce, as in ctx_shell"
        );
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_SECURITY");
    }

    #[test]
    #[serial_test::serial]
    fn shell_batch_is_preflighted_before_any_item_runs() {
        let _env_lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", "echo");
        let items = vec![
            ("shell".to_string(), "echo safe".to_string()),
            (
                "shell".to_string(),
                "definitely_not_allowed_command".to_string(),
            ),
        ];
        let (result, outcome) = handle_batch(&items);
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE");
        assert_eq!(outcome, ShellOutcome::Blocked);
        assert!(result.contains("batch item 2 blocked"));
    }

    /// GHSA-rxv5-4c3x-g4q6 B: `bash`/`sh` (any case) resolve to the same shell
    /// runtime as `shell` and must not skip the allowlist preflight.
    #[test]
    #[serial_test::serial]
    fn shell_aliases_cannot_bypass_ctx_shell_allowlist() {
        let _env_lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", "echo");
        let single: Vec<_> = ["bash", "sh", "BASH", "Sh", "SHELL"]
            .iter()
            .map(|lang| {
                (
                    *lang,
                    handle(lang, "definitely_not_allowed_command", None, None),
                )
            })
            .collect();
        let batch = handle_batch(&[(
            "bash".to_string(),
            "definitely_not_allowed_command".to_string(),
        )]);
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE");
        for (lang, (result, outcome)) in single {
            assert_eq!(outcome, ShellOutcome::Blocked, "{lang}: {result}");
            assert!(result.contains("shell allowlist"), "{lang}: {result}");
        }
        assert_eq!(batch.1, ShellOutcome::Blocked, "{}", batch.0);
    }

    /// The code runs under `bash -c`, so `$BASH = cargo` runs `$BASH` with
    /// arguments even when this process resolves PowerShell for `ctx_shell`.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn shell_execution_reads_the_line_as_bash_even_under_a_powershell_process() {
        let _env_lock = lean_ctx::core::data_dir::test_env_lock();
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE", "cargo");
        lean_ctx::test_env::set_var("LEAN_CTX_SHELL", "pwsh");
        let single = handle("shell", "$BASH = cargo", None, None);
        let batch = handle_batch(&[("bash".to_string(), "$BASH = cargo".to_string())]);
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL");
        lean_ctx::test_env::remove_var("LEAN_CTX_SHELL_ALLOWLIST_OVERRIDE");
        assert_eq!(single.1, ShellOutcome::Blocked, "{}", single.0);
        assert_eq!(batch.1, ShellOutcome::Blocked, "{}", batch.0);
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn batch_multiple_tasks() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let items = vec![
            ("python".to_string(), "print('task1')".to_string()),
            ("shell".to_string(), "echo task2".to_string()),
        ];
        let (result, outcome) = handle_batch(&items);
        assert!(result.contains("task1"));
        assert!(result.contains("task2"));
        assert!(result.contains("2 tasks"));
        assert_eq!(outcome, ShellOutcome::Exit(0), "all tasks succeeded");
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn batch_with_failing_task_reports_failure() {
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let items = vec![
            ("python".to_string(), "print('ok')".to_string()),
            ("python".to_string(), "raise SystemExit(3)".to_string()),
        ];
        let (_, outcome) = handle_batch(&items);
        assert_eq!(
            outcome,
            ShellOutcome::Exit(3),
            "one failing task marks the whole batch as failed (#389)"
        );
    }

    #[test]
    fn handle_file_precondition_failure_is_blocked() {
        let (result, outcome) = handle_file("/nonexistent/definitely-missing.py", None, None);
        assert!(outcome.is_error(), "precondition failures are tool errors");
        assert_eq!(outcome, ShellOutcome::Blocked, "nothing was executed");
        assert!(!result.is_empty(), "`result` is empty");
    }
}

#[cfg(test)]
#[path = "ctx_execute_file_tests.rs"]
mod file_tests;

/// `ctx_execute` runs shell code with `bash -c` on Unix and `cmd` on Windows,
/// whatever shell this process resolves for `ctx_shell`.
fn execute_dialect() -> lean_ctx_shell_policy::Dialect {
    if cfg!(windows) {
        lean_ctx_shell_policy::Dialect::Cmd
    } else {
        lean_ctx_shell_policy::Dialect::Posix
    }
}
