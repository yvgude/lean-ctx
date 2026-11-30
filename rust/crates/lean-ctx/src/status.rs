// SPDX-License-Identifier: Apache-2.0
use lean_ctx_time::UtcDateTime;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub schema_version: u32,
    pub generated_at: UtcDateTime,
    pub version: String,
    pub setup_report: Option<lean_ctx_ext::core::setup_report::SetupReport>,
    pub doctor_compact_passed: u32,
    pub doctor_compact_total: u32,
    pub mcp_targets: Vec<McpTargetStatus>,
    pub rules_targets: Vec<lean_ctx::rules_inject::RulesTargetStatus>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTargetStatus {
    pub name: String,
    pub detected: bool,
    pub config_path: String,
    pub state: String,
    pub note: Option<String>,
}

pub fn run_cli(args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    if help {
        println!("Usage:");
        println!("  lean-ctx status [--json]");
        return 0;
    }

    // Refresh the latest-version cache opportunistically (#563) so the
    // update hint below never advertises a stale "latest".
    lean_ctx::core::version_check::check_background();

    match build_status_report() {
        Ok((mut report, path)) => {
            let saved = save_report(&report, &path).map_err(|error| report.errors.push(error));
            let text = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());

            if json {
                println!("{text}");
            } else {
                print_human(&report, saved.is_ok().then_some(path.as_path()));
                if let Some(banner) = lean_ctx::core::version_check::get_update_banner() {
                    println!("\n{banner}");
                }
            }

            i32::from(!report.errors.is_empty())
        }
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

/// Persist a report as pretty JSON. A failed write is the report's error:
/// it was the one thing the command could not do, so it must not exit 0
/// (shared with `token-report`).
pub(crate) fn save_report<T: Serialize>(report: &T, path: &std::path::Path) -> Result<(), String> {
    let text = serde_json::to_string_pretty(report)
        .map_err(|error| format!("cannot serialize the report: {error}"))?;
    lean_ctx::config_io::write_atomic_with_backup(path, &text)
        .map_err(|error| format!("cannot save the report to {}: {error}", path.display()))
}

fn build_status_report() -> Result<(StatusReport, std::path::PathBuf), String> {
    let generated_at = UtcDateTime::now();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let home = dirs::home_dir().ok_or_else(|| "Cannot determine home directory".to_string())?;

    let mut warnings: Vec<String> = Vec::new();
    let errors: Vec<String> = Vec::new();

    let setup_report = {
        let path = lean_ctx_ext::core::setup_report::SetupReport::default_path()?;
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(s) => {
                    match serde_json::from_str::<lean_ctx_ext::core::setup_report::SetupReport>(&s)
                    {
                        Ok(r) => Some(r),
                        Err(e) => {
                            warnings.push(format!("setup report parse error: {e}"));
                            None
                        }
                    }
                }
                Err(e) => {
                    warnings.push(format!("setup report read error: {e}"));
                    None
                }
            }
        } else {
            None
        }
    };

    let (doctor_compact_passed, doctor_compact_total) = crate::doctor::compact_score();

    // MCP targets (registry based)
    let targets = lean_ctx::core::editor_registry::build_targets(&home);
    let mut mcp_targets: Vec<McpTargetStatus> = Vec::new();
    for t in &targets {
        let detected = t.detect_path.exists();
        let config_path = t.config_path.to_string_lossy().to_string();

        let state = if !detected {
            "not_detected".to_string()
        } else if !t.config_path.exists() {
            "missing_file".to_string()
        } else {
            match std::fs::read_to_string(&t.config_path) {
                Ok(s) => {
                    if s.contains("lean-ctx") {
                        "configured".to_string()
                    } else {
                        "missing_entry".to_string()
                    }
                }
                Err(e) => {
                    warnings.push(format!("mcp config read error for {}: {e}", t.name));
                    "read_error".to_string()
                }
            }
        };

        if detected {
            mcp_targets.push(McpTargetStatus {
                name: t.name.to_string(),
                detected,
                config_path,
                state,
                note: None,
            });
        }
    }

    if mcp_targets.is_empty() {
        warnings.push("no supported AI tools detected".to_string());
    }

    let rules_targets = lean_ctx::rules_inject::collect_rules_status(&home);

    let path = lean_ctx_ext::core::setup_report::status_report_path()?;

    let report = StatusReport {
        schema_version: 1,
        generated_at,
        version,
        setup_report,
        doctor_compact_passed,
        doctor_compact_total,
        mcp_targets,
        rules_targets,
        warnings,
        errors,
    };

    Ok((report, path))
}

fn print_human(report: &StatusReport, saved_to: Option<&std::path::Path>) {
    println!("lean-ctx status  v{}", report.version);
    let cfg = lean_ctx::core::config::Config::load();
    let hosts = dirs::home_dir()
        .map(|home| crate::doctor::shadow_hosts(&home))
        .unwrap_or_default();
    let (state, detail) = crate::doctor::shadow_status(cfg.shadow_mode, &hosts);
    if state == "active" && !lean_ctx::core::theme::no_color() {
        println!("  shadow_mode: \x1b[32m{state}\x1b[0m {detail}");
    } else {
        println!("  shadow_mode: {state} {detail}");
    }
    println!(
        "  doctor: {}/{}",
        report.doctor_compact_passed, report.doctor_compact_total
    );
    println!(
        "  usage: {}",
        lean_ctx::core::stats::display_calls_saved_line()
    );

    if let Some(setup) = &report.setup_report {
        println!(
            "  last setup: {}  success={}",
            setup.finished_at.to_rfc3339(),
            setup.success
        );
    } else if report.doctor_compact_passed == report.doctor_compact_total {
        println!("  last setup: (manual install — all checks pass)");
    } else {
        println!("  last setup: (none) — run `lean-ctx onboard` to configure");
    }

    let detected = report.mcp_targets.len();
    let configured = report
        .mcp_targets
        .iter()
        .filter(|t| t.state == "configured")
        .count();
    println!("  mcp: {configured}/{detected} configured (detected tools)");

    let rules_detected = report.rules_targets.iter().filter(|t| t.detected).count();
    let rules_up_to_date = report
        .rules_targets
        .iter()
        .filter(|t| t.detected && t.state == "up_to_date")
        .count();
    println!("  rules: {rules_up_to_date}/{rules_detected} up-to-date (detected tools)");
    for line in crate::doctor::empty_session_lines() {
        println!("  clients: {line}");
    }

    if !report.warnings.is_empty() {
        println!("  warnings: {}", report.warnings.len());
    }
    if !report.errors.is_empty() {
        println!("  errors: {}", report.errors.len());
    }
    for error in &report.errors {
        eprintln!("error: {error}");
    }
    if let Some(path) = saved_to {
        println!("  report saved: {}", path.display());
    }
}

#[cfg(test)]
mod tests {
    /// F9c: `status`/`token-report` used to ignore a failed report write and
    /// always exit 0. The failure is now the report's error.
    #[test]
    fn a_failed_report_write_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "a file, not a directory").unwrap();
        let error =
            super::save_report(&serde_json::json!({}), &blocker.join("status.json")).unwrap_err();
        assert!(error.contains("cannot save the report"), "{error}");

        let ok = dir.path().join("status.json");
        super::save_report(&serde_json::json!({ "a": 1 }), &ok).unwrap();
        assert!(std::fs::read_to_string(&ok).unwrap().contains("\"a\": 1"));
    }
}
