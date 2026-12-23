// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::tasks::claims::SessionIdentity;

fn key() -> ReceiptKey {
    ReceiptKey::from_bytes([7; 32])
}

fn identity(session: &str) -> SessionIdentity {
    SessionIdentity {
        agent: format!("agent-{session}"),
        session: Some(session.to_owned()),
        process: None,
    }
}

fn receipt(policy: &str) -> String {
    let doc = json!({
        "contract": "local-read/1",
        "kind": "task.receipt",
        "receipt_schema": TASK_RECEIPT_SCHEMA,
        "task": "42",
        "chain_broken": false,
        "sessions": [{
            "session_id": "app-session-1",
            "engine_sessions": ["e1"],
            "chain_broken": false,
            "ledger": "verified",
            "audit": "verified",
            "ledger_evidence": {"entries": 3, "first_hash": "aa", "last_hash": "ab12"},
            "audit_evidence": {"entries": 0, "first_hash": null, "last_hash": "/not/a/hash"},
            "agents": [{"agent_id": "claude-1", "client": "claude"}],
            "mcp_tasks": [{
                "task_id": "t1",
                "outcome": "completed",
                "deliveries": [
                    {"digest": "d1", "verified": true, "error": null,
                     "summary": {"withheld": 2, "policy_digest": policy}},
                    {"digest": "d2", "verified": true, "error": null,
                     "summary": {"withheld": 1, "policy_digest": "free text"}}
                ],
                "gaps": []
            }],
            "gaps": ["no_outcome"]
        }],
        "gaps": []
    });
    serde_json::to_string(&doc).unwrap()
}

#[test]
fn the_digest_covers_the_printed_bytes() {
    let mut hash = Sha256::new();
    hash.update(b"{\"a\":1}\n");
    assert_eq!(
        receipt_digest("{\"a\":1}"),
        format!("sha256:{}", hex::encode(hash.finalize()))
    );
}

#[test]
fn sessions_come_from_the_trace_then_the_caller_once() {
    let trace = WorkTrace {
        vault_id: "v".into(),
        number: 1,
        claimed_by: "a".into(),
        claimed_session: Some(identity("s1")),
        start_commit: None,
        submitted_by: Some(identity("s2")),
        submitted_commit: None,
    };
    assert_eq!(
        sessions_of(Some(&trace), Some("s1".into())),
        vec!["s1".to_owned(), "s2".to_owned()]
    );
    assert_eq!(sessions_of(None, Some("s3".into())), vec!["s3".to_owned()]);
    assert!(sessions_of(None, None).is_empty());
}

#[test]
fn evidence_is_ids_and_counts_only() {
    let policy = format!("sha256:{}", "b".repeat(64));
    let brief = format!("sha256:{}", "c".repeat(64));
    let text = receipt(&policy);
    let evidence = evidence_from_receipt(&key(), "vault_1", "42", Some(&brief), &text).unwrap();
    assert_eq!(evidence.receipt_digest, receipt_digest(&text));
    assert_eq!(evidence.brief_digest.as_deref(), Some(brief.as_str()));
    assert_eq!(evidence.policy_digests, vec![policy]);
    let session = &evidence.sessions[0];
    assert_eq!(session.deliveries, 2);
    assert_eq!(session.withheld, 3);
    assert_eq!(session.agents, Some(1));
    assert_eq!(session.ledger_last_hash.as_deref(), Some("ab12"));
    assert_eq!(session.audit_last_hash, None);
    assert_eq!(session.gaps, vec!["no_outcome".to_owned()]);
    // The keyed ref of the envelope, never the id.
    assert_eq!(
        session.session_ref,
        format!("hs_{}", &key().mac_hex("session", "app-session-1")[..32])
    );
    let wire = serde_json::to_string(&evidence).unwrap();
    for secret in ["app-session-1", "claude-1", "free text", "/not/a/hash"] {
        assert!(!wire.contains(secret), "{secret} leaked");
    }
    // Deterministic: the same receipt gives the same evidence.
    assert_eq!(
        evidence_from_receipt(&key(), "vault_1", "42", Some(&brief), &text),
        Some(evidence)
    );
}

#[test]
fn a_document_that_is_no_task_receipt_gives_nothing() {
    let other = json!({"kind": "task.trace", "receipt_schema": TASK_RECEIPT_SCHEMA});
    assert!(evidence_from_receipt(&key(), "v", "1", None, &other.to_string()).is_none());
    assert!(evidence_from_receipt(&key(), "v", "1", None, "not json").is_none());
}

#[test]
fn briefs_are_kept_locally_bounded_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    let digest = |c: char| format!("sha256:{}", c.to_string().repeat(64));
    assert!(record_brief(dir.path(), "v", 1, "plain brief text").is_err());
    assert_eq!(brief_of(dir.path(), "v", 1), None);
    record_brief(dir.path(), "v", 1, &digest('a')).unwrap();
    record_brief(dir.path(), "v", 1, &digest('b')).unwrap();
    assert_eq!(brief_of(dir.path(), "v", 1), Some(digest('b')));
    assert_eq!(brief_of(dir.path(), "w", 1), None);
    for n in 2..=(MAX_BRIEFS as u64 + 1) {
        record_brief(dir.path(), "v", n, &digest('c')).unwrap();
    }
    assert_eq!(brief_of(dir.path(), "v", 1), None, "oldest dropped");
    assert_eq!(load_briefs(dir.path()).briefs.len(), MAX_BRIEFS);
}

#[test]
fn nothing_is_queued_while_receipts_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let store = CloudStore::at(dir.path().join("config"), dir.path().join("cloud"));
    note_task_closed(&store, "vault_1", 42, UtcDateTime::now());
    let outbox = Outbox::at(store.data_dir());
    assert!(outbox.list(CHANNEL_TASK_EVIDENCE).is_empty());
    // A queued item is dropped with the receipts switches.
    outbox
        .enqueue(
            CHANNEL_TASK_EVIDENCE,
            json!({"vault": "vault_1", "number": 42, "evidence": {}}),
            UtcDateTime::now(),
        )
        .unwrap();
    clear(&outbox);
    assert!(outbox.list(CHANNEL_TASK_EVIDENCE).is_empty());
}

#[test]
fn distinct_agents_are_counted_once() {
    let agents = [
        json!({"agent_id": "claude-1", "client": "claude"}),
        json!({"agent_id": "claude-1", "client": "claude-code"}),
        json!({"agent_id": "codex-1", "client": "codex"}),
        json!({"agent_id": null, "client": "cursor"}),
    ];
    assert_eq!(distinct_agents(&agents), 3);
    assert_eq!(distinct_agents(&[]), 0);
}

#[test]
fn a_damaged_brief_file_is_kept_as_a_backup_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let digest = format!("sha256:{}", "a".repeat(64));
    std::fs::write(dir.path().join(BRIEFS_FILE), b"{not json").unwrap();
    assert!(read_briefs(dir.path()).is_err());
    assert_eq!(brief_of(dir.path(), "v", 1), None);
    record_brief(dir.path(), "v", 1, &digest).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join(BRIEFS_CORRUPT_FILE)).unwrap(),
        b"{not json"
    );
    assert_eq!(brief_of(dir.path(), "v", 1), Some(digest));
}

/// The receipt builder of these tests: task 42 has the fixture receipt.
fn test_receipts(task: &str, _sessions: &[String]) -> Option<String> {
    (task == "42").then(|| receipt(&format!("sha256:{}", "b".repeat(64))))
}

#[test]
fn a_closed_task_is_queued_and_a_newer_close_replaces_it() {
    set_receipt_source(test_receipts);
    let dir = tempfile::tempdir().unwrap();
    let store = CloudStore::at(dir.path().join("config"), dir.path().join("cloud"));
    let outbox = Outbox::at(store.data_dir());
    let now = UtcDateTime::now();
    queue_evidence(&store, "vault_1", 42, Some("app-session-1".into()), now);
    queue_evidence(&store, "vault_1", 42, Some("app-session-1".into()), now);
    // No receipt of task 43 can be built: nothing is queued for it.
    queue_evidence(&store, "vault_1", 43, Some("app-session-1".into()), now);
    let items = outbox.list(CHANNEL_TASK_EVIDENCE);
    assert_eq!(items.len(), 1, "one item per task");
    let payload = &items[0].payload;
    assert_eq!(payload["vault"], "vault_1");
    assert_eq!(payload["number"], 42);
    assert_eq!(payload["evidence"]["task_id"], "42");
    assert_eq!(payload["evidence"]["schema"], TASK_EVIDENCE_SCHEMA);
    let (evidence, route) = wire(&items[0]).unwrap();
    assert_eq!(route, "/vaults/vault_1/tasks/42/evidence");
    assert_eq!(evidence.sessions.len(), 1);
}

/// Evidence of task `task_id` of `vault`, as queued.
fn evidence(vault: &str, task_id: &str) -> Value {
    let text = receipt(&format!("sha256:{}", "b".repeat(64)));
    serde_json::to_value(evidence_from_receipt(&key(), vault, task_id, None, &text).unwrap())
        .unwrap()
}

fn queue(outbox: &Outbox, vault: &str, number: Value, evidence: Value, at: UtcDateTime) {
    let mut payload = serde_json::Map::new();
    payload.insert("vault".to_owned(), Value::from(vault));
    payload.insert("number".to_owned(), number);
    payload.insert("evidence".to_owned(), evidence);
    outbox
        .enqueue(CHANNEL_TASK_EVIDENCE, Value::Object(payload), at)
        .unwrap();
}

#[test]
fn the_route_comes_from_the_signed_evidence_and_must_match_the_item() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = Outbox::at(dir.path());
    let now = UtcDateTime::now();
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    // Signed evidence of task 42 queued for the route of task 43, of
    // another vault, or without a number: refused.
    queue(
        &outbox,
        "vault_1",
        json!(43),
        evidence("vault_1", "42"),
        now,
    );
    queue(
        &outbox,
        "vault_2",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    queue(
        &outbox,
        "vault_1",
        Value::Null,
        evidence("vault_1", "42"),
        now,
    );
    // A task id that is no task number never names a route.
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "042"),
        now,
    );
    let routes: Vec<Option<String>> = outbox
        .list(CHANNEL_TASK_EVIDENCE)
        .iter()
        .map(|item| wire(item).map(|(_, route)| route))
        .collect();
    assert_eq!(routes.len(), 5);
    assert_eq!(
        routes.iter().flatten().collect::<Vec<_>>(),
        vec!["/vaults/vault_1/tasks/42/evidence"]
    );
}

type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>;

/// A Cloud on 127.0.0.1 that mints tokens and answers every evidence post
/// with `status` and `answer`; each evidence post is recorded.
fn cloud(status: u16, answer: Value) -> (String, Seen) {
    use std::io::{BufRead as _, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let seen: Seen = Seen::default();
    let recorded = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let recorded = std::sync::Arc::clone(&recorded);
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = std::io::BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let mut length = 0usize;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let (code, reply) = if path.ends_with("/token") {
                        let token = json!({"schema": "leanctx.cloud.access-token/v1",
                            "access_token": "test-access", "expires_in": 3600});
                        (200, token)
                    } else {
                        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        recorded.lock().unwrap().push((path, body));
                        (status, answer.clone())
                    };
                    let text = reply.to_string();
                    let _ = write!(
                        writer,
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                }
            });
        }
    });
    (origin, seen)
}

/// A session enrolled with `origin` that announced `features`.
fn session_at(origin: &str, features: &[&str]) -> (tempfile::TempDir, Session) {
    let (dir, session) = crate::auth::fixture_session_at(origin);
    // The enrollment fixture stores no instance key; minting the access
    // token signs with it, so the store gets one like a real connect does.
    crate::instance_key::InstanceKeys::load_or_create(&session.store).unwrap();
    let features = features.iter().map(|f| (*f).to_owned()).collect();
    crate::session_ref::record(&session.store, origin, features).unwrap();
    (dir, session)
}

#[test]
fn send_drops_items_of_vaults_off_from_before_since_and_sends_the_rest() {
    let (origin, seen) = cloud(200, json!({"ok": true}));
    let (_dir, session) = session_at(&origin, &[FEATURE_CHANGE_TRACE]);
    let outbox = Outbox::at(session.store.data_dir());
    let now = UtcDateTime::now();
    let earlier = now - lean_ctx_time::Duration::hours(1);
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    queue(
        &outbox,
        "vault_off",
        json!(42),
        evidence("vault_off", "42"),
        now,
    );
    queue(
        &outbox,
        "vault_1",
        json!(7),
        evidence("vault_1", "7"),
        earlier,
    );
    // Tampered: task 42's evidence queued for task 9.
    queue(&outbox, "vault_1", json!(9), evidence("vault_1", "42"), now);
    let off: BTreeSet<String> = ["vault_off".to_owned()].into();
    let since = now - lean_ctx_time::Duration::minutes(1);
    let run = send(&session, &off, Some(since), now).unwrap();
    assert_eq!(
        run,
        EvidenceRun {
            sent: 1,
            dropped: 3
        }
    );
    assert!(outbox.list(CHANNEL_TASK_EVIDENCE).is_empty());
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "only the allowed item left the machine");
    assert_eq!(seen[0].0, "/v1/vaults/vault_1/tasks/42/evidence");
    assert_eq!(seen[0].1["evidence"]["task_id"], "42");
    assert!(seen[0].1["signature"].is_string(), "{}", seen[0].1);
}

#[test]
fn nothing_is_sent_once_the_cloud_no_longer_announces_change_trace() {
    let (origin, seen) = cloud(200, json!({"ok": true}));
    let (_dir, session) = session_at(&origin, &[]);
    let outbox = Outbox::at(session.store.data_dir());
    let now = UtcDateTime::now();
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    let run = send(&session, &BTreeSet::new(), None, now).unwrap();
    assert_eq!(
        run,
        EvidenceRun {
            sent: 0,
            dropped: 1
        }
    );
    assert!(outbox.list(CHANNEL_TASK_EVIDENCE).is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn upload_disabled_clears_the_queue() {
    let refusal =
        json!({"error": {"code": "upload_disabled", "message": "off", "kind": "receipts"}});
    let (origin, seen) = cloud(403, refusal);
    let (_dir, session) = session_at(&origin, &[FEATURE_CHANGE_TRACE]);
    let outbox = Outbox::at(session.store.data_dir());
    let now = UtcDateTime::now();
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    queue(&outbox, "vault_1", json!(7), evidence("vault_1", "7"), now);
    let run = send(&session, &BTreeSet::new(), None, now).unwrap();
    assert_eq!(run.sent, 0);
    assert!(
        outbox.list(CHANNEL_TASK_EVIDENCE).is_empty(),
        "queue cleared"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "stopped at the first refusal"
    );
}

#[test]
fn a_transient_failure_keeps_the_item_for_a_later_retry() {
    let (origin, seen) = cloud(
        503,
        json!({"error": {"code": "unavailable", "message": "busy"}}),
    );
    let (_dir, session) = session_at(&origin, &[FEATURE_CHANGE_TRACE]);
    let outbox = Outbox::at(session.store.data_dir());
    let now = UtcDateTime::now();
    queue(
        &outbox,
        "vault_1",
        json!(42),
        evidence("vault_1", "42"),
        now,
    );
    assert!(send(&session, &BTreeSet::new(), None, now).is_err());
    let items = outbox.list(CHANNEL_TASK_EVIDENCE);
    assert_eq!(items.len(), 1, "kept");
    assert_eq!(items[0].attempts, 1);
    assert!(!items[0].due(now), "waits before the retry");
    // Not due yet: the next pass sends nothing.
    assert_eq!(
        send(&session, &BTreeSet::new(), None, now).unwrap(),
        EvidenceRun::default()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// #2212: a stopped team holds the evidence in its order, one refused
/// request at most; after the release all of it goes, once.
#[test]
fn evidence_waits_for_a_stopped_team_and_goes_after_the_release() {
    use crate::team_stop::stoppable::{Cloud, assert_untouched};
    let (cloud, _dir, session) = Cloud::stopped(|_, _| json!({"ok": true}));
    let outbox = Outbox::at(session.store.data_dir());
    // Items of one millisecond have no order: queue them a second apart.
    let now = UtcDateTime::now();
    for (number, id, age) in [(42, "42", 1), (7, "7", 0)] {
        let evidence = evidence("vault_1", id);
        let queued_at = now - lean_ctx_time::Duration::seconds(age);
        queue(&outbox, "vault_1", json!(number), evidence, queued_at);
    }
    let ids: Vec<String> = outbox
        .list(CHANNEL_TASK_EVIDENCE)
        .into_iter()
        .map(|item| item.id)
        .collect();
    for _ in 0..3 {
        let stopped = send(&session, &BTreeSet::new(), None, UtcDateTime::now());
        assert!(
            matches!(stopped, Err(CloudError::TeamStopped { .. })),
            "{stopped:?}"
        );
        assert_untouched(&session, CHANNEL_TASK_EVIDENCE, &ids);
    }
    assert_eq!(cloud.refused(), 1, "held after the first refusal");

    cloud.release();
    crate::team_stop::before_sending(&session);
    let run = send(&session, &BTreeSet::new(), None, UtcDateTime::now()).unwrap();
    assert_eq!((run.sent, run.dropped), (2, 0));
    assert!(outbox.list(CHANNEL_TASK_EVIDENCE).is_empty());
    let paths: Vec<String> = cloud.taken().into_iter().map(|(path, _)| path).collect();
    assert_eq!(
        paths,
        [
            "/v1/vaults/vault_1/tasks/42/evidence",
            "/v1/vaults/vault_1/tasks/7/evidence"
        ]
    );
}
