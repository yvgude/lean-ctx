// SPDX-License-Identifier: Apache-2.0
//! Setup helper routines (skill install, TOML key upserts, profile + premium
//! feature configuration). Split out of `setup/mod.rs` for focus.
#![allow(clippy::items_after_test_module)]

#[allow(clippy::wildcard_imports)]
use super::*;

pub fn install_skill_files(home: &std::path::Path) -> Vec<(String, bool)> {
    lean_ctx::rules_inject::install_all_skills(home)
}

pub(crate) fn install_kiro_steering(home: &std::path::Path) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.to_path_buf());
    let steering_dir = cwd.join(".kiro").join("steering");
    let steering_file = steering_dir.join("lean-ctx.md");

    if steering_file.exists()
        && std::fs::read_to_string(&steering_file)
            .unwrap_or_default()
            .contains("lean-ctx")
    {
        println!("  Kiro steering file already exists at .kiro/steering/lean-ctx.md");
        return;
    }

    let _ = std::fs::create_dir_all(&steering_dir);
    let _ = std::fs::write(
        &steering_file,
        lean_ctx_hooks::hooks::kiro_steering_content(),
    );
    println!(
        "  \x1b[32m✓\x1b[0m Created .kiro/steering/lean-ctx.md (Kiro will now prefer lean-ctx tools)"
    );
}

pub(crate) fn configure_plan_mode_settings(newly_configured: &[&str], already_configured: &[&str]) {
    use lean_ctx::terminal_ui;

    let all_configured: Vec<&str> = newly_configured
        .iter()
        .chain(already_configured.iter())
        .copied()
        .collect();

    let has_vscode = all_configured.contains(&"VS Code");
    let has_claude = all_configured.contains(&"Claude Code");
    let has_codebuddy = all_configured.contains(&"CodeBuddy");

    if !has_vscode && !has_claude && !has_codebuddy {
        return;
    }

    if has_vscode {
        match lean_ctx::core::editor_registry::plan_mode::write_vscode_plan_settings() {
            Ok(r) if r.action == WriteAction::Already => {
                terminal_ui::print_status_ok(
                    "VS Code            \x1b[2mplan mode already configured\x1b[0m",
                );
            }
            Ok(_) => {
                terminal_ui::print_status_new(
                    "VS Code            \x1b[2mplan mode tools configured\x1b[0m",
                );
            }
            Err(e) => {
                terminal_ui::print_status_warn(&format!("VS Code plan mode: {e}"));
            }
        }
    }

    if has_claude {
        match lean_ctx::core::editor_registry::plan_mode::write_claude_code_plan_permissions() {
            Ok(r) if r.action == WriteAction::Already => {
                terminal_ui::print_status_ok(
                    "Claude Code        \x1b[2mplan mode permissions present\x1b[0m",
                );
            }
            Ok(_) => {
                terminal_ui::print_status_new(
                    "Claude Code        \x1b[2mplan mode permissions added\x1b[0m",
                );
            }
            Err(e) => {
                terminal_ui::print_status_warn(&format!("Claude Code plan mode: {e}"));
            }
        }
    }

    if has_codebuddy {
        match lean_ctx::core::editor_registry::plan_mode::write_claude_code_plan_permissions() {
            Ok(r) if r.action == WriteAction::Already => {
                terminal_ui::print_status_ok(
                    "CodeBuddy          \x1b[2mplan mode permissions present\x1b[0m",
                );
            }
            Ok(_) => {
                terminal_ui::print_status_new(
                    "CodeBuddy          \x1b[2mplan mode permissions added\x1b[0m",
                );
            }
            Err(e) => {
                terminal_ui::print_status_warn(&format!("CodeBuddy plan mode: {e}"));
            }
        }
    }
}

pub(crate) fn shorten_path(path: &str, home: &str) -> String {
    if let Some(stripped) = path.strip_prefix(home) {
        format!("~{stripped}")
    } else {
        path.to_string()
    }
}

/// Saves the default project root as the top-level `project_root` key.
///
/// Older wizards appended the key as text to the end of the file, right after
/// writing `[updates]` and `[archive]`, so it landed in one of those tables and
/// was never read. Neither table has such a key, so the stray copy goes. Other
/// tables stay as they are: `[proxy] project_root` is a real setting.
pub(crate) fn save_default_project_root(
    config_path: &std::path::Path,
    root: &str,
) -> Result<(), String> {
    lean_ctx::config_io::edit_toml_document(config_path, |doc| {
        doc["project_root"] = toml_edit::value(root);
        for table in ["updates", "archive"] {
            if let Some(table) = doc
                .get_mut(table)
                .and_then(toml_edit::Item::as_table_like_mut)
            {
                table.remove("project_root");
            }
        }
        Ok(())
    })
}

/// Applies the wizard's compression and archive answers to the config and
/// returns the status lines to show once the change is saved.
fn apply_premium_choices(
    doc: &mut toml_edit::DocumentMut,
    level: &str,
    archive_on: bool,
) -> (StatusLine, Option<StatusLine>) {
    let compression_status = if level != "off" {
        doc["compression_level"] = toml_edit::value(level);
        doc.remove("terse_agent");
        doc.remove("output_density");
        StatusLine::ok(format!("Compression: {level}"))
    } else if doc.contains_key("compression_level") {
        doc["compression_level"] = toml_edit::value("off");
        StatusLine::ok("Compression: off".to_string())
    } else {
        StatusLine::skip(
            "Compression: off (change later with: lean-ctx compression <level>)".to_string(),
        )
    };

    let archive_status = if !archive_on {
        Some(StatusLine::skip(
            "Archive: off (enable later in config.toml)".to_string(),
        ))
    } else if doc.contains_key("archive") {
        None
    } else {
        let mut archive = toml_edit::Table::new();
        archive.insert("enabled", toml_edit::value(true));
        doc.insert("archive", toml_edit::Item::Table(archive));
        Some(StatusLine::ok("Tool Result Archive: enabled".to_string()))
    };
    (compression_status, archive_status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn premium(content: &str, level: &str, archive_on: bool) -> String {
        let mut doc = content.parse::<toml_edit::DocumentMut>().unwrap();
        apply_premium_choices(&mut doc, level, archive_on);
        doc.to_string()
    }

    #[test]
    fn premium_choices_change_only_top_level_keys() {
        let result = premium(
            "# terse_agent = true is legacy\nterse_agent = \"full\"\n\n\
             [updates]\nauto_update = true\n\n\
             [profiles.cloud]\ncompression_level = \"max\"\nterse_agent = \"lite\"\n",
            "lite",
            false,
        );
        let table: toml::Table = result.parse().unwrap();
        assert_eq!(table["compression_level"].as_str(), Some("lite"));
        assert!(!table.contains_key("terse_agent"), "{result}");
        let cloud = &table["profiles"]["cloud"];
        assert_eq!(cloud["compression_level"].as_str(), Some("max"));
        assert_eq!(cloud["terse_agent"].as_str(), Some("lite"));
    }

    /// Comments that mention a key or table are not that key or table.
    #[test]
    fn premium_choices_ignore_comments() {
        let comments = "# compression_level = \"max\"\n# [archive]\nmax_ram_percent = 7\n";
        let result = premium(comments, "standard", true);
        assert!(result.contains(comments), "comments stay: {result}");
        let table: toml::Table = result.parse().unwrap();
        assert_eq!(table["compression_level"].as_str(), Some("standard"));
        assert_eq!(table["archive"]["enabled"].as_bool(), Some(true));

        assert_eq!(premium(comments, "off", false), comments);
    }

    #[test]
    fn project_root_is_saved_top_level_and_the_stray_copy_removed() {
        let iso = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
            std::fs::write(
                dir.join("config.toml"),
                "# project_root = \"/example\"\n\
                 [proxy]\nproject_root = \"/srv/proxy\"\n\n\
                 [updates]\nauto_update = false\nproject_root = \"/old\"\n",
            )
            .unwrap();
        });
        let path = iso.path().join("config.toml");
        // A Windows path: unescaped, `\U` made the whole file invalid TOML.
        let root = r"C:\Users\me\code";
        save_default_project_root(&path, root).unwrap();

        let saved = std::fs::read_to_string(&path).unwrap();
        let config: lean_ctx::core::config::Config = toml::from_str(&saved).unwrap();
        assert_eq!(config.project_root.as_deref(), Some(root), "{saved}");
        let table: toml::Table = saved.parse().unwrap();
        assert_eq!(table["proxy"]["project_root"].as_str(), Some("/srv/proxy"));
        let updates = table["updates"].as_table().unwrap();
        assert!(!updates.contains_key("project_root"), "{saved}");
        assert_eq!(updates["auto_update"].as_bool(), Some(false));
        assert!(saved.contains("# project_root = \"/example\""), "{saved}");
    }
}

pub(crate) fn configure_tool_profile() {
    use lean_ctx::terminal_ui;
    use std::io::Write;

    let cfg = lean_ctx::core::config::Config::load();
    let current = cfg.tool_profile_effective();
    let pinned = cfg.tool_profile.is_some() || std::env::var("LEAN_CTX_TOOL_PROFILE").is_ok();

    // An explicitly pinned non-power profile is a deliberate, bounded choice —
    // don't re-nag. Power (pinned or legacy fallback) re-prompts because it
    // advertises every tool schema, the single largest fixed cost (#575).
    if pinned && !matches!(current, lean_ctx::core::tool_profiles::ToolProfile::Power) {
        terminal_ui::print_status_ok(&format!(
            "Tool profile: {} ({} tools)",
            current.as_str(),
            current.tool_count()
        ));
        return;
    }

    let dim = "\x1b[2m";
    let bold = "\x1b[1m";
    let cyan = "\x1b[36m";
    let rst = "\x1b[0m";

    let registry_count = lean_ctx_server::server::registry::tool_count();
    let lazy_count = lean_ctx::tool_defs::core_tool_names().len();

    println!("  {dim}Control how many MCP tool schemas your AI agent sees.{rst}");
    println!("  {dim}Fewer advertised tools = less context overhead. Every tool stays{rst}");
    println!("  {dim}callable through ctx_call, even when its schema is not advertised.{rst}");
    println!();
    println!(
        "  {cyan}lean{rst}      — {lazy_count} tools  {dim}(lazy core, recommended — lowest token overhead){rst}"
    );
    println!(
        "  {cyan}minimal{rst}   — 5 tools  {dim}(ctx_read, ctx_shell, ctx_search, ctx_glob, ctx_tree){rst}"
    );
    println!("  {cyan}standard{rst}  — 16 tools  {dim}(balanced set for most workflows){rst}");
    println!(
        "  {cyan}power{rst}     — {registry_count} tools  {dim}(everything advertised, costs the most context){rst}"
    );
    println!();
    print!("  Tool profile? {bold}[lean/minimal/standard/power]{rst} {dim}(default: lean){rst} ");
    std::io::stdout().flush().ok();

    let mut profile_input = String::new();
    let profile_name = if std::io::stdin().read_line(&mut profile_input).is_ok() {
        let trimmed = profile_input.trim().to_lowercase();
        match trimmed.as_str() {
            "minimal" | "min" => "minimal",
            "standard" | "std" => "standard",
            "power" | "full" | "all" => "power",
            _ => "lean",
        }
    } else {
        "lean"
    };

    if profile_name == "lean" {
        match lean_ctx::core::tool_profiles::clear_profile_in_config() {
            Ok(()) => terminal_ui::print_status_ok(&format!(
                "Tool profile: lean ({lazy_count} tools advertised, all reachable via ctx_call)"
            )),
            Err(e) => terminal_ui::print_status_warn(&format!("Could not save tool profile: {e}")),
        }
        return;
    }

    match lean_ctx::core::tool_profiles::set_profile_in_config(profile_name) {
        Ok(()) => {
            let profile = lean_ctx::core::tool_profiles::ToolProfile::parse(profile_name)
                .unwrap_or(lean_ctx::core::tool_profiles::ToolProfile::Standard);
            let count = match &profile {
                lean_ctx::core::tool_profiles::ToolProfile::Power => registry_count,
                other => other.tool_count(),
            };
            terminal_ui::print_status_ok(&format!("Tool profile: {profile_name} ({count} tools)"));
        }
        Err(e) => {
            terminal_ui::print_status_warn(&format!("Could not save tool profile: {e}"));
        }
    }
}

pub(crate) fn configure_premium_features(home: &std::path::Path) {
    use lean_ctx::terminal_ui;
    use std::io::Write;

    let config_path = lean_ctx::core::config::Config::path()
        .unwrap_or_else(|| home.join(".config/lean-ctx").join("config.toml"));

    let dim = "\x1b[2m";
    let bold = "\x1b[1m";
    let cyan = "\x1b[36m";
    let rst = "\x1b[0m";

    // Unified Compression Level (replaces terse_agent + output_density)
    println!("\n  {bold}Compression Level{rst} {dim}(controls all token optimization layers){rst}");
    println!("  {dim}Applies to tool output, agent prompts, and protocol mode.{rst}");
    println!();
    println!("  {cyan}off{rst}      — No compression (full verbose output)");
    println!(
        "  {cyan}lite{rst}     — Light: concise output, basic terse filtering {dim}(~25% savings){rst}"
    );
    println!(
        "  {cyan}standard{rst} — Dense output + compact protocol + pattern-aware {dim}(~45% savings){rst}"
    );
    println!(
        "  {cyan}max{rst}      — Expert mode: TDD protocol, all layers active {dim}(~65% savings){rst}"
    );
    println!();
    print!("  Compression level? {bold}[off/lite/standard/max]{rst} {dim}(default: off){rst} ");
    std::io::stdout().flush().ok();

    let mut level_input = String::new();
    let level = if std::io::stdin().read_line(&mut level_input).is_ok() {
        match level_input.trim().to_lowercase().as_str() {
            "lite" => "lite",
            "standard" | "std" => "standard",
            "max" => "max",
            _ => "off",
        }
    } else {
        "off"
    };

    // Tool Result Archive
    println!(
        "\n  {bold}Tool Result Archive{rst} {dim}(zero-loss: large outputs archived, retrievable via ctx_expand){rst}"
    );
    print!("  Enable auto-archive? {bold}[Y/n]{rst} ");
    std::io::stdout().flush().ok();

    let mut archive_input = String::new();
    let archive_on = if std::io::stdin().read_line(&mut archive_input).is_ok() {
        let a = archive_input.trim().to_lowercase();
        a.is_empty() || a == "y" || a == "yes"
    } else {
        true
    };

    // Single atomic write. Only claim success — and only inject the rules prompt —
    // once the config has genuinely been persisted; a swallowed write error here
    // is exactly what made setup report settings it never applied (#415).
    let saved = lean_ctx::config_io::edit_toml_document(&config_path, |doc| {
        Ok(apply_premium_choices(doc, level, archive_on))
    });
    match saved {
        Ok((compression_status, archive_status)) => {
            compression_status.emit();
            let home = dirs::home_dir().unwrap_or_default();
            let result = lean_ctx::rules_inject::inject_all_rules(&home);
            if !result.updated.is_empty() {
                terminal_ui::print_status_ok(&format!(
                    "Updated {} rules file(s) with compression prompt",
                    result.updated.len()
                ));
            }
            if let Some(status) = archive_status {
                status.emit();
            }
        }
        Err(e) => {
            terminal_ui::print_status_warn(&format!(
                "Could not save settings to {}: {e}",
                config_path.display()
            ));
            terminal_ui::print_status_warn(
                "Premium features were not applied — re-run `lean-ctx setup` or edit config.toml manually",
            );
        }
    }
}

/// A setup status line whose emission is deferred until the underlying config
/// write succeeds, so the wizard never reports a setting it failed to persist.
struct StatusLine {
    skip: bool,
    msg: String,
}

impl StatusLine {
    fn ok(msg: String) -> Self {
        Self { skip: false, msg }
    }
    fn skip(msg: String) -> Self {
        Self { skip: true, msg }
    }
    fn emit(&self) {
        if self.skip {
            lean_ctx::terminal_ui::print_status_skip(&self.msg);
        } else {
            lean_ctx::terminal_ui::print_status_ok(&self.msg);
        }
    }
}
