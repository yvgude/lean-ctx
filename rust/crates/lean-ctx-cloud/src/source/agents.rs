// SPDX-License-Identifier: Apache-2.0
//! The agent side of the source contract (endpoints 5–7): what people in
//! the source hand to agents, what agents give back, and questions.
//!
//! - **Handoffs → tasks**: a handoff the source lists (`GET /handoffs`)
//!   becomes one task of the vault (proposed by this connector as an agent
//!   task); the task's progress goes back as the handoff's state
//!   (`POST /handoffs/{id}/status`: `proposed → claimed → submitted →
//!   verified`, or `failed`). States only move forward; a task that went
//!   back (a result rejected) leaves the handoff where it was.
//! - **Results**: a task's result goes to `POST /results` as `task_result`
//!   (with evidence once the task is done and verified); an agent's
//!   learning goes there as `learning`, anchored on a source item.
//! - **Questions**: `POST /answer` answers from what the source shares with
//!   this key; an empty answer is not sent on.
//!
//! Everything sent passes the installation's screening first; task text
//! and answers carry no person fields (handoffs name only a role).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::client::{SourceClient, encode_segment};
use super::cycle::SourceError;
use super::page;

// ---------------------------------------------------------------- wire

/// `GET /handoffs?since=`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffsPage {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub handoffs: Vec<Handoff>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub brief: String,
    #[serde(default)]
    pub source_items: Vec<String>,
    /// The requesting person's role in the source (e.g. `admin`). Kept for
    /// the record only: it is not an agent role, so it never restricts which
    /// agent of the vault may take the task.
    #[serde(default)]
    pub requested_by_role: Option<String>,
    /// The handoff's state in the source, when it reports one.
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub task_ref: Option<String>,
}

/// `POST /handoffs/{id}/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffStatus {
    pub state: String,
    pub task_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `POST /results`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultPost {
    /// `learning` or `task_result`.
    pub kind: String,
    /// A source item id (learning) or the handoff id (task result).
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cited {
    pub id: String,
    #[serde(default)]
    pub rev: String,
}

/// `POST /answer`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default)]
    pub answer: String,
    #[serde(default)]
    pub cited: Vec<Cited>,
}

/// Endpoints 5–7 of the source contract.
pub trait AgentApi {
    fn handoffs(&self, since: Option<&str>) -> Result<HandoffsPage, SourceError>;
    /// `Ok(false)`: the source no longer lists the handoff (404).
    fn set_status(&self, id: &str, status: &HandoffStatus) -> Result<bool, SourceError>;
    fn post_result(&self, result: &ResultPost) -> Result<(), SourceError>;
    fn answer(&self, question: &str) -> Result<Answer, SourceError>;
}

impl AgentApi for SourceClient {
    fn handoffs(&self, since: Option<&str>) -> Result<HandoffsPage, SourceError> {
        let path = match since {
            Some(c) => format!("/handoffs?since={}", encode_segment(c)),
            None => "/handoffs".to_owned(),
        };
        self.json("GET", &path, None)?
            .ok_or_else(|| SourceError::Protocol("/handoffs: 404".into()))
    }

    fn set_status(&self, id: &str, status: &HandoffStatus) -> Result<bool, SourceError> {
        let body = to_body(status)?;
        let answer: Option<serde_json::Value> = self.json(
            "POST",
            &format!("/handoffs/{}/status", encode_segment(id)),
            Some(&body),
        )?;
        Ok(answer.is_some())
    }

    fn post_result(&self, result: &ResultPost) -> Result<(), SourceError> {
        let body = to_body(result)?;
        let answer: Option<serde_json::Value> = self.json("POST", "/results", Some(&body))?;
        answer
            .map(|_| ())
            .ok_or_else(|| SourceError::Protocol("/results: 404".into()))
    }

    fn answer(&self, question: &str) -> Result<Answer, SourceError> {
        let body = to_body(&serde_json::json!({ "question": question }))?;
        self.json("POST", "/answer", Some(&body))?
            .ok_or_else(|| SourceError::Protocol("/answer: 404".into()))
    }
}

fn to_body<T: Serialize>(value: &T) -> Result<Vec<u8>, SourceError> {
    serde_json::to_vec(value).map_err(|e| SourceError::Protocol(e.to_string()))
}

// --------------------------------------------------------------- tasks

/// A handoff's state as the contract names it; ordered as it may move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    Proposed,
    Claimed,
    Submitted,
    Verified,
    Failed,
}

impl Progress {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Claimed => "claimed",
            Self::Submitted => "submitted",
            Self::Verified => "verified",
            Self::Failed => "failed",
        }
    }

    pub fn is_final(self) -> bool {
        matches!(self, Self::Verified | Self::Failed)
    }

    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "proposed" => Self::Proposed,
            "claimed" => Self::Claimed,
            "submitted" => Self::Submitted,
            "verified" => Self::Verified,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    /// A vault task's state as a handoff state; `None` for a state the
    /// contract has no name for (an unknown one).
    pub fn of_task(state: lean_ctx_protocol::cloud::tasks::TaskState) -> Option<Self> {
        use lean_ctx_protocol::cloud::tasks::TaskState as S;
        Some(match state {
            S::Proposed | S::Open => Self::Proposed,
            S::Claimed => Self::Claimed,
            S::Submitted => Self::Submitted,
            S::Done => Self::Verified,
            S::Rejected | S::Cancelled | S::Failed => Self::Failed,
            S::Unknown => return None,
        })
    }
}

/// What the vault's task shows now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub progress: Progress,
    /// The result's summary, once there is one.
    pub summary: Option<String>,
    /// What the result rests on (evidence kinds and checks), no person data.
    pub evidence: Vec<String>,
}

/// A task proposed for a handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    pub goal: String,
    pub acceptance: String,
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposed {
    /// The vault's task number.
    Task(u64),
    /// Refused here (screening, an invalid proposal); why, without content.
    Refused(String),
}

/// The vault's tasks.
pub trait TaskBoard {
    fn propose(&mut self, handoff: &str, task: &NewTask) -> Result<Proposed, SourceError>;
    /// `None`: the vault no longer has it.
    fn task(&mut self, number: u64) -> Result<Option<TaskSnapshot>, SourceError>;
    /// How a task is named to the source (`<vault>#<n>`).
    fn reference(&self, number: u64) -> String;
}

// --------------------------------------------------------------- state

/// One handoff taken over as a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The vault task; 0 when the proposal was refused.
    pub task: u64,
    /// The last state the source accepted.
    pub reported: Progress,
    /// The state the last result was sent for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_for: Option<Progress>,
    /// No more updates: final, refused, withdrawn by the source, or an
    /// update it refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

/// The agent side's part of the source state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default)]
    pub handoffs: BTreeMap<String, Link>,
}

impl AgentState {
    pub fn is_empty(&self) -> bool {
        self.cursor.is_none() && self.handoffs.is_empty()
    }
}

/// What one handoff pass did, by handoff id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentReport {
    /// Handoff → task number.
    pub taken: Vec<(String, u64)>,
    /// Handoff → state reported.
    pub reported: Vec<(String, &'static str)>,
    pub results: Vec<String>,
    /// Handoff → why it was left.
    pub skipped: Vec<(String, String)>,
}

impl AgentReport {
    pub fn is_empty(&self) -> bool {
        self.taken.is_empty()
            && self.reported.is_empty()
            && self.results.is_empty()
            && self.skipped.is_empty()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} handoffs taken, {} states reported, {} results sent, {} skipped",
            self.taken.len(),
            self.reported.len(),
            self.results.len(),
            self.skipped.len()
        )
    }
}

/// The longest task title sent to the vault.
const TITLE_MAX: usize = 160;

/// The vault task for `handoff`. The handoff id is part of the title, so
/// two handoffs with the same title stay two tasks.
pub fn task_for(handoff: &Handoff, source: &str) -> NewTask {
    let title: String = handoff.title.trim().chars().take(TITLE_MAX).collect();
    let title = if title.is_empty() {
        format!("Handoff {}", handoff.id)
    } else {
        format!("{title} (handoff {})", handoff.id)
    };
    let mut goal = handoff.brief.trim().to_owned();
    if !handoff.source_items.is_empty() {
        goal.push_str("\n\nPages:");
        for id in &handoff.source_items {
            goal.push_str(&format!("\n- {}", page::slug_for(id)));
        }
    }
    goal.push_str(&format!(
        "\n\nHanded over in {source} (handoff {}).",
        handoff.id
    ));
    NewTask {
        title,
        goal: goal.trim().to_owned(),
        acceptance: "Done as the brief asks. The result says what changed and how it was \
                     checked; the source shows the handoff as verified."
            .to_owned(),
        // Open to any agent of the vault: the source names the person who
        // asked, not an agent role (`requested_by_role`).
        role: None,
    }
}

/// A screening function: `Err(reason)` when the text must not leave.
pub type Screen<'a> = dyn FnMut(&str) -> Result<(), String> + 'a;

/// One handoff pass: take new handoffs as tasks, report progress, send
/// results. State changes are recorded only after the request they
/// describe succeeded; the caller saves `state` even after an error.
pub fn run_handoffs(
    api: &dyn AgentApi,
    board: &mut dyn TaskBoard,
    state: &mut AgentState,
    source: &str,
    screen: &mut Screen<'_>,
) -> Result<AgentReport, SourceError> {
    let mut report = AgentReport::default();
    let page = api.handoffs(state.cursor.as_deref())?;
    for handoff in &page.handoffs {
        if state.handoffs.contains_key(&handoff.id) {
            continue;
        }
        let in_source = handoff.state.as_deref().and_then(Progress::parse);
        if in_source.is_some_and(Progress::is_final) {
            continue;
        }
        take(api, board, state, handoff, source, &mut report)?;
    }
    if let Some(cursor) = page.cursor {
        state.cursor = Some(cursor);
    }
    let open: Vec<String> = state
        .handoffs
        .iter()
        .filter(|(_, l)| !l.closed)
        .map(|(id, _)| id.clone())
        .collect();
    for id in open {
        follow(api, board, state, &id, screen, &mut report)?;
    }
    Ok(report)
}

fn take(
    api: &dyn AgentApi,
    board: &mut dyn TaskBoard,
    state: &mut AgentState,
    handoff: &Handoff,
    source: &str,
    report: &mut AgentReport,
) -> Result<(), SourceError> {
    let task = task_for(handoff, source);
    match board.propose(&handoff.id, &task)? {
        Proposed::Task(number) => {
            let status = HandoffStatus {
                state: Progress::Proposed.as_str().to_owned(),
                task_ref: board.reference(number),
                note: None,
            };
            let listed = api.set_status(&handoff.id, &status)?;
            state.handoffs.insert(
                handoff.id.clone(),
                Link {
                    task: number,
                    reported: Progress::Proposed,
                    result_for: None,
                    closed: !listed,
                },
            );
            report.taken.push((handoff.id.clone(), number));
        }
        Proposed::Refused(why) => {
            let status = HandoffStatus {
                state: Progress::Failed.as_str().to_owned(),
                task_ref: "none".to_owned(),
                note: Some(format!("not taken: {why}")),
            };
            // A refusal of the status itself changes nothing more here.
            if let Err(e) = api.set_status(&handoff.id, &status)
                && !e.is_refusal()
            {
                return Err(e);
            }
            state.handoffs.insert(
                handoff.id.clone(),
                Link {
                    task: 0,
                    reported: Progress::Failed,
                    result_for: None,
                    closed: true,
                },
            );
            report.skipped.push((handoff.id.clone(), why));
        }
    }
    Ok(())
}

fn follow(
    api: &dyn AgentApi,
    board: &mut dyn TaskBoard,
    state: &mut AgentState,
    id: &str,
    screen: &mut Screen<'_>,
    report: &mut AgentReport,
) -> Result<(), SourceError> {
    let Some(link) = state.handoffs.get(id).cloned() else {
        return Ok(());
    };
    let task_ref = board.reference(link.task);
    let Some(now) = board.task(link.task)? else {
        // The vault dropped the task: the handoff failed.
        let status = HandoffStatus {
            state: Progress::Failed.as_str().to_owned(),
            task_ref,
            note: Some("the task is no longer in the vault".to_owned()),
        };
        settle(api, state, id, &status, Progress::Failed, report)?;
        return Ok(());
    };
    // A result first: the source records it on the handoff (with evidence
    // as verified), then the state follows.
    let wants_result = matches!(now.progress, Progress::Submitted | Progress::Verified)
        && link.result_for.is_none_or(|sent| sent < now.progress);
    if wants_result && let Some(summary) = now.summary.as_deref() {
        let evidence = (now.progress == Progress::Verified).then(|| {
            if now.evidence.is_empty() {
                format!("{task_ref} done and verified")
            } else {
                format!("{task_ref} done and verified: {}", now.evidence.join("; "))
            }
        });
        let result = ResultPost {
            kind: "task_result".to_owned(),
            reference: id.to_owned(),
            title: format!("Result of {task_ref}"),
            body: summary.to_owned(),
            evidence,
            category: None,
        };
        let cleared = [Some(&result.body), result.evidence.as_ref()]
            .into_iter()
            .flatten()
            .try_for_each(|text| screen(text));
        match cleared {
            Err(why) => {
                report
                    .skipped
                    .push((id.to_owned(), format!("result {why}")));
                if let Some(l) = state.handoffs.get_mut(id) {
                    l.result_for = Some(now.progress);
                }
            }
            Ok(()) => match api.post_result(&result) {
                Ok(()) => {
                    report.results.push(id.to_owned());
                    if let Some(l) = state.handoffs.get_mut(id) {
                        l.result_for = Some(now.progress);
                    }
                }
                Err(e) if e.is_refusal() => {
                    report.skipped.push((id.to_owned(), format!("result {e}")));
                    if let Some(l) = state.handoffs.get_mut(id) {
                        l.result_for = Some(now.progress);
                    }
                }
                Err(e) => return Err(e),
            },
        }
    }
    if now.progress > link.reported {
        let status = HandoffStatus {
            state: now.progress.as_str().to_owned(),
            task_ref,
            note: None,
        };
        settle(api, state, id, &status, now.progress, report)?;
    }
    Ok(())
}

/// Report `progress` for handoff `id`; a 404 or a refused transition
/// closes the link (retrying would not change the answer).
fn settle(
    api: &dyn AgentApi,
    state: &mut AgentState,
    id: &str,
    status: &HandoffStatus,
    progress: Progress,
    report: &mut AgentReport,
) -> Result<(), SourceError> {
    let outcome = api.set_status(id, status);
    let Some(link) = state.handoffs.get_mut(id) else {
        return Ok(());
    };
    match outcome {
        Ok(true) => {
            link.reported = progress;
            link.closed = progress.is_final();
            report.reported.push((id.to_owned(), progress.as_str()));
        }
        Ok(false) => {
            link.closed = true;
            report
                .skipped
                .push((id.to_owned(), "no longer listed by the source".to_owned()));
        }
        Err(e) if e.is_refusal() => {
            link.closed = true;
            report.skipped.push((id.to_owned(), e.to_string()));
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

// ------------------------------------------------------- learnings, answers

/// Send an agent's learning, anchored on the source item `anchor`; the
/// title and body are screened first.
pub fn post_learning(
    api: &dyn AgentApi,
    anchor: &str,
    title: &str,
    body: &str,
    screen: &mut Screen<'_>,
) -> Result<(), SourceError> {
    let (title, body) = (title.trim(), body.trim());
    if anchor.trim().is_empty() || title.is_empty() || body.is_empty() {
        return Err(SourceError::Config(
            "a learning needs a source item, a title and a text".into(),
        ));
    }
    for text in [title, body] {
        screen(text).map_err(SourceError::Config)?;
    }
    api.post_result(&ResultPost {
        kind: "learning".to_owned(),
        reference: anchor.trim().to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        evidence: None,
        category: None,
    })
}

/// The source's answer to `question` as one text naming what it rests on;
/// `None` when the source has nothing to say. The question is screened
/// before it leaves.
pub fn ask(
    api: &dyn AgentApi,
    question: &str,
    screen: &mut Screen<'_>,
) -> Result<Option<String>, SourceError> {
    let question = question.trim();
    if question.is_empty() {
        return Ok(None);
    }
    screen(question).map_err(SourceError::Config)?;
    let answer = api.answer(question)?;
    let text = answer.answer.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let mut out = text.to_owned();
    if !answer.cited.is_empty() {
        out.push_str("\n\nSources:");
        for c in &answer.cited {
            out.push_str(&format!("\n- {}", page::slug_for(&c.id)));
        }
    }
    Ok(Some(out))
}

/// The id and text of a question delivered on the local bus from another
/// machine (`question msg_… … — reply with … reply_to=msg_…: <text>`).
pub fn bus_question(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("question ")?;
    let id = rest.split_whitespace().next()?;
    if !id.starts_with("msg_") {
        return None;
    }
    let marker = format!("reply_to={id}: ");
    let start = line.find(&marker)? + marker.len();
    Some((id, line[start..].trim()))
}

// ------------------------------------------------------------- the vault

/// The installation's screening as a [`Screen`]: the reason names what
/// was found, never the text.
pub fn installation_screen() -> impl FnMut(&str) -> Result<(), String> {
    let mut screen = crate::knowledge::screening::Screen::for_installation();
    move |text: &str| {
        screen
            .check(text)
            .map_err(|blocked| format!("screened: it contains {blocked}"))
    }
}

/// The tasks of the vault linked to `root`, through this machine's
/// connection.
pub struct VaultBoard {
    root: std::path::PathBuf,
    connected: crate::tasks::Connected,
    stable: String,
}

impl VaultBoard {
    pub fn open(root: &std::path::Path) -> Result<Self, crate::CloudError> {
        use lean_ctx_protocol::cloud::lease::CloudRight;
        let connected = crate::tasks::connected(root, CloudRight::TasksPropose)?;
        let identity = crate::vault::project_identity(root).ok_or_else(|| {
            crate::CloudError::Config(
                "this repository has no identity the Cloud can link to a vault".into(),
            )
        })?;
        Ok(Self {
            root: root.to_path_buf(),
            connected,
            stable: lean_ctx_protocol::cloud::vault::stable_identity(&identity),
        })
    }
}

fn cloud(e: crate::CloudError) -> SourceError {
    match e {
        crate::CloudError::NotConnected => SourceError::Config(e.to_string()),
        crate::CloudError::Config(why) => SourceError::Config(why),
        other => SourceError::Vault(other.to_string()),
    }
}

impl TaskBoard for VaultBoard {
    fn propose(&mut self, _handoff: &str, task: &NewTask) -> Result<Proposed, SourceError> {
        use crate::tasks::propose::{ProposalKind, QueuedProposal};
        let proposal = QueuedProposal {
            kind: ProposalKind::Agent,
            stable_identity: self.stable.clone(),
            root: self.root.to_string_lossy().into_owned(),
            facts: Vec::new(),
            title: task.title.clone(),
            goal: Some(task.goal.clone()),
            acceptance: task.acceptance.clone(),
            role: task.role.clone(),
            // A constant label that names no session.
            session_ref: Some(crate::knowledge::draft::session_ref("source-handoff")),
            local_number: None,
            ref_keyed: true,
            signed: None,
        };
        let vault_id = self.connected.project.vault_id.clone();
        match crate::tasks::propose::propose_now(&self.connected.session, &vault_id, &proposal) {
            Ok((number, _)) => Ok(Proposed::Task(number)),
            Err(crate::CloudError::Refused(why)) => Ok(Proposed::Refused(why)),
            Err(e) => Err(cloud(e)),
        }
    }

    fn task(&mut self, number: u64) -> Result<Option<TaskSnapshot>, SourceError> {
        let view = match crate::tasks::show(&self.root, number) {
            Ok(view) => view,
            Err(crate::CloudError::NotFound) => return Ok(None),
            Err(e) => return Err(cloud(e)),
        };
        let Some(progress) = Progress::of_task(view.task.state) else {
            return Err(SourceError::Vault(format!(
                "task #{number} is in a state this version does not know"
            )));
        };
        let result = view.task.result.as_ref();
        Ok(Some(TaskSnapshot {
            progress,
            summary: result
                .and_then(|r| r.summary.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            evidence: result
                .map(|r| {
                    r.evidence
                        .iter()
                        .filter(|e| e.verified)
                        .map(|e| {
                            let kind = serde_json::to_value(e.kind)
                                .ok()
                                .and_then(|v| v.as_str().map(str::to_owned))
                                .unwrap_or_else(|| "evidence".to_owned());
                            match e.reference.as_deref() {
                                Some(r) => format!("{kind}:{r}"),
                                None => kind,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }))
    }

    fn reference(&self, number: u64) -> String {
        let p = &self.connected.project;
        format!("{}/{}#{number}", p.ns, p.name)
    }
}
