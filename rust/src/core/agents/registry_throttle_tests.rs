// SPDX-License-Identifier: Apache-2.0
//! Many agents on one machine must not serialize on `registry.json`: a
//! repeated heartbeat or an empty `read` leaves the file alone, while the
//! worker lease is still renewed long before it runs out.

use lean_ctx_time::{Duration, UtcDateTime};

use super::{AgentRegistry, AgentStatus};

fn registry_bytes() -> Vec<u8> {
    let path = super::agents_dir()
        .expect("agents dir")
        .join("registry.json");
    std::fs::read(path).expect("registry file")
}

/// One worker of this process, last active `quiet_secs` ago, saved.
fn saved_worker(quiet_secs: i64) -> String {
    let mut registry = AgentRegistry::new();
    let id = registry
        .register("claude", Some("server"), "/project", None)
        .expect("register");
    registry.agents[0].last_active = UtcDateTime::now() - Duration::seconds(quiet_secs);
    registry.save().expect("save");
    id
}

fn last_active(id: &str) -> UtcDateTime {
    AgentRegistry::load()
        .expect("registry")
        .agents
        .into_iter()
        .find(|agent| agent.agent_id == id)
        .expect("agent")
        .last_active
}

#[test]
fn the_coalescing_window_stays_well_inside_the_worker_lease() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let window = super::heartbeat_coalesce_secs();
    assert!(window > 0 && window <= 15, "{window}");
    assert!(window * 8 <= super::active_worker_lease_seconds());
}

#[test]
fn a_repeated_tool_call_heartbeat_does_not_rewrite_the_registry() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let id = saved_worker(60);
    let before = last_active(&id);

    let due = AgentRegistry::due_tool_call_heartbeat(None, Some(&id)).expect("first is due");
    assert_eq!(due.worker(), Some(id.as_str()));
    let outcome = due.persist();
    assert!(matches!(outcome.worker, Some(Ok(false))), "{outcome:?}");
    assert!(last_active(&id) > before, "the lease was renewed");
    let written = registry_bytes();

    // Within the window this process does not even take the lock again ...
    assert!(AgentRegistry::due_tool_call_heartbeat(None, Some(&id)).is_none());
    // ... and an unthrottled heartbeat (another process, `read`) leaves the
    // file byte for byte as it was.
    assert!(!AgentRegistry::renew_worker_persistent(&id).expect("renew"));
    assert_eq!(registry_bytes(), written);
}

#[test]
fn the_lease_is_renewed_once_the_window_has_passed() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let id = saved_worker(super::heartbeat_coalesce_secs() + 5);
    let before = last_active(&id);

    assert!(!AgentRegistry::renew_worker_persistent(&id).expect("renew"));
    let renewed = last_active(&id);
    assert!(renewed > before, "{renewed:?} > {before:?}");
    let loaded = AgentRegistry::load().expect("registry");
    assert_eq!(loaded.agents[0].status, AgentStatus::Active);
}

#[test]
fn a_failed_heartbeat_is_retried_on_the_next_tool_call() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let _ = saved_worker(0);
    let due =
        AgentRegistry::due_tool_call_heartbeat(Some("missing-agent"), None).expect("first is due");
    let outcome = due.persist();
    assert!(matches!(outcome.presence, Some(Err(_))), "{outcome:?}");
    assert!(
        AgentRegistry::due_tool_call_heartbeat(Some("missing-agent"), None).is_some(),
        "the failed slot was released"
    );
}

#[test]
fn a_read_without_unread_messages_does_not_rewrite_the_registry() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let id = saved_worker(0);
    let before = registry_bytes();

    let (_, page) = AgentRegistry::mutate_locked(|registry| {
        registry.renew_worker(&id)?;
        registry.read_unread_page(&id, "/project", 4096, |entry| entry.message.clone())
    })
    .expect("locked");
    let (shown, left) = page.expect("read");
    assert!(shown.is_empty() && left == 0);
    assert_eq!(registry_bytes(), before, "nothing changed, nothing written");

    AgentRegistry::mutate_locked(|registry| {
        registry.post_message_scoped(
            Some("/project"),
            "other-agent",
            None,
            "finding",
            "hello",
            crate::core::a2a::message::PrivacyLevel::Team,
            crate::core::a2a::message::MessagePriority::Normal,
            None,
        )
    })
    .expect("post")
    .1
    .expect("posted");
    let posted = registry_bytes();
    let (_, page) = AgentRegistry::mutate_locked(|registry| {
        registry.read_unread_page(&id, "/project", 4096, |entry| entry.message.clone())
    })
    .expect("locked");
    assert_eq!(page.expect("read").0.len(), 1);
    assert_ne!(
        registry_bytes(),
        posted,
        "marking a message read is written"
    );
}

#[test]
fn the_stale_sweep_of_agent_actions_runs_at_most_once_per_interval() {
    let _isolated = crate::core::data_dir::isolated_data_dir();
    let mut registry = AgentRegistry::new();
    assert!(
        registry.cleanup_stale_throttled(1),
        "first call of a process sweeps"
    );
    assert!(
        !registry.cleanup_stale_throttled(1),
        "a second call within the interval"
    );
}
