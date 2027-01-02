// SPDX-License-Identifier: Apache-2.0
//! `lean-ctx report-issue` — collects diagnostics and creates a GitHub issue.

use std::path::PathBuf;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "yvgude/lean-ctx";
const BOLD: &str = "\x1b[1m";
const RST: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";

/// Shown before the submit prompt with `--include-tee`: the tee section then
/// carries real command output from the state dir, and the preview above is
/// cut at 2000 characters, so it may not show that excerpt at all.
const INCLUDE_TEE_NOTICE: &str = "--include-tee: this report attaches the saved full output of \
your latest command (up to 3000 characters). It can contain file contents and paths. Secrets \
are redacted, but the preview above is truncated: run with --dry-run and review the saved \
report before sending it.";

/// Characters of the report body shown in the preview before submitting.
const PREVIEW_CHARS: usize = 2000;

/// The first `limit` characters of `body` and how many characters follow.
/// Both count `char`s, not bytes, so a multi-byte body is never cut inside
/// a character and the "more characters" note matches its words.
fn preview_cut(body: &str, limit: usize) -> (&str, usize) {
    match body.char_indices().nth(limit) {
        Some((end, _)) => (&body[..end], body[end..].chars().count()),
        None => (body, 0),
    }
}

pub fn run(args: &[String]) {
    let title = extract_flag(args, "--title");
    let description = extract_flag(args, "--description");
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let include_tee = args.iter().any(|a| a == "--include-tee");

    println!("{BOLD}lean-ctx report-issue{RST}\n");

    let title = title.unwrap_or_else(|| prompt_input("Issue title"));
    if title.trim().is_empty() {
        eprintln!("Title is required. Aborting.");
        std::process::exit(1);
    }
    let description = description.unwrap_or_else(|| prompt_input("Describe the problem"));

    println!("\n{DIM}Collecting diagnostics...{RST}");
    let body = build_report_body(&title, &description, include_tee);

    println!("\n{BOLD}=== Preview ==={RST}\n");
    let (preview, more) = preview_cut(&body, PREVIEW_CHARS);
    println!("{preview}");
    if more > 0 {
        println!("{DIM}... ({more} more characters){RST}");
    }

    if include_tee {
        println!("\n{YELLOW}{INCLUDE_TEE_NOTICE}{RST}");
    }

    if include_tee {
        println!("\n{YELLOW}{INCLUDE_TEE_NOTICE}{RST}");
    }

    if dry_run {
        println!("\n{YELLOW}--dry-run: not submitting.{RST}");
        if let Some(dir) = lean_ctx_dir() {
            let path = dir.join("last-report.md");
            let _ = std::fs::write(&path, &body);
            println!("Report saved to {}", path.display());
        }
        return;
    }

    println!("\n{BOLD}Submit this as a GitHub issue to {REPO}?{RST} [y/N]");
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if !answer.trim().eq_ignore_ascii_case("y") {
        println!("Aborted.");
        if let Some(dir) = lean_ctx_dir() {
            let path = dir.join("last-report.md");
            let _ = std::fs::write(&path, &body);
            println!("Report saved to {}", path.display());
        }
        return;
    }

    if try_gh_cli(&title, &body) {
        return;
    }
    try_ureq_api(&title, &body);
}

fn build_report_body(_title: &str, description: &str, include_tee: bool) -> String {
    let mut sections = Vec::new();

    sections.push(format!("## Description\n\n{description}"));
    sections.push(section_environment());
    sections.push(section_recent_crashes());
    sections.push(section_configuration());
    sections.push(section_mcp_status());
    sections.push(section_tool_calls());
    sections.push(section_session());
    sections.push(section_performance());
    sections.push(section_slow_commands());
    sections.push(section_tee_logs(include_tee));
    sections.push(section_project_context());

    let body = sections.join("\n\n---\n\n");
    // The report can become a public GitHub issue: every section, the raw
    // `--include-tee` excerpt included, goes through the engine's always-on
    // persistence redaction (the same pass the shell tee log uses), regardless
    // of role or `[secret_detection]` settings.
    crate::core::redaction::redact_text(&anonymize_report(&body))
}

// ── Section Builders ──────────────────────────────────────────────────────

/// The last entries of the panic-hook crash log (`<data_dir>/logs/crash.log`).
/// Without this, crash reports arrive with no location/payload and are not
/// actionable (GitHub #386 shipped an empty report for a reproducible panic).
fn section_recent_crashes() -> String {
    let mut out = String::from("## Recent Crashes\n\n");
    let log_path = crate::core::data_dir::lean_ctx_data_dir()
        .ok()
        .map(|d| d.join("logs").join("crash.log"));
    let content = log_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    let Some(content) = content else {
        out.push_str("No crash log found — no panics recorded on this machine.");
        return out;
    };

    // Entries are separated by the `=== panic at` header; keep the newest 3
    // and cap each backtrace so the report stays reviewable.
    let entries: Vec<&str> = content
        .split("=== panic at ")
        .filter(|e| !e.trim().is_empty())
        .collect();
    if entries.is_empty() {
        out.push_str("Crash log present but empty.");
        return out;
    }

    out.push_str("```\n");
    for entry in entries.iter().rev().take(3).rev() {
        out.push_str("=== panic at ");
        for line in entry.lines().take(14) {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("…\n\n");
    }
    out.push_str("```");
    out
}

fn section_environment() -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "unknown".into());
    let ide = detect_ide();

    format!(
        "## Environment\n\n\
         | Field | Value |\n|---|---|\n\
         | lean-ctx | {VERSION} |\n\
         | OS | {os} {arch} |\n\
         | Shell | {shell} |\n\
         | IDE | {ide} |"
    )
}

fn section_configuration() -> String {
    let mut out = String::from("## Configuration\n\n```toml\n");
    if let Some(dir) = lean_ctx_dir() {
        let config_path = dir.join("config.toml");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            let clean = mask_secrets(&content);
            out.push_str(&clean);
        } else {
            out.push_str("# config.toml not found — using defaults");
        }
    }
    out.push_str("\n```");
    out
}

fn section_mcp_status() -> String {
    let mut lines = vec!["## MCP Integration Status\n".to_string()];

    let binary_ok = which_lean_ctx().is_some();
    lines.push(format!(
        "- Binary on PATH: {}",
        if binary_ok { "yes" } else { "no" }
    ));

    let hooks = check_shell_hooks();
    lines.push(format!("- Shell hooks: {hooks}"));

    let ides = check_mcp_configs();
    lines.push(format!("- MCP configured for: {ides}"));

    lines.join("\n")
}

fn section_tool_calls() -> String {
    let mut out = String::from("## Recent Tool Calls\n\n```\n");
    if let Some(dir) = lean_ctx_dir() {
        let log_path = dir.join("tool-calls.log");
        if let Ok(content) = std::fs::read_to_string(&log_path) {
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(20);
            for line in &lines[start..] {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str("# No tool call log found\n");
        }
    }
    out.push_str("```");
    out
}

fn section_session() -> String {
    let mut out = String::from("## Session State\n\n");
    if let Some(dir) = lean_ctx_dir() {
        let latest = dir.join("sessions").join("latest.json");
        if let Ok(content) = std::fs::read_to_string(&latest) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(task) = val.get("task") {
                    out.push_str(&format!(
                        "- Task: {}\n",
                        task.get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("-")
                    ));
                }
                if let Some(stats) = val.get("stats") {
                    out.push_str(&format!("- Stats: {stats}\n"));
                }
                if let Some(files) = val.get("files_touched").and_then(|f| f.as_object()) {
                    out.push_str(&format!("- Files touched: {}\n", files.len()));
                }
            }
        } else {
            out.push_str("No active session found.\n");
        }
    }
    out
}

fn section_performance() -> String {
    let mut out = String::from("## Performance Metrics\n\n");
    if let Some(dir) = lean_ctx_dir() {
        let mcp_live = dir.join("mcp-live.json");
        if let Ok(content) = std::fs::read_to_string(&mcp_live)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&content)
        {
            let fields = [
                "cep_score",
                "cache_utilization",
                "compression_rate",
                "tokens_saved",
                "tokens_original",
                "tool_calls",
            ];
            out.push_str("| Metric | Value |\n|---|---|\n");
            for field in fields {
                if let Some(v) = val.get(field) {
                    out.push_str(&format!("| {field} | {v} |\n"));
                }
            }
        }

        let stats_path = dir.join("stats.json");
        if let Ok(content) = std::fs::read_to_string(&stats_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&content)
            && let Some(cmds) = val.get("commands").and_then(|c| c.as_object())
        {
            let mut top: Vec<_> = cmds
                .iter()
                .filter_map(|(k, v)| {
                    v.get("count")
                        .and_then(serde_json::Value::as_u64)
                        .map(|c| (k, c))
                })
                .collect();
            top.sort_by_key(|x| std::cmp::Reverse(x.1));
            top.truncate(5);
            out.push_str("\n**Top 5 tools:**\n");
            for (name, count) in top {
                out.push_str(&format!("- {name}: {count} calls\n"));
            }
        }
    }
    out
}

fn section_slow_commands() -> String {
    let mut out = String::from("## Slow Commands\n\n```\n");
    if let Some(dir) = lean_ctx_dir() {
        let log_path = dir.join("slow-commands.log");
        if let Ok(content) = std::fs::read_to_string(&log_path) {
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(10);
            for line in &lines[start..] {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str("# No slow commands logged\n");
        }
    }
    out.push_str("```");
    out
}

fn section_tee_logs(include_content: bool) -> String {
    let mut out = String::from("## Tee Logs (last 24h)\n\n");
    if let Some(tee_dir) = tee_dir() {
        if tee_dir.is_dir() {
            let cutoff = std::time::SystemTime::now() - std::time::Duration::from_hours(24);
            let mut entries: Vec<_> = std::fs::read_dir(&tee_dir)
                .into_iter()
                .flatten()
                .filter_map(std::result::Result::ok)
                .filter(|e| {
                    e.metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .is_some_and(|t| t > cutoff)
                })
                .collect();
            entries.sort_by_key(|e| {
                std::cmp::Reverse(
                    e.metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                )
            });

            if entries.is_empty() {
                out.push_str("No tee logs in the last 24h.\n");
            } else {
                for entry in entries.iter().take(10) {
                    let name = entry.file_name();
                    let size = entry.metadata().map_or(0, |m| m.len());
                    out.push_str(&format!("- `{}` ({size} bytes)\n", name.to_string_lossy()));
                }
                if include_content
                    && let Some(latest) = entries.first()
                    && let Ok(content) = std::fs::read_to_string(latest.path())
                {
                    let truncated: String = content.chars().take(3000).collect();
                    out.push_str(&format!(
                        "\n**Latest tee content (`{}`):**\n```\n{truncated}\n```",
                        latest.file_name().to_string_lossy()
                    ));
                }
            }
        } else {
            out.push_str("No tee directory found.\n");
        }
    }
    out
}

fn section_project_context() -> String {
    let mut out = String::from("## Project Context\n\n");
    let cwd = std::env::current_dir()
        .map_or_else(|_| "unknown".into(), |p| p.to_string_lossy().to_string());
    out.push_str(&format!("- Working directory: {cwd}\n"));

    if let Ok(entries) = std::fs::read_dir(".") {
        let count = entries.filter_map(std::result::Result::ok).count();
        out.push_str(&format!("- Files in root: {count}\n"));
    }
    out
}

// ── Anonymization ─────────────────────────────────────────────────────────

fn anonymize_report(text: &str) -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut result = text.to_string();
    if !home.is_empty() {
        result = result.replace(&home, "~");
    }

    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    if user.len() > 2 {
        result = result.replace(&user, "<user>");
    }

    result
}

fn mask_secrets(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.contains("token")
            || line.contains("key")
            || line.contains("secret")
            || line.contains("password")
            || line.contains("passwort")
            || line.contains("kennwort")
            || line.contains("api_key")
        {
            if let Some(eq) = line.find('=') {
                out.push_str(&line[..=eq]);
                out.push_str(" \"[REDACTED]\"");
            } else {
                out.push_str(line);
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

// ── GitHub Submission ─────────────────────────────────────────────────────

fn find_gh_binary() -> Option<std::path::PathBuf> {
    let candidates = [
        "/opt/homebrew/bin/gh",
        "/usr/local/bin/gh",
        "/usr/bin/gh",
        "/home/linuxbrew/.linuxbrew/bin/gh",
    ];
    for c in &candidates {
        let p = std::path::Path::new(c);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(output) = std::process::Command::new("which").arg("gh").output()
        && output.status.success()
    {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(std::path::PathBuf::from(path));
        }
    }
    None
}

fn try_gh_cli(title: &str, body: &str) -> bool {
    let Some(gh) = find_gh_binary() else {
        return false;
    };

    let tmp = std::env::temp_dir().join("lean-ctx-report.md");
    if std::fs::write(&tmp, body).is_err() {
        return false;
    }

    let result = std::process::Command::new(&gh)
        .args([
            "issue",
            "create",
            "--repo",
            REPO,
            "--title",
            title,
            "--body-file",
            &tmp.to_string_lossy(),
            "--label",
            "bug,auto-report",
        ])
        .output();

    if let Ok(ref output) = result
        && !output.status.success()
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not found") && stderr.contains("label") {
            let _ = std::fs::remove_file(&tmp);
            let fallback = std::process::Command::new(&gh)
                .args([
                    "issue",
                    "create",
                    "--repo",
                    REPO,
                    "--title",
                    title,
                    "--body-file",
                    &tmp.to_string_lossy(),
                ])
                .output();
            let _ = std::fs::remove_file(&tmp);
            if let Ok(fb_out) = fallback
                && fb_out.status.success()
            {
                let url = String::from_utf8_lossy(&fb_out.stdout);
                println!("\n{GREEN}Issue created:{RST} {}", url.trim());
                return true;
            }
            return false;
        }
    }

    let _ = std::fs::remove_file(&tmp);

    match result {
        Ok(output) if output.status.success() => {
            let url = String::from_utf8_lossy(&output.stdout);
            println!("\n{GREEN}Issue created:{RST} {}", url.trim());
            true
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("not logged") || stderr.contains("auth login") {
                eprintln!("{YELLOW}gh CLI found but not authenticated. Run: gh auth login{RST}");
            } else {
                eprintln!("{YELLOW}gh issue create failed: {}{RST}", stderr.trim());
            }
            false
        }
        Err(e) => {
            eprintln!("{YELLOW}Failed to run gh: {e}{RST}");
            false
        }
    }
}

fn try_ureq_api(title: &str, body: &str) {
    println!("\n{YELLOW}gh CLI not available. Using GitHub API directly.{RST}");
    println!("Enter a GitHub Personal Access Token (needs 'repo' scope):");
    println!("{DIM}Create one at: https://github.com/settings/tokens/new{RST}");

    // Read without echo so the token never appears on screen or in a
    // terminal recording; no TTY means no token (the report is saved).
    let token = rpassword::prompt_password("Token (input hidden): ").unwrap_or_default();
    let token = token.trim();

    if token.is_empty() {
        eprintln!("No token provided. Saving report locally.");
        save_report_locally(body);
        return;
    }

    let url = format!("https://api.github.com/repos/{REPO}/issues");
    let payload = serde_json::json!({
        "title": title,
        "body": body,
        "labels": ["bug", "auto-report"]
    });

    let payload_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    match ureq::post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github.v3+json")
        .header("Content-Type", "application/json")
        .header("User-Agent", &format!("lean-ctx/{VERSION}"))
        .send(payload_bytes.as_slice())
    {
        Ok(resp) => {
            let resp_body = resp.into_body().read_to_string().unwrap_or_default();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&resp_body)
                && let Some(html_url) = val.get("html_url").and_then(|u| u.as_str())
            {
                println!("\n{GREEN}Issue created:{RST} {html_url}");
                return;
            }
            println!("{GREEN}Issue created successfully.{RST}");
        }
        Err(e) => {
            eprintln!("GitHub API error: {e}");
            save_report_locally(body);
        }
    }
}

fn save_report_locally(body: &str) {
    if let Some(dir) = lean_ctx_dir() {
        let path = dir.join("last-report.md");
        let _ = std::fs::write(&path, body);
        println!("Report saved to {}", path.display());
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn lean_ctx_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".lean-ctx"))
}

/// The tee store every writer uses (`<state>/tee`, honouring
/// `LEAN_CTX_STATE_DIR`), resolved without creating directories. The legacy
/// `~/.lean-ctx/tee` holds no live tee logs.
fn tee_dir() -> Option<PathBuf> {
    crate::core::paths::state_dir_read_only()
        .ok()
        .map(|state| state.join("tee"))
}

fn which_lean_ctx() -> Option<PathBuf> {
    let cmd = if cfg!(windows) { "where" } else { "which" };
    std::process::Command::new(cmd)
        .arg("lean-ctx")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
}

fn check_shell_hooks() -> String {
    let Some(home) = dirs::home_dir() else {
        return "unknown".into();
    };

    let mut found = Vec::new();
    let shells = [
        (".zshrc", "zsh"),
        (".bashrc", "bash"),
        (".config/fish/config.fish", "fish"),
    ];
    for (file, name) in shells {
        let path = home.join(file);
        if let Ok(content) = std::fs::read_to_string(&path)
            && content.contains("lean-ctx")
        {
            found.push(name);
        }
    }

    if found.is_empty() {
        "none detected".into()
    } else {
        found.join(", ")
    }
}

fn check_mcp_configs() -> String {
    let Some(home) = dirs::home_dir() else {
        return "unknown".into();
    };

    let mut found = Vec::new();
    let claude_cfg = crate::core::editor_registry::claude_mcp_json_path(&home);
    let codebuddy_cfg = crate::core::editor_registry::codebuddy_mcp_json_path(&home);
    let configs: Vec<(std::path::PathBuf, &str)> = vec![
        (home.join(".cursor/mcp.json"), "Cursor"),
        (claude_cfg, "Claude Code"),
        (codebuddy_cfg, "CodeBuddy"),
        (home.join(".codeium/windsurf/mcp_config.json"), "Windsurf"),
    ];

    for (full, name) in &configs {
        if let Ok(content) = std::fs::read_to_string(full)
            && content.contains("lean-ctx")
        {
            found.push(*name);
        }
    }

    if found.is_empty() {
        "none".into()
    } else {
        found.join(", ")
    }
}

fn detect_ide() -> String {
    if std::env::var("CURSOR_SESSION").is_ok() || std::env::var("CURSOR_TRACE_DIR").is_ok() {
        return "Cursor".into();
    }
    if std::env::var("VSCODE_PID").is_ok() {
        return "VS Code".into();
    }
    "unknown".into()
}

fn extract_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn prompt_input(label: &str) -> String {
    eprint!("{BOLD}{label}:{RST} ");
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    input.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The preview cut and its "more characters" count both count chars:
    /// a byte count overstated the remainder of a multi-byte body.
    #[test]
    fn preview_cut_counts_characters_of_multi_byte_text() {
        let body = "äöü€😀".repeat(3); // 15 chars, 42 bytes
        assert_eq!(body.chars().count(), 15);

        let (head, more) = preview_cut(&body, 7);
        assert_eq!(head, "äöü€😀äö");
        assert_eq!(more, 8, "remaining characters, not bytes");

        assert_eq!(preview_cut(&body, 15), (body.as_str(), 0));
        assert_eq!(preview_cut(&body, 2000), (body.as_str(), 0));
        assert_eq!(preview_cut("", PREVIEW_CHARS), ("", 0));
    }

    #[test]
    fn report_body_redacts_secrets_before_submission() {
        let github = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
        let description = format!("tee showed GITHUB_TOKEN={github}\naws {aws}");
        let body = build_report_body("t", &description, true);
        assert!(!body.contains(&github), "GitHub token leaked into report");
        assert!(!body.contains(&aws), "AWS key leaked into report");
        assert!(body.contains("[REDACTED"), "no redaction marker in report");
    }

    /// The report lists the tee logs the writers produced: under
    /// `LEAN_CTX_STATE_DIR/tee`, not the legacy `~/.lean-ctx/tee`.
    #[test]
    fn tee_section_reads_the_state_dir_tee_store() {
        let state = tempfile::tempdir().expect("state dir");
        // Holds the test env lock and restores the previous value on drop.
        let _state_env = crate::test_env::EnvVarGuard::set(
            "LEAN_CTX_STATE_DIR",
            state.path().to_str().expect("utf-8 temp path"),
        );
        let tee = state.path().join("tee");
        std::fs::create_dir_all(&tee).expect("tee dir");
        std::fs::write(tee.join("proxy_0123456789abcdef.log"), "state tee body\n")
            .expect("tee log");

        let resolved = tee_dir();
        let section = section_tee_logs(true);

        assert_eq!(resolved.as_deref(), Some(tee.as_path()));
        assert!(
            section.contains("proxy_0123456789abcdef.log") && section.contains("state tee body"),
            "report must list the state-dir tee log: {section}"
        );
    }

    /// `--include-tee` puts real command output from the state dir into the
    /// issue body; a secret in that output must be redacted like the rest.
    #[test]
    fn include_tee_content_is_redacted_in_the_report_body() {
        let state = tempfile::tempdir().expect("state dir");
        let _state_env = crate::test_env::EnvVarGuard::set(
            "LEAN_CTX_STATE_DIR",
            state.path().to_str().expect("utf-8 temp path"),
        );
        let tee = state.path().join("tee");
        std::fs::create_dir_all(&tee).expect("tee dir");
        // Obviously fake, built at runtime so no literal token sits in source.
        let fake = format!("sk-test-{}", "FAKEFAKEFAKE");
        std::fs::write(
            tee.join("shell_fedcba9876543210.log"),
            format!("$ env\nOPENAI_API_KEY={fake}\nok\n"),
        )
        .expect("tee log");

        let body = build_report_body("t", "d", true);

        assert!(
            body.contains("shell_fedcba9876543210.log") && body.contains("Latest tee content"),
            "tee excerpt missing from report: {body}"
        );
        assert!(!body.contains(&fake), "tee secret leaked into report");
        assert!(body.contains("[REDACTED"), "no redaction marker in report");
    }
}
