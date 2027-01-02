// SPDX-License-Identifier: Apache-2.0

//! `lean-ctx hook govern` — the governor's single PostToolUse handler for
//! Claude Code (governor design v1, slices 2 and 9).
//!
//! It only ever edits the *newest* tool result the host hands it, through the
//! documented `PostToolUse.hookSpecificOutput.updatedToolOutput` channel, and
//! otherwise emits nothing (the documented no-op: the host keeps the native
//! result byte for byte). Earlier turns, the system prompt and the tool list
//! are never touched, so no provider cache prefix is invalidated.
//!
//! Rules, first match wins:
//! - **R1.read** — the existing re-read dedup ([`super::read_dedup`]), now one
//!   rule of the governor instead of its own hook.
//! - **R1.bash** — an identical re-run of a pure viewer command (`cat`, `ls`,
//!   `git status` …) with no edit or side-effecting command in between.
//! - **R2** — strictly lossless repeat collapse of large, non-diagnostic Bash
//!   output ([`lean_ctx::core::patterns::lossless_collapse`]).
//! - **R4** — template collapse of large Bash output whose lines differ only in
//!   timestamps, numbers or ids ([`lean_ctx::core::patterns::template_collapse`]);
//!   the full output goes to the archive and the result names its id. Unlike
//!   R2 it also runs on output with error lines: those stay visible line by
//!   line, and on file viewers unless they read code or data files
//!   (`bash::r4_may_collapse`). A live rule beats a shadow one; among
//!   shadow rules R2 wins.
//! - **R3** — output already in context; shadow only in v1.
//! - **R5** — the first whole-file Read of a large code file comes as its
//!   outline (symbols with line spans); a second whole-file Read returns the
//!   full content ([`outline`]). Checked before R1.read.
//! - **R6** — a large native Grep `content` result comes in ripgrep's
//!   `--heading` layout: each file path once, then its `N:` match and `N-`
//!   context lines ([`grep`]). Strictly lossless; without it no Grep result
//!   was ever shaped, since `hook rewrite-enforce` never compresses.
//!
//! Code Mode ([`repl`]): a tool call made by a REPL script (`tool_use_id`
//! `repl_…`) returns the script's data, so it is never rewritten and leaves
//! no R1/R3 record (the model has not seen it). R2, R4 and R5 still decide on
//! it; their view is remembered, and the REPL's own result, which is what the
//! model reads, gets that view wherever it carries the native output verbatim.
//!
//! Every rule runs under a mode: `on` replaces the result, `shadow` writes
//! only a decision receipt, `off` skips it. Built in, R1.bash, R2 and R4 are
//! `shadow` (O-3, O-5) and R1.read keeps today's live read-dedup behaviour; a
//! governor install writes the measured modes (R1.read, R1.bash, R2, R4 `on`,
//! R3 `shadow`; owner decision 2026-11-01) to `[governor]` in the config, and
//! `LEAN_CTX_GOVERNOR_*` override the file ([`Policy::load`]). A receipt goes to the savings ledger only after
//! the output has been printed within the deadline, so a receipt never claims
//! a replacement the host did not get.
//!
//! Reliability: one internal deadline ([`DEADLINE`]) covers stdin and the
//! decision; past it the hook prints nothing and the host keeps the native
//! output. The installer additionally sets an explicit 5 s host timeout.

mod account;
mod bash;
mod diagnostics;
mod enforce;
mod grep;
mod outline;
mod repl;
#[cfg(test)]
mod tests;

use std::sync::mpsc;
use std::time::Duration;

use super::read_dedup;

pub use account::handle_govern_account;
#[cfg(test)]
pub(crate) use enforce::enforce_decision;
pub use enforce::handle_rewrite_enforce;

/// Internal deadline for the whole hook (stdin + decision). Past it the hook
/// emits nothing and the host keeps the native output.
pub(crate) const DEADLINE: Duration = Duration::from_millis(1500);

/// Host timeout the installer writes for every governor hook, in seconds.
pub(crate) const HOST_TIMEOUT_SECS: u64 = 5;

/// Smallest saving worth a replacement (design §2 G).
const MIN_SAVED_TOKENS: usize = 128;

/// Version of the rule triggers and thresholds, carried in every receipt.
const RULE_VERSION: u32 = 1;

/// Host label in receipts. CodeBuddy sends Claude Code's payloads and sets
/// `CODEBUDDY_SESSION_ID` for its hook commands.
fn host_label() -> &'static str {
    if std::env::var_os("CODEBUDDY_SESSION_ID").is_some() {
        "codebuddy"
    } else {
        "claude-code"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleMode {
    Off,
    Shadow,
    On,
}

impl RuleMode {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => Some(Self::Off),
            "shadow" | "log" | "log-only" => Some(Self::Shadow),
            "on" | "1" | "true" | "yes" => Some(Self::On),
            _ => None,
        }
    }

    fn from_env(var: &str, default: Self) -> Self {
        std::env::var(var)
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(default)
    }
}

/// Effective mode per rule: `LEAN_CTX_GOVERNOR` caps every rule, the
/// per-rule variables pick within that cap. R3 can never exceed `shadow` in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    pub r1_read: RuleMode,
    pub r1_bash: RuleMode,
    pub r2: RuleMode,
    pub r3: RuleMode,
    pub r4: RuleMode,
    pub r5: RuleMode,
    pub r6: RuleMode,
}

impl Policy {
    /// Per rule, first that is set: `LEAN_CTX_GOVERNOR_<RULE>`, the `[governor]`
    /// config key (a governor install writes the measured modes there), the
    /// built-in default (R1.read and R5 on, the rest shadow).
    pub(crate) fn load() -> Self {
        Self::resolve(&lean_ctx::core::config::Config::load().governor)
    }

    pub(crate) fn resolve(cfg: &lean_ctx::core::config::governor::GovernorConfig) -> Self {
        let cap = RuleMode::from_env("LEAN_CTX_GOVERNOR", RuleMode::On);
        let rule = |key: &str, var: &str, builtin: RuleMode| {
            let configured = cfg.get(key).and_then(RuleMode::parse).unwrap_or(builtin);
            RuleMode::from_env(var, configured).min(cap)
        };
        Self {
            r1_read: rule("r1_read", "LEAN_CTX_GOVERNOR_R1_READ", RuleMode::On),
            r1_bash: rule("r1_bash", "LEAN_CTX_GOVERNOR_R1_BASH", RuleMode::Shadow),
            r2: rule("r2", "LEAN_CTX_GOVERNOR_R2", RuleMode::Shadow),
            r3: rule("r3", "LEAN_CTX_GOVERNOR_R3", RuleMode::Shadow).min(RuleMode::Shadow),
            r4: rule("r4", "LEAN_CTX_GOVERNOR_R4", RuleMode::Shadow),
            r5: rule("r5", "LEAN_CTX_GOVERNOR_R5", RuleMode::On),
            r6: rule("r6", "LEAN_CTX_GOVERNOR_R6", RuleMode::Shadow),
        }
    }
}

/// A decision receipt, written after the output was delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub rule_id: &'static str,
    pub mode: RuleMode,
    pub baseline_tokens: usize,
    pub actual_tokens: usize,
    pub session_hash: String,
}

impl Receipt {
    fn decision(&self) -> &'static str {
        if self.mode == RuleMode::On {
            "applied"
        } else {
            "shadow"
        }
    }

    fn record(&self) {
        let would_save = self.baseline_tokens.saturating_sub(self.actual_tokens);
        let delivered = if self.mode == RuleMode::On {
            self.actual_tokens
        } else {
            self.baseline_tokens
        };
        lean_ctx::core::savings_ledger::record_governor_event(
            self.baseline_tokens,
            delivered,
            lean_ctx::core::savings_ledger::event::GovernorReceipt {
                rule_id: self.rule_id.to_string(),
                rule_version: RULE_VERSION,
                decision: self.decision().to_string(),
                host: host_label().to_string(),
                session_hash: self.session_hash.clone(),
                would_save_tokens: would_save as u64,
            },
        );
    }
}

/// What the hook does: `output` empty = passthrough.
#[derive(Debug, Default)]
pub(crate) struct Decision {
    pub output: String,
    pub receipt: Option<Receipt>,
    /// Stats of an applied R1.read hit (dashboard counters, as before).
    read_stats: Option<read_dedup::DedupHit>,
    /// The payload's `session_id` when the hook handled a host tool call
    /// (never one of LeanCTX's own MCP tools, which the MCP server counts
    /// itself): the host session whose hook-call counter this call bumps, so
    /// that session's MCP server does not report it as empty.
    hook_session: Option<String>,
    /// The text that replaced the native output (stdout or file content) of
    /// an applied content rule (R2, R4, R5); [`repl`] replays it into a Code
    /// Mode REPL result.
    view: Option<String>,
    /// The texts whose tokens the receipt still lacks: its rule decided on
    /// bytes, and [`account`] counts them once the host has its answer.
    uncounted: Option<account::Texts>,
}

impl Decision {
    /// The savings stats entry of an applied rule (`governor:<rule>`, the
    /// native tokens, the delivered tokens), so `gain` and the cockpit count
    /// what the governor actually saved. Shadow decisions deliver the native
    /// result and save nothing; an applied R1.read hit already records its
    /// own counters (`read_stats`).
    pub(crate) fn applied_stats(&self) -> Option<(String, usize, usize)> {
        let r = self.receipt.as_ref()?;
        (r.mode == RuleMode::On && self.read_stats.is_none() && !self.output.is_empty()).then(
            || {
                (
                    format!("governor:{}", r.rule_id),
                    r.baseline_tokens,
                    r.actual_tokens,
                )
            },
        )
    }

    fn from_rule(
        mode: RuleMode,
        output: String,
        rule_id: &'static str,
        baseline: usize,
        actual: usize,
        session_id: &str,
    ) -> Self {
        let receipt = Receipt {
            rule_id,
            mode,
            baseline_tokens: baseline,
            actual_tokens: actual,
            session_hash: read_dedup::session_hash(session_id),
        };
        Self {
            output: if mode == RuleMode::On {
                output
            } else {
                String::new()
            },
            receipt: Some(receipt),
            read_stats: None,
            hook_session: None,
            view: None,
            uncounted: None,
        }
    }

    /// A decision made on bytes: the receipt's token counts stay zero until
    /// [`Self::count`] fills them in, after the answer has been delivered.
    fn uncounted(
        mode: RuleMode,
        output: String,
        rule_id: &'static str,
        native: &str,
        delivered: &str,
        session_id: &str,
    ) -> Self {
        let mut decision = Self::from_rule(mode, output, rule_id, 0, 0, session_id);
        decision.uncounted = Some(account::Texts {
            native: native.to_owned(),
            delivered: delivered.to_owned(),
        });
        decision
    }

    /// Fill in the exact token counts of an [`Self::uncounted`] decision.
    fn count(&mut self) {
        if let (Some(texts), Some(receipt)) = (self.uncounted.take(), self.receipt.as_mut()) {
            receipt.baseline_tokens = lean_ctx::core::tokens::count_tokens(&texts.native);
            receipt.actual_tokens = lean_ctx::core::tokens::count_tokens(&texts.delivered);
        }
    }

    /// Book the delivered decision: savings counters and the ledger receipt.
    fn book(&self) {
        if let Some((key, native, delivered)) = self.applied_stats() {
            lean_ctx::core::stats::record(&key, native, delivered);
            lean_ctx::core::stats::flush();
        }
        if let Some(receipt) = &self.receipt {
            receipt.record();
        }
    }

    /// Attach the replacement text of an applied rule; a shadow decision
    /// delivers nothing and keeps none.
    fn with_view(mut self, view: String) -> Self {
        if !self.output.is_empty() {
            self.view = Some(view);
        }
        self
    }
}

pub fn handle_govern() {
    if super::is_disabled() {
        return;
    }
    let policy = Policy::load();
    let decision = run_with_deadline(DEADLINE, move || {
        super::read_stdin_with_timeout(DEADLINE)
            .map(|input| decide(&input, &policy))
            .unwrap_or_default()
    });
    let Some(mut decision) = decision else {
        return;
    };
    if !decision.output.is_empty() {
        use std::io::Write;
        let mut out = std::io::stdout();
        if out
            .write_all(decision.output.as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            return;
        }
    }
    if let Some(hit) = &decision.read_stats {
        hit.record_stats();
    }
    // The host waits for this process, so counting tokens happens in another
    // one; only when that cannot start is the wait taken here.
    if decision.uncounted.is_none() || !account::hand_over(&decision) {
        decision.count();
        decision.book();
    }
    if let Some(session) = &decision.hook_session {
        lean_ctx::core::telemetry_features::record_hook_call(session);
    }
}

/// Run `work` under a hard deadline. `None` = too slow: the caller emits
/// nothing and the host keeps the native output. The worker is abandoned
/// (it only sends to a channel and dies with the process); its record writes
/// are atomic, so an abandoned write cannot leave a torn record.
pub(crate) fn run_with_deadline<T, F>(deadline: Duration, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(deadline).ok()
}

/// The governor decision for one hook payload. Pure apart from the
/// per-session record files under the temp dir and, on a compaction or clear,
/// the data dir's `last_compaction.json` marker.
pub(crate) fn decide(input: &str, policy: &Policy) -> Decision {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(input) else {
        return Decision::default();
    };
    let session_id = v.get("session_id").and_then(|s| s.as_str()).unwrap_or("");
    match v.get("hook_event_name").and_then(|e| e.as_str()) {
        // Under the governor these events reach `hook govern`, never `hook
        // observe`, so the compaction marker the MCP server watches is written
        // here as well; without it the next read stays an `[unchanged]` stub.
        Some("PreCompact" | "PostCompact") => {
            purge(session_id);
            super::observe::record_compaction_now();
            return Decision::default();
        }
        Some("SessionStart") => {
            let source = v.get("source").and_then(|s| s.as_str()).unwrap_or("");
            if matches!(source, "clear" | "compact" | "resume") {
                purge(session_id);
            }
            if matches!(source, "clear" | "compact") {
                super::observe::record_compaction_now();
            }
            return Decision::default();
        }
        Some("PostToolUse") | None => {}
        Some(_) => return Decision::default(),
    }
    if session_id.is_empty() {
        return Decision::default();
    }
    let tool = super::payload::resolve_tool_name(&v);
    // A tool call made by a Code Mode REPL script: its result is the script's
    // data, so it is never rewritten (only remembered for the REPL result).
    if repl::is_inner_call(&v) {
        return repl::inner(&v, tool.as_deref(), policy, session_id);
    }
    let mut decision = match tool.as_deref() {
        Some(repl::REPL_TOOL) => repl::shape(&v, policy, session_id),
        Some(repl::POLL_TOOL) => repl::shape_poll(&v, policy, session_id),
        Some("Read") => read(&v, policy, session_id),
        Some(name) if read_dedup::CTX_READ_TOOLS.contains(&name) => r1_read(&v, policy, session_id),
        Some("Bash") => bash::decide(&v, policy, session_id, bash::Scope::Model),
        Some("Grep") => grep::decide(&v, policy, session_id),
        Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit") => {
            bash::bump_epoch(session_id);
            Decision::default()
        }
        _ => Decision::default(),
    };
    if tool.as_deref().is_some_and(counts_as_hook_call) {
        decision.hook_session = Some(session_id.to_owned());
    }
    decision
}

/// Whether a handled tool call counts toward `mcp.session.hook_calls`:
/// LeanCTX's own MCP tools (`mcp__lean-ctx__*`, e.g. `ctx_read` under the
/// R1 matcher) are already counted by the MCP server and stay out.
fn counts_as_hook_call(tool: &str) -> bool {
    !["mcp__lean-ctx__", "mcp__lean_ctx__"]
        .iter()
        .any(|prefix| tool.starts_with(prefix))
}

fn purge(session_id: &str) {
    if !session_id.is_empty() {
        read_dedup::purge_session(session_id);
    }
}

/// Native Read: R5 first. A live outline answers alone (and leaves no R1
/// record, so the later whole-file Read is not mistaken for a re-read); a
/// shadow outline only keeps its receipt when R1.read has nothing to say.
fn read(v: &serde_json::Value, policy: &Policy, session_id: &str) -> Decision {
    match outline::decide(v, policy, session_id) {
        Some(d) if policy.r5 == RuleMode::On => d,
        Some(shadow) => {
            let r1 = r1_read(v, policy, session_id);
            if r1.receipt.is_some() { r1 } else { shadow }
        }
        None => r1_read(v, policy, session_id),
    }
}

fn r1_read(v: &serde_json::Value, policy: &Policy, session_id: &str) -> Decision {
    if policy.r1_read == RuleMode::Off {
        return Decision::default();
    }
    let Some(hit) = read_dedup::dedup_hit_governed(v) else {
        return Decision::default();
    };
    if hit.original_tokens.saturating_sub(hit.stub_tokens) < MIN_SAVED_TOKENS {
        return Decision::default();
    }
    let mut decision = Decision::from_rule(
        policy.r1_read,
        hit.output.clone(),
        "R1.read",
        hit.original_tokens,
        hit.stub_tokens,
        session_id,
    );
    if policy.r1_read == RuleMode::On {
        decision.read_stats = Some(hit);
    }
    decision
}
