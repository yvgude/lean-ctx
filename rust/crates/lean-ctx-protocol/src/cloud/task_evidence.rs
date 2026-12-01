// SPDX-License-Identifier: Apache-2.0
//! Task evidence v1 (`leanctx.cloud.task-evidence/v1`, trace per change):
//! what the engine pins for a closed Cloud task so LeanCTX Cloud can join a
//! landed change to the context its agent saw.
//!
//! `POST /v1/vaults/{vault}/tasks/{n}/evidence`, sent once when the engine's
//! agent submits or verifies the task, signed by the instance key (Ed25519
//! over [`TASK_EVIDENCE_DOMAIN`] ‖ canonical_json(`{evidence, key_id}`)).
//!
//! Content-free by construction: ids, `sha256:` digests, chain hashes and
//! counts. The task receipt it digests stays on the machine; anyone with the
//! machine recomputes [`TaskEvidenceV1::receipt_digest`] from
//! `lean-ctx task trace <task> --json`. A session leaves only as its keyed
//! `session_ref` (`hs_` and 32 hex characters under the engine-local
//! receipts key, the envelope ref of the same session).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::metrics_v2::{KeyId, SignatureHex};
use crate::ValidationError;

pub const TASK_EVIDENCE_SCHEMA: &str = "leanctx.cloud.task-evidence/v1";
/// Domain of the evidence signature (instance key).
pub const TASK_EVIDENCE_DOMAIN: &str = "leanctx.cloud.task-evidence.v1\n";
/// The `features` entry of a Cloud that takes task evidence.
pub const FEATURE_CHANGE_TRACE: &str = "change_trace";
/// The receipt schema every evidence digests.
pub const TASK_RECEIPT_SCHEMA: &str = "leanctx.task-receipt/v1";
/// At most this many sessions per evidence (as per task receipt).
pub const MAX_EVIDENCE_SESSIONS: usize = 64;
/// At most this many distinct policy digests per evidence.
pub const MAX_POLICY_DIGESTS: usize = 16;
/// At most this many gaps per session.
pub const MAX_SESSION_GAPS: usize = 16;
const MAX_GAP_LEN: usize = 64;
const MAX_CHAIN_HASH_LEN: usize = 128;

/// `POST` path of task `number` in `vault`, relative to the engine API base.
#[must_use]
pub fn evidence_route(vault: &str, number: u64) -> String {
    format!("/vaults/{vault}/tasks/{number}/evidence")
}

fn id_like(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// `sha256:` and 64 lowercase hex characters.
#[must_use]
pub fn is_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// A chain hash as the local chains write it: 1–128 hex characters.
#[must_use]
pub fn is_chain_hash(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CHAIN_HASH_LEN
        && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One session of the task, as counts and chain heads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEvidenceV1 {
    /// `^[A-Za-z0-9._:-]{1,64}$`, keyed: never the session id.
    pub session_ref: String,
    pub ledger_last_hash: Option<String>,
    pub audit_last_hash: Option<String>,
    /// Governed deliveries of the session's MCP tasks.
    pub deliveries: u64,
    /// Items withheld from those deliveries.
    pub withheld: u64,
    /// Distinct agents the engine evidence names (a count, never a name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<u64>,
    /// The session's receipt gaps (`no_ledger_evidence`, …).
    pub gaps: Vec<String>,
}

/// The `leanctx.cloud.task-evidence/v1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEvidenceV1 {
    pub schema: String,
    pub vault: String,
    pub task_id: String,
    pub brief_digest: Option<String>,
    pub receipt_digest: String,
    pub chain_broken: bool,
    pub sessions: Vec<SessionEvidenceV1>,
    pub policy_digests: Vec<String>,
}

impl TaskEvidenceV1 {
    /// Check every closed-contract rule of the schema.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let fail = |what: &str| Err(ValidationError::new(format!("task evidence: {what}")));
        if self.schema != TASK_EVIDENCE_SCHEMA {
            return fail("schema");
        }
        if !id_like(&self.vault, 128) {
            return fail("vault");
        }
        if !id_like(&self.task_id, 128) {
            return fail("task_id");
        }
        if self
            .brief_digest
            .as_deref()
            .is_some_and(|d| !is_sha256_digest(d))
        {
            return fail("brief_digest");
        }
        if !is_sha256_digest(&self.receipt_digest) {
            return fail("receipt_digest");
        }
        if self.sessions.len() > MAX_EVIDENCE_SESSIONS {
            return fail("too many sessions");
        }
        let mut refs = BTreeSet::new();
        for session in &self.sessions {
            if !id_like(&session.session_ref, 64) || !refs.insert(&session.session_ref) {
                return fail("session_ref");
            }
            for hash in [&session.ledger_last_hash, &session.audit_last_hash]
                .into_iter()
                .flatten()
            {
                if !is_chain_hash(hash) {
                    return fail("chain hash");
                }
            }
            if session.gaps.len() > MAX_SESSION_GAPS
                || session.gaps.iter().any(|g| {
                    g.is_empty()
                        || g.len() > MAX_GAP_LEN
                        || !g.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                })
            {
                return fail("gaps");
            }
        }
        if self.policy_digests.len() > MAX_POLICY_DIGESTS
            || self.policy_digests.iter().any(|d| !is_sha256_digest(d))
            || self.policy_digests.iter().collect::<BTreeSet<_>>().len()
                != self.policy_digests.len()
        {
            return fail("policy_digests");
        }
        Ok(())
    }

    /// The bytes the instance key signs: the domain and the canonical form
    /// of `{evidence, key_id}`.
    pub fn signing_input(&self, key_id: &KeyId) -> Result<Vec<u8>, ValidationError> {
        let evidence = serde_json::to_value(self)
            .map_err(|e| ValidationError::new(format!("task evidence: encode: {e}")))?;
        super::signing_input(
            TASK_EVIDENCE_DOMAIN,
            &serde_json::json!({ "evidence": evidence, "key_id": key_id.as_str() }),
        )
    }

    #[must_use]
    pub fn signed(self, key_id: KeyId, signature: SignatureHex) -> TaskEvidenceRequestV1 {
        TaskEvidenceRequestV1 {
            evidence: self,
            key_id,
            signature,
        }
    }
}

/// The request body: the evidence with its instance signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEvidenceRequestV1 {
    pub evidence: TaskEvidenceV1,
    pub key_id: KeyId,
    pub signature: SignatureHex,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One way to spoil an evidence document.
    type Spoil = Box<dyn Fn(&mut TaskEvidenceV1)>;

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn evidence() -> TaskEvidenceV1 {
        TaskEvidenceV1 {
            schema: TASK_EVIDENCE_SCHEMA.into(),
            vault: "vault_1".into(),
            task_id: "42".into(),
            brief_digest: Some(digest('c')),
            receipt_digest: digest('a'),
            chain_broken: false,
            sessions: vec![SessionEvidenceV1 {
                session_ref: format!("hs_{}", "0".repeat(32)),
                ledger_last_hash: Some("ab".repeat(32)),
                audit_last_hash: None,
                deliveries: 2,
                withheld: 1,
                agents: Some(1),
                gaps: vec!["no_context_delivery".into()],
            }],
            policy_digests: vec![digest('b')],
        }
    }

    #[test]
    fn a_closed_evidence_validates() {
        evidence().validate().unwrap();
        let wire = serde_json::to_value(evidence()).unwrap();
        assert_eq!(wire["schema"], TASK_EVIDENCE_SCHEMA);
        assert!(wire["sessions"][0].get("session_id").is_none());
    }

    #[test]
    fn content_shaped_values_are_refused() {
        let cases: Vec<Spoil> = vec![
            Box::new(|e| e.schema = "x".into()),
            Box::new(|e| e.task_id = "a b".into()),
            Box::new(|e| e.receipt_digest = "sha256:XYZ".into()),
            Box::new(|e| e.brief_digest = Some("plain text".into())),
            Box::new(|e| e.sessions[0].session_ref = "s".repeat(65)),
            Box::new(|e| e.sessions[0].ledger_last_hash = Some("/home/me".into())),
            Box::new(|e| e.sessions[0].gaps = vec!["Free Text".into()]),
            Box::new(|e| e.policy_digests.push(digest('b'))),
            Box::new(|e| e.sessions.push(e.sessions[0].clone())),
        ];
        for (i, change) in cases.iter().enumerate() {
            let mut e = evidence();
            change(&mut e);
            assert!(e.validate().is_err(), "case {i}");
        }
    }

    #[test]
    fn the_signature_covers_evidence_and_key_id() {
        let key = KeyId::new("0123456789abcdef").unwrap();
        let input = evidence().signing_input(&key).unwrap();
        assert!(input.starts_with(TASK_EVIDENCE_DOMAIN.as_bytes()));
        let mut other = evidence();
        other.chain_broken = true;
        assert_ne!(input, other.signing_input(&key).unwrap());
        assert_eq!(
            evidence_route("vault_1", 42),
            "/vaults/vault_1/tasks/42/evidence"
        );
    }
}
