// SPDX-License-Identifier: Apache-2.0

//! Exact token counts for a decision the governor made on bytes.
//!
//! The first count in a process loads the tokenizer, which takes many times
//! longer than the decision itself. A host waits until the hook process ends,
//! so `hook govern` hands both texts to a detached `hook govern-account`
//! process over a pipe (never a file) and returns; that process counts them
//! and writes the same savings counters and ledger receipt.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use super::{Decision, Receipt, RuleMode};

/// Native result and what the model got (or, in shadow, would have got).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Texts {
    pub native: String,
    pub delivered: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Job {
    rule: String,
    applied: bool,
    session_hash: String,
    texts: Texts,
}

/// The rules that decide on bytes; a job may name no other.
const RULES: [&str; 1] = ["R6"];

pub(super) fn encode(decision: &Decision) -> Option<Vec<u8>> {
    let receipt = decision.receipt.as_ref()?;
    serde_json::to_vec(&Job {
        rule: receipt.rule_id.to_owned(),
        applied: receipt.mode == RuleMode::On,
        session_hash: receipt.session_hash.clone(),
        texts: decision.uncounted.clone()?,
    })
    .ok()
}

/// The counted decision a job stands for; `None` for a malformed job.
pub(super) fn decode(job: &[u8]) -> Option<Decision> {
    let job: Job = serde_json::from_slice(job).ok()?;
    let rule_id = RULES.into_iter().find(|rule| *rule == job.rule)?;
    let mut decision = Decision {
        // Only whether a replacement was delivered matters for the counters.
        output: if job.applied {
            job.texts.delivered.clone()
        } else {
            String::new()
        },
        receipt: Some(Receipt {
            rule_id,
            mode: if job.applied {
                RuleMode::On
            } else {
                RuleMode::Shadow
            },
            baseline_tokens: 0,
            actual_tokens: 0,
            session_hash: job.session_hash,
        }),
        uncounted: Some(job.texts),
        ..Decision::default()
    };
    decision.count();
    Some(decision)
}

/// Start the counting process and give it the job. `false`: nothing was
/// handed over and the caller counts itself.
pub(super) fn hand_over(decision: &Decision) -> bool {
    let Some(job) = encode(decision) else {
        return false;
    };
    let mut command = Command::new(crate::hook_handlers::resolve_binary());
    command
        .args(["hook", "govern-account"])
        .stdin(Stdio::piped())
        // Not the hook's own pipes: the host reads those until they close.
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Outlives a host that ends the hook's process group.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    // A job cut off here does not parse in the child, so it books nothing and
    // counting it in this process instead cannot book it twice.
    child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(&job).is_ok())
}

/// `lean-ctx hook govern-account`: count and book one job from stdin.
pub fn handle_govern_account() {
    let mut job = Vec::new();
    if std::io::stdin().lock().read_to_end(&mut job).is_err() {
        return;
    }
    if let Some(decision) = decode(&job) {
        decision.book();
    }
}
