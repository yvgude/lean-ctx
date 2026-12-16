// SPDX-License-Identifier: Apache-2.0
//! The agent side of the source contract against fakes: handoffs become
//! tasks once, progress only moves forward, results carry evidence only
//! when verified, and nothing unscreened leaves.

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::agents::{
    AgentApi, AgentState, Answer, Cited, Handoff, HandoffStatus, HandoffsPage, NewTask, Progress,
    Proposed, ResultPost, TaskBoard, TaskSnapshot, ask, bus_question, post_learning, run_handoffs,
    task_for,
};
use super::cycle::SourceError;

#[derive(Default)]
struct FakeAgents {
    handoffs: RefCell<Vec<Handoff>>,
    statuses: RefCell<Vec<(String, HandoffStatus)>>,
    results: RefCell<Vec<ResultPost>>,
    /// Handoffs the source no longer lists (status → 404).
    gone: RefCell<Vec<String>>,
    /// Handoffs whose status changes the source refuses (409).
    refuse: RefCell<Vec<String>>,
    asked: RefCell<Vec<String>>,
    answer: RefCell<Answer>,
}

impl AgentApi for FakeAgents {
    fn handoffs(&self, since: Option<&str>) -> Result<HandoffsPage, SourceError> {
        // The cursor counts the handoffs listed so far.
        let all = self.handoffs.borrow();
        let from = since.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
        Ok(HandoffsPage {
            cursor: Some(all.len().to_string()),
            handoffs: all.iter().skip(from).cloned().collect(),
        })
    }

    fn set_status(&self, id: &str, status: &HandoffStatus) -> Result<bool, SourceError> {
        if self.gone.borrow().iter().any(|g| g == id) {
            return Ok(false);
        }
        if self.refuse.borrow().iter().any(|g| g == id) {
            return Err(SourceError::Status {
                status: 409,
                code: "INVALID_TRANSITION".into(),
            });
        }
        self.statuses
            .borrow_mut()
            .push((id.to_owned(), status.clone()));
        Ok(true)
    }

    fn post_result(&self, result: &ResultPost) -> Result<(), SourceError> {
        self.results.borrow_mut().push(result.clone());
        Ok(())
    }

    fn answer(&self, question: &str) -> Result<Answer, SourceError> {
        self.asked.borrow_mut().push(question.to_owned());
        Ok(self.answer.borrow().clone())
    }
}

#[derive(Default)]
struct FakeBoard {
    proposed: Vec<(String, NewTask)>,
    tasks: BTreeMap<u64, TaskSnapshot>,
    /// Handoffs whose proposal is refused here.
    refuse: Vec<String>,
}

impl TaskBoard for FakeBoard {
    fn propose(&mut self, handoff: &str, task: &NewTask) -> Result<Proposed, SourceError> {
        if self.refuse.iter().any(|r| r == handoff) {
            return Ok(Proposed::Refused("screened: secret".into()));
        }
        self.proposed.push((handoff.to_owned(), task.clone()));
        let number = self.proposed.len() as u64 + 40;
        self.tasks.insert(
            number,
            TaskSnapshot {
                progress: Progress::Proposed,
                summary: None,
                evidence: Vec::new(),
            },
        );
        Ok(Proposed::Task(number))
    }

    fn task(&mut self, number: u64) -> Result<Option<TaskSnapshot>, SourceError> {
        Ok(self.tasks.get(&number).cloned())
    }

    fn reference(&self, number: u64) -> String {
        format!("acme/docs#{number}")
    }
}

fn handoff(id: &str, title: &str) -> Handoff {
    Handoff {
        id: id.into(),
        title: title.into(),
        brief: "Update the onboarding page.".into(),
        source_items: vec!["zh.knowledge.onboarding".into()],
        requested_by_role: Some("editor".into()),
        ..Handoff::default()
    }
}

fn pass(
    api: &FakeAgents,
    board: &mut FakeBoard,
    st: &mut AgentState,
) -> super::agents::AgentReport {
    let mut open = |_: &str| Ok(());
    run_handoffs(api, board, st, "https://gts.test", &mut open).expect("pass")
}

fn states(api: &FakeAgents) -> Vec<(String, String)> {
    api.statuses
        .borrow()
        .iter()
        .map(|(id, s)| (id.clone(), s.state.clone()))
        .collect()
}

#[test]
fn a_handoff_becomes_one_task_and_its_progress_goes_back() {
    let api = FakeAgents::default();
    api.handoffs.borrow_mut().push(handoff("h1", "Onboarding"));
    let mut board = FakeBoard::default();
    let mut st = AgentState::default();

    let r = pass(&api, &mut board, &mut st);
    assert_eq!(r.taken, [("h1".to_owned(), 41)]);
    let (_, task) = &board.proposed[0];
    assert_eq!(task.title, "Onboarding (handoff h1)");
    assert!(
        task.goal.contains("source/zh/knowledge/onboarding"),
        "{}",
        task.goal
    );
    // The requester's person role ("editor") does not bind an agent role.
    assert_eq!(task.role, None);
    assert_eq!(
        api.statuses.borrow()[0].1,
        HandoffStatus {
            state: "proposed".into(),
            task_ref: "acme/docs#41".into(),
            note: None
        }
    );

    // Listed again (a full page): never a second task.
    st.cursor = None;
    let r = pass(&api, &mut board, &mut st);
    assert!(r.is_empty(), "{r:?}");
    assert_eq!(board.proposed.len(), 1);

    // Claimed, then submitted with a result (no evidence yet).
    board.tasks.get_mut(&41).expect("t").progress = Progress::Claimed;
    pass(&api, &mut board, &mut st);
    let t = board.tasks.get_mut(&41).expect("t");
    t.progress = Progress::Submitted;
    t.summary = Some("Rewrote the page.".into());
    let r = pass(&api, &mut board, &mut st);
    assert_eq!(r.results, ["h1"]);
    assert_eq!(api.results.borrow()[0].kind, "task_result");
    assert_eq!(api.results.borrow()[0].reference, "h1");
    assert_eq!(api.results.borrow()[0].evidence, None);

    // Done: the result again, now with evidence, then verified; final.
    let t = board.tasks.get_mut(&41).expect("t");
    t.progress = Progress::Verified;
    t.evidence = vec!["test:onboarding_links".into()];
    pass(&api, &mut board, &mut st);
    let last = api.results.borrow().last().cloned().expect("result");
    assert_eq!(
        last.evidence.as_deref(),
        Some("acme/docs#41 done and verified: test:onboarding_links")
    );
    assert_eq!(
        states(&api),
        [
            ("h1".into(), "proposed".into()),
            ("h1".into(), "claimed".into()),
            ("h1".into(), "submitted".into()),
            ("h1".into(), "verified".into()),
        ]
    );
    assert!(st.handoffs["h1"].closed);
    let before = api.statuses.borrow().len();
    assert!(pass(&api, &mut board, &mut st).is_empty());
    assert_eq!(api.statuses.borrow().len(), before);
}

#[test]
fn progress_never_moves_back_and_final_handoffs_are_not_taken() {
    let api = FakeAgents::default();
    let mut done = handoff("h0", "Old");
    done.state = Some("verified".into());
    api.handoffs.borrow_mut().push(done);
    api.handoffs.borrow_mut().push(handoff("h1", "New"));
    let mut board = FakeBoard::default();
    let mut st = AgentState::default();
    pass(&api, &mut board, &mut st);
    assert_eq!(board.proposed.len(), 1, "a verified handoff is not taken");

    let t = board.tasks.get_mut(&41).expect("t");
    t.progress = Progress::Submitted;
    pass(&api, &mut board, &mut st);
    // The result was rejected: the task is claimed again.
    board.tasks.get_mut(&41).expect("t").progress = Progress::Claimed;
    let r = pass(&api, &mut board, &mut st);
    assert!(r.reported.is_empty(), "{r:?}");
    assert_eq!(st.handoffs["h1"].reported, Progress::Submitted);
}

#[test]
fn refused_proposals_gone_handoffs_and_refused_states_close_the_link() {
    let api = FakeAgents::default();
    for id in ["h1", "h2", "h3"] {
        api.handoffs.borrow_mut().push(handoff(id, id));
    }
    let mut board = FakeBoard {
        refuse: vec!["h1".into()],
        ..FakeBoard::default()
    };
    let mut st = AgentState::default();
    let r = pass(&api, &mut board, &mut st);
    assert_eq!(
        r.skipped,
        [("h1".to_owned(), "screened: secret".to_owned())]
    );
    let failed = api.statuses.borrow()[0].clone();
    assert_eq!(
        (failed.0.as_str(), failed.1.state.as_str()),
        ("h1", "failed")
    );
    assert!(st.handoffs["h1"].closed);

    // h2 withdrawn in the source, h3's next state refused.
    api.gone.borrow_mut().push("h2".into());
    api.refuse.borrow_mut().push("h3".into());
    for n in [41, 42] {
        board.tasks.get_mut(&n).expect("t").progress = Progress::Claimed;
    }
    pass(&api, &mut board, &mut st);
    assert!(st.handoffs["h2"].closed && st.handoffs["h3"].closed);
    let before = api.statuses.borrow().len();
    pass(&api, &mut board, &mut st);
    assert_eq!(
        api.statuses.borrow().len(),
        before,
        "closed links are left alone"
    );
}

#[test]
fn a_task_the_vault_dropped_fails_the_handoff() {
    let api = FakeAgents::default();
    api.handoffs.borrow_mut().push(handoff("h1", "x"));
    let mut board = FakeBoard::default();
    let mut st = AgentState::default();
    pass(&api, &mut board, &mut st);
    board.tasks.clear();
    pass(&api, &mut board, &mut st);
    assert_eq!(states(&api).last().map(|s| s.1.as_str()), Some("failed"));
    assert!(st.handoffs["h1"].closed);
}

#[test]
fn a_screened_result_is_not_sent_and_not_retried() {
    let api = FakeAgents::default();
    api.handoffs.borrow_mut().push(handoff("h1", "x"));
    let mut board = FakeBoard::default();
    let mut st = AgentState::default();
    pass(&api, &mut board, &mut st);
    let t = board.tasks.get_mut(&41).expect("t");
    t.progress = Progress::Submitted;
    t.summary = Some("token=sk-live-123".into());
    let mut screen = |text: &str| {
        if text.contains("sk-live") {
            Err("screened: secret".to_owned())
        } else {
            Ok(())
        }
    };
    let r = run_handoffs(&api, &mut board, &mut st, "s", &mut screen).expect("pass");
    assert!(api.results.borrow().is_empty());
    assert_eq!(r.skipped.len(), 1);
    // The state still goes back; the same result is not tried again.
    assert_eq!(states(&api).last().map(|s| s.1.as_str()), Some("submitted"));
    let r = run_handoffs(&api, &mut board, &mut st, "s", &mut screen).expect("pass");
    assert!(r.is_empty(), "{r:?}");
}

#[test]
fn task_title_is_bounded_and_unique_per_handoff() {
    let long = handoff("h9", &"x".repeat(400));
    let t = task_for(&long, "s");
    assert!(t.title.ends_with("(handoff h9)"));
    assert!(t.title.chars().count() <= 160 + " (handoff h9)".len());
    let untitled = handoff("h8", "  ");
    assert_eq!(task_for(&untitled, "s").title, "Handoff h8");
}

#[test]
fn learnings_and_questions_are_screened_and_answers_name_their_pages() {
    let api = FakeAgents::default();
    let mut deny = |t: &str| {
        if t.contains("secret") {
            Err("screened".to_owned())
        } else {
            Ok(())
        }
    };
    assert!(post_learning(&api, "zh.project.a", "T", "a secret", &mut deny).is_err());
    assert!(post_learning(&api, "", "T", "B", &mut deny).is_err());
    post_learning(
        &api,
        "zh.project.a",
        "Retry budget",
        "Three tries.",
        &mut deny,
    )
    .expect("ok");
    let sent = api.results.borrow()[0].clone();
    assert_eq!(
        (sent.kind.as_str(), sent.reference.as_str()),
        ("learning", "zh.project.a")
    );

    assert!(ask(&api, "what is the secret?", &mut deny).is_err());
    assert!(
        api.asked.borrow().is_empty(),
        "a screened question never leaves"
    );
    assert_eq!(ask(&api, "Who owns billing?", &mut deny).expect("ok"), None);
    *api.answer.borrow_mut() = Answer {
        answer: "The billing team.".into(),
        cited: vec![Cited {
            id: "zh.knowledge.billing".into(),
            rev: "abc1234".into(),
        }],
    };
    let text = ask(&api, "Who owns billing?", &mut deny)
        .expect("ok")
        .expect("answer");
    assert_eq!(
        text,
        "The billing team.\n\nSources:\n- source/zh/knowledge/billing"
    );
}

#[test]
fn bus_questions_are_read_from_their_delivered_line() {
    let line = "question msg_01ABC in thread msg_00 for wkr_1 — reply with ctx_agent \
                action=reply reply_to=msg_01ABC: Who owns billing?";
    assert_eq!(bus_question(line), Some(("msg_01ABC", "Who owns billing?")));
    assert_eq!(
        bus_question("finding msg_1 — reply with … reply_to=msg_1: x"),
        None
    );
    assert_eq!(bus_question("question nope — x"), None);
}
