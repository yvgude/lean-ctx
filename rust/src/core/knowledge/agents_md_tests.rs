// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::core::knowledge::KnowledgeFact;

fn fact(category: &str, key: &str, value: &str) -> KnowledgeFact {
    let now = lean_ctx_time::UtcDateTime::now();
    KnowledgeFact {
        origin: Default::default(),
        category: category.into(),
        key: key.into(),
        value: value.into(),
        source_session: "test".into(),
        confidence: 0.8,
        created_at: now,
        last_confirmed: now,
        retrieval_count: 0,
        last_retrieved: None,
        valid_from: None,
        valid_until: None,
        supersedes: None,
        confirmation_count: 0,
        feedback_up: 0,
        feedback_down: 0,
        last_feedback: None,
        privacy: Default::default(),
        sensitivity: SensitivityLevel::Public,
        imported_from: None,
        archetype: Default::default(),
        fidelity: None,
        revision_count: 0,
        status: None,
        validity: None,
        anchors: Vec::new(),
        review: None,
        capture: Default::default(),
    }
}

fn knowledge(facts: Vec<KnowledgeFact>) -> ProjectKnowledge {
    let mut knowledge = ProjectKnowledge::new("/tmp/project");
    knowledge.facts = facts;
    knowledge
}

/// The generated section replaces only itself; text around it stays.
#[test]
fn merging_replaces_only_the_generated_section() {
    let first = render(&knowledge(vec![fact(
        "convention",
        "c1",
        "First rule of the project here.",
    )]));
    let second = render(&knowledge(vec![fact(
        "convention",
        "c1",
        "Second rule of the project here.",
    )]));
    let written = "# Agents\n\nHand-written intro.\n";
    let once = merge_into(Some(written), &first);
    assert!(once.starts_with("# Agents\n\nHand-written intro.\n\n"));
    assert!(once.contains("First rule"));
    let footer = format!("{once}\n## Footer\n\nKept text.\n");
    let twice = merge_into(Some(&footer), &second);
    assert!(twice.contains("Second rule") && !twice.contains("First rule"));
    assert!(twice.starts_with("# Agents\n\nHand-written intro.\n"));
    assert!(twice.ends_with("## Footer\n\nKept text.\n"));
    assert_eq!(merge_into(None, &first), first);
}
