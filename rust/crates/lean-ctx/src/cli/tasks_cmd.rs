// SPDX-License-Identifier: Apache-2.0
//! `lean-ctx tasks …`: the project's tasks. A project linked to a Cloud
//! vault uses Cloud exactly as `lean-ctx cloud tasks` does; every other
//! project keeps its tasks on this machine (lean-ctx-tasks), and each
//! transition is announced on the local bus.
//!
//! `--json` prints Local Read v1 documents (`"contract": "local-read/1"`,
//! `docs/contracts/local-read-v1.md` §3c): `tasks.list`, `tasks.task` and
//! `tasks.ack` for a write.

use std::path::{Path, PathBuf};

use serde::Serialize;

use lean_ctx_cloud::tasks::local::{self, LocalFilter};
use lean_ctx_cloud::tasks::{self as cloud_tasks, EvidenceInput, TaskView};
use lean_ctx_protocol::cloud::tasks::{TaskOutcome, TaskState, TaskVerdict, UsageV1};
use lean_ctx_tasks::{Actor, Amendment, Change, LocalTask, Proposal, Submission, TaskError};

use super::local_read::tasks::{TaskDetail, TaskRow, detail};
use super::local_read::{self, Code, Failure, flag, flags, positionals};

pub(crate) const HELP: &str = "\
lean-ctx tasks — the current project's tasks

A project linked to a cloud vault uses its cloud tasks (as `lean-ctx cloud tasks`);
any other project keeps its tasks on this machine. A linked project's local
tasks that were not brought into the vault (left local on purpose, or the link
came in through git) stay reachable with --local until they are settled.

USAGE:
  lean-ctx tasks [list] [--state <state>] [--role <role>] [--mine --agent <id>]
  lean-ctx tasks show <number>
  lean-ctx tasks propose --title <t> --acceptance <a> [--goal <g>] [--role <role>]
  lean-ctx tasks decide <number> --accept|--decline [--reason <line>]
  lean-ctx tasks claim <number> --agent <id> [--minutes 5-240]
  lean-ctx tasks update <number> --summary <line> --agent <id> [--tokens <n>] [--brief-digest sha256:<hex>]
  lean-ctx tasks submit <number> --summary <line> --agent <id> --evidence <kind>:<ref>... [--failed] [--tokens <n>]
  lean-ctx tasks amend <number> --agent <id> --evidence <kind>:<ref>... [--summary <line>] [--reason <line>]
  lean-ctx tasks amend <number> [--agent <id>] --merge <sha> [--reason <line>]   (a done task)
  lean-ctx tasks release <number> [--agent <id>] [--reason <line>]
  lean-ctx tasks verify <number> --verdict accept|reject [--findings <line>] [--agent <id>]
  lean-ctx tasks stop <number> --reason <line>   (a person only)
  lean-ctx tasks priority <number> high|normal [--labels a,b]... [--clear-labels]   (a person only)
  lean-ctx tasks labels <number> <a,b,...>|--clear [--priority high|normal]       (a person only)
  lean-ctx tasks <action> … --local   (linked project: its local, not shared tasks)

Every command takes --json (Local Read v1) and --project-root <path>.
--agent <id>: the bus agent acting (`lean-ctx agent presence` lists them);
without it a person acts, named by --by <name> (default \"person\").
Anyone decides on a proposal; only agents claim; the agent that submitted
a result never verifies it, and a reject names its --findings; only a
person stops a task, with a --reason. Only the agent that submitted a result
amends it (no claim needed): while submitted, --evidence (the whole new list)
and --summary replace the old ones. A done task takes only --merge <sha>, once,
from its submitter, a person or a coordinator session, never the reviewer whose
accept made it done (not_merger). The history keeps
old and new.
Lists show high priority first, then by number. Priority is high or normal;
labels are up to 16 of [a-z0-9-]{1,32} and a write replaces them all.
Local claims last --minutes (default 60) and are renewed by update.
";

/// A local task's transition as Local Read shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct TransitionRow {
    pub seq: u64,
    pub event: &'static str,
    pub from: String,
    pub to: String,
    pub by: ByRow,
    pub at: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ByRow {
    pub kind: String,
    pub label: String,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct SharedRow {
    pub vault: String,
    pub number: u64,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct VerificationRow {
    pub verdict: String,
    pub by: ByRow,
    pub at: String,
    pub reason: Option<String>,
}

/// A local task in full: the Cloud task fields plus who moved it when.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct LocalDetail {
    #[serde(flatten)]
    pub detail: TaskDetail,
    pub approved_by: Option<ByRow>,
    pub verification: Option<VerificationRow>,
    pub transitions: Vec<TransitionRow>,
    pub shared: Option<SharedRow>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LocalList {
    pub project_root: String,
    pub vault: Option<String>,
    pub tasks: Vec<TaskRow>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LocalTaskDoc {
    pub project_root: String,
    pub vault: Option<String>,
    pub task: LocalDetail,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ChangeRow {
    pub number: u64,
    pub event: &'static str,
    pub state: String,
    pub seq: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Ack {
    pub project_root: String,
    pub vault: Option<String>,
    /// `null` when the write changed no state (a claim renewed).
    pub change: Option<ChangeRow>,
    /// The task after the write; `null` for a Cloud vault (read it with show).
    pub task: Option<LocalDetail>,
}

fn wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn by_row(actor: &lean_ctx_protocol::cloud::tasks::TaskActorV1) -> ByRow {
    ByRow {
        kind: wire(&actor.kind),
        label: actor.label.clone(),
        agent: actor.agent.clone(),
    }
}

/// The full Local Read view of `local` for the reader `agent`.
pub(crate) fn local_detail(local: &LocalTask, agent: Option<&str>) -> LocalDetail {
    let task = local::for_reader(&local.task, agent);
    let mut detail = detail(&TaskView {
        task: task.clone(),
        held_until: None,
    });
    if let Some(last) = local.transitions.last() {
        last.at.as_str().clone_into(&mut detail.row.updated);
    }
    LocalDetail {
        detail,
        approved_by: task.approved_by.as_ref().map(by_row),
        verification: task.verification.as_ref().map(|v| VerificationRow {
            verdict: wire(&v.verdict),
            by: by_row(&v.by),
            at: v.at.as_str().to_owned(),
            reason: v.reason.clone(),
        }),
        transitions: local
            .transitions
            .iter()
            .map(|t| TransitionRow {
                seq: t.seq,
                event: t.event.as_str(),
                from: wire(&t.from),
                to: wire(&t.to),
                by: by_row(&t.by),
                at: t.at.as_str().to_owned(),
                reason: t.reason.clone(),
            })
            .collect(),
        shared: local.shared.as_ref().map(|s| SharedRow {
            vault: s.vault.clone(),
            number: s.number,
            at: s.at.as_str().to_owned(),
        }),
    }
}

/// A local listing row: unlike a Cloud listing it carries goal, acceptance
/// and the claim holder.
pub(crate) fn local_row(local: &LocalTask, agent: Option<&str>) -> TaskRow {
    local_detail(local, agent).detail.row
}

impl From<TaskError> for Failure {
    fn from(error: TaskError) -> Self {
        let code = match &error {
            TaskError::NotFound(_) => Code::NotFound,
            TaskError::InvalidState { .. } => Code::Conflict,
            TaskError::Forbidden { .. } => Code::Forbidden,
            TaskError::Invalid(_) => Code::InvalidArgument,
            TaskError::Store(_) => Code::Unavailable,
        };
        Self::new(code, error.to_string())
    }
}

fn number(args: &[String]) -> Result<u64, Failure> {
    positionals(args)
        .get(1)
        .and_then(|n| n.trim_start_matches('#').parse::<u64>().ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| Failure::invalid("a task number is required"))
}

fn state_filter(args: &[String]) -> Result<Option<TaskState>, Failure> {
    flag(args, "--state")?
        .map(|s| {
            serde_json::from_value::<TaskState>(serde_json::Value::String(s.to_owned()))
                .ok()
                .filter(|s| *s != TaskState::Unknown)
                .ok_or_else(|| Failure::invalid("unknown --state"))
        })
        .transpose()
}

fn usage(args: &[String]) -> Result<Option<UsageV1>, Failure> {
    flag(args, "--tokens")?
        .map(|t| {
            t.parse()
                .map(|tokens| UsageV1 {
                    tokens,
                    usd_micros: None,
                })
                .map_err(|_| Failure::invalid("--tokens is a number"))
        })
        .transpose()
}

fn required<'a>(args: &'a [String], name: &str) -> Result<&'a str, Failure> {
    flag(args, name)?
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| Failure::invalid(format!("{name} is required")))
}

/// Who runs this process, from its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    /// A person's process (Cloud Desktop, a shell): no agent marker.
    Person,
    /// An agent that named itself (`LEAN_CTX_AGENT_ID` / `LCTX_AGENT_ID`).
    Agent(String),
    /// A process under an agent host (`CLAUDECODE`, `CODEX_THREAD_ID`,
    /// `CURSOR_TASK_ID`, `LEAN_CTX_AGENT`, `AI_AGENT`) without an agent id.
    UnnamedAgent,
}

impl Caller {
    pub(crate) fn agent_id(&self) -> Option<&str> {
        match self {
            Self::Agent(id) => Some(id),
            _ => None,
        }
    }
}

/// [`Caller`] from `env` (the process environment in [`caller`]). An
/// explicit agent id wins; any agent marker without one is an unnamed agent.
pub(crate) fn caller_from(env: impl Fn(&str) -> Option<String>) -> Caller {
    let set = |key: &str| {
        env(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(id) = set("LEAN_CTX_AGENT_ID")
        .or_else(|| set("LCTX_AGENT_ID"))
        .filter(|id| id != "local")
    {
        return Caller::Agent(id);
    }
    let marked = lean_ctx::core::agent_identity::host_from_env(&env).is_some()
        || set("LEAN_CTX_AGENT").is_some()
        || set("AI_AGENT").is_some();
    if marked {
        Caller::UnnamedAgent
    } else {
        Caller::Person
    }
}

/// The caller of this process.
pub(crate) fn caller() -> Caller {
    caller_from(|key| std::env::var(key).ok())
}

/// The agent a read is for (`mine`): the caller's id, else `--agent`.
fn reader(args: &[String], caller: &Caller) -> Result<Option<String>, Failure> {
    Ok(match caller.agent_id() {
        Some(id) => Some(id.to_owned()),
        None => flag(args, "--agent")?.map(str::to_owned),
    })
}

/// Who makes a write. The CLI authenticates no bus identity: it only keeps
/// an agent's process from acting as a person.
/// - A named agent acts as itself; `--by`, or an `--agent` naming another,
///   is refused.
/// - An unnamed agent (agent marker, no id) never acts as a person: `--by`
///   is refused, and `--agent <id>` is required.
/// - A person's process: `--agent <id>`, else a person (`--by <name>`).
fn actor(args: &[String], caller: &Caller) -> Result<Actor, Failure> {
    let named = flag(args, "--agent")?;
    let by = flag(args, "--by")?;
    match caller {
        Caller::Agent(id) => {
            if named.is_some_and(|named| named != id) {
                return Err(Failure::new(
                    Code::Forbidden,
                    format!("--agent names another agent than this process acts for ({id})"),
                ));
            }
            if by.is_some() {
                return Err(Failure::new(
                    Code::Forbidden,
                    format!("this process acts for agent {id}; --by (a person) is refused"),
                ));
            }
            Ok(Actor::agent(id.as_str()))
        }
        Caller::UnnamedAgent => {
            if by.is_some() {
                return Err(Failure::new(
                    Code::Forbidden,
                    "this process runs under an agent; it never acts as a person (--by is refused)",
                ));
            }
            named.map(Actor::agent).ok_or_else(|| {
                Failure::new(
                    Code::Forbidden,
                    "this process runs under an agent: name it with --agent <bus agent id> (it never acts as a person)",
                )
            })
        }
        Caller::Person => Ok(match named {
            Some(id) => Actor::agent(id),
            None => Actor::person(by.unwrap_or("person")),
        }),
    }
}

fn evidence_inputs(args: &[String]) -> Result<Vec<EvidenceInput>, Failure> {
    flags(args, "--evidence")?
        .into_iter()
        .map(|item| {
            item.split_once(':')
                .map(|(kind, reference)| EvidenceInput {
                    kind: kind.to_owned(),
                    reference: reference.to_owned(),
                })
                .ok_or_else(|| Failure::invalid("--evidence is <kind>:<ref>"))
        })
        .collect()
}

fn verdict(args: &[String]) -> Result<TaskVerdict, Failure> {
    match flag(args, "--verdict")? {
        Some("accept") => Ok(TaskVerdict::Accept),
        Some("reject") => Ok(TaskVerdict::Reject),
        _ => Err(Failure::invalid("--verdict is accept or reject")),
    }
}

/// `verify`: the verdict and its findings (required on reject).
fn verdict_findings(args: &[String]) -> Result<(TaskVerdict, Option<&str>), Failure> {
    let verdict = verdict(args)?;
    let findings = flag(args, "--findings")?.filter(|f| !f.trim().is_empty());
    if verdict == TaskVerdict::Reject && findings.is_none() {
        return Err(Failure::invalid(
            "verify --verdict reject needs --findings <line>",
        ));
    }
    Ok((verdict, findings))
}

/// `decide`: exactly one of `--accept` and `--decline`; true to accept.
fn decision(args: &[String]) -> Result<bool, Failure> {
    let has = |name: &str| args.iter().any(|a| a == name);
    match (has("--accept"), has("--decline")) {
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        _ => Err(Failure::invalid(
            "decide needs exactly one of --accept and --decline",
        )),
    }
}

fn summary(args: &[String]) -> Result<String, Failure> {
    match flag(args, "--summary")? {
        Some(s) if !s.trim().is_empty() => Ok(s.to_owned()),
        _ => positionals(args)
            .get(2)
            .map(|s| (*s).to_owned())
            .ok_or_else(|| Failure::invalid("--summary is required")),
    }
}

/// One local write: what changed, and the task afterwards.
fn local_write(
    root: &Path,
    agent: Option<&str>,
    write: impl FnOnce(
        &mut lean_ctx_tasks::Board,
        lean_ctx_time::UtcDateTime,
    ) -> Result<Option<Change>, TaskError>,
) -> Result<(Option<Change>, Option<LocalDetail>), Failure> {
    let mut after = None;
    let change = local::write(root, |board, now| {
        let change = write(board, now)?;
        let number = change.as_ref().map(|c| c.number);
        after = number.and_then(|n| board.tasks.get(&n).cloned());
        Ok(change)
    })?;
    Ok((change, after.map(|t| local_detail(&t, agent))))
}

fn change_row(change: &Change) -> ChangeRow {
    ChangeRow {
        number: change.number,
        event: change.event.as_str(),
        state: wire(&change.state),
        seq: Some(change.seq),
    }
}

/// The write `action` names, on the local store.
fn local_action(
    action: &str,
    args: &[String],
    root: &Path,
    caller: &Caller,
) -> Result<(Option<Change>, Option<LocalDetail>), Failure> {
    let by = actor(args, caller)?;
    let agent = by.agent_id().map(str::to_owned);
    let agent = agent.as_deref();
    let reason = flag(args, "--reason")?.map(str::to_owned);
    let reason = reason.as_deref();
    match action {
        "propose" => {
            let proposal = Proposal {
                title: required(args, "--title")?.to_owned(),
                goal: flag(args, "--goal")?.map(str::to_owned),
                acceptance: required(args, "--acceptance")?.to_owned(),
                role: flag(args, "--role")?.map(str::to_owned),
            };
            local_write(root, agent, |b, now| {
                b.propose(&by, proposal, now).map(Some)
            })
        }
        "decide" => {
            let (n, accept) = (number(args)?, decision(args)?);
            local_write(root, agent, |b, now| {
                b.decide(n, &by, accept, reason, now).map(Some)
            })
        }
        "claim" => {
            let n = number(args)?;
            let minutes = flag(args, "--minutes")?
                .map(|m| {
                    m.parse()
                        .map_err(|_| Failure::invalid("--minutes is 5-240"))
                })
                .transpose()?;
            let (change, task) = local_write(root, agent, |b, now| b.claim(n, &by, minutes, now))?;
            // A renewal changes no state; the task is still shown.
            let task = match task {
                Some(task) => Some(task),
                None => local::board(root)?
                    .tasks
                    .get(&n)
                    .map(|t| local_detail(t, agent)),
            };
            Ok((change, task))
        }
        "update" => {
            if flag(args, "--brief-digest")?.is_some() {
                return Err(Failure::invalid(
                    "--brief-digest applies to Cloud tasks only",
                ));
            }
            let (n, line, used) = (number(args)?, summary(args)?, usage(args)?);
            local_write(root, agent, |b, now| {
                b.update(n, &by, &line, used, now).map(Some)
            })
        }
        "submit" => {
            let n = number(args)?;
            let submission = Submission {
                summary: summary(args)?,
                evidence: local::evidence(root, evidence_inputs(args)?)?,
                usage: usage(args)?,
                outcome: if args.iter().any(|a| a == "--failed") {
                    TaskOutcome::Failed
                } else {
                    TaskOutcome::Completed
                },
            };
            local_write(root, agent, |b, now| {
                b.submit(n, &by, submission, now).map(Some)
            })
        }
        "amend" => {
            let n = number(args)?;
            let amendment = Amendment {
                summary: flag(args, "--summary")?.map(str::to_owned),
                evidence: local::evidence(root, evidence_inputs(args)?)?,
                merge_commit: flag(args, "--merge")?.map(str::to_owned),
                queen: lean_ctx_cloud::queens::this_session_is_queen(),
                reason: reason.map(str::to_owned),
            };
            local_write(root, agent, |b, now| {
                b.amend(n, &by, amendment, now).map(Some)
            })
        }
        "release" => {
            let n = number(args)?;
            local_write(root, agent, |b, now| {
                b.release(n, &by, reason, now).map(Some)
            })
        }
        "verify" => {
            let (n, (verdict, findings)) = (number(args)?, verdict_findings(args)?);
            local_write(root, agent, |b, now| {
                b.verify(n, &by, verdict, findings, now).map(Some)
            })
        }
        "stop" => {
            let n = number(args)?;
            local_write(root, agent, |b, now| b.stop(n, &by, reason, now).map(Some))
        }
        "priority" | "labels" => {
            person_only(args, caller)?;
            let (n, change) = local_read::tasks::fields_change(args)?;
            local_write(root, None, |b, now| {
                b.set_fields(n, &by, change.priority, change.labels, now)
                    .map(Some)
            })
        }
        other => Err(Failure::invalid(format!(
            "unknown tasks action '{other}' (see `lean-ctx tasks --help`)"
        ))),
    }
}

/// Priority and labels: a person's verbs. An agent's process, or a write
/// naming an `--agent`, is refused `forbidden`.
fn person_only(args: &[String], caller: &Caller) -> Result<(), Failure> {
    if !matches!(caller, Caller::Person) || flag(args, "--agent")?.is_some() {
        return Err(Failure::new(
            Code::Forbidden,
            local_read::tasks::AGENT_REFUSAL,
        ));
    }
    Ok(())
}

/// A decision or stop on a linked vault's task: LeanCTX Cloud acts as the
/// person this machine is linked to, so an agent's process, or a write
/// naming an `--agent`, is refused `forbidden`.
fn vault_person(args: &[String], caller: &Caller) -> Result<(), Failure> {
    if !matches!(caller, Caller::Person) || flag(args, "--agent")?.is_some() {
        return Err(Failure::new(
            Code::Forbidden,
            "on a Cloud vault the person this machine is linked to decides and stops tasks, never an agent",
        ));
    }
    Ok(())
}

/// A write on a linked project: the same Cloud calls as `cloud tasks`; a
/// person's decision and stop go to LeanCTX Cloud's engine routes.
fn cloud_action(
    action: &str,
    args: &[String],
    root: &Path,
    caller: &Caller,
) -> Result<ChangeRow, Failure> {
    let agent = || {
        actor(args, caller)?
            .agent_id()
            .map(str::to_owned)
            .ok_or_else(|| Failure::invalid("--agent <bus agent id> is required for a Cloud task"))
    };
    let ack = |ack: lean_ctx_protocol::cloud::tasks::TaskAckV1, event: &'static str| ChangeRow {
        number: ack.number,
        event,
        state: wire(&ack.state),
        seq: None,
    };
    let reason = flag(args, "--reason")?;
    match action {
        "claim" => {
            let minutes = flag(args, "--minutes")?
                .map(|m| m.parse().map_err(|_| Failure::invalid("--minutes is 5-15")))
                .transpose()?;
            let granted = cloud_tasks::claim(root, number(args)?, &agent()?, "cli", minutes)?;
            Ok(ChangeRow {
                number: granted.number,
                event: "claimed",
                state: "claimed".to_owned(),
                seq: None,
            })
        }
        "update" => {
            let (n, line, used) = (number(args)?, summary(args)?, usage(args)?);
            // §36: the digest of the brief stays on this machine until the
            // task's evidence pins it.
            if let Some(digest) = flag(args, "--brief-digest")? {
                lean_ctx_cloud::task_evidence::record_brief_at(root, n, digest)?;
            }
            Ok(ack(
                cloud_tasks::update(root, n, &agent()?, "cli", &line, used)?,
                "updated",
            ))
        }
        "submit" => {
            let outcome = if args.iter().any(|a| a == "--failed") {
                TaskOutcome::Failed
            } else {
                TaskOutcome::Completed
            };
            let done = cloud_tasks::submit(
                root,
                number(args)?,
                &agent()?,
                &summary(args)?,
                evidence_inputs(args)?,
                usage(args)?,
                outcome,
            )?;
            let event = if done.state == TaskState::Failed {
                "failed"
            } else {
                "submitted"
            };
            Ok(ack(done, event))
        }
        "release" => Ok(ack(
            cloud_tasks::release(root, number(args)?, &agent()?, reason)?,
            "released",
        )),
        "amend" => {
            let input = cloud_tasks::AmendInput {
                summary: flag(args, "--summary")?.map(str::to_owned),
                evidence: evidence_inputs(args)?,
                merge_commit: flag(args, "--merge")?.map(str::to_owned),
                queen: lean_ctx_cloud::queens::this_session_is_queen(),
                reason: reason.map(str::to_owned),
            };
            Ok(ack(
                cloud_tasks::amend(root, number(args)?, &agent()?, input)?,
                "amended",
            ))
        }
        "verify" => {
            let (verdict, findings) = verdict_findings(args)?;
            let done = cloud_tasks::verify(root, number(args)?, &agent()?, verdict, findings)?;
            let event = if done.state == TaskState::Done {
                "verified"
            } else {
                "rejected"
            };
            Ok(ack(done, event))
        }
        "priority" | "labels" => {
            person_only(args, caller)?;
            let (n, change) = local_read::tasks::fields_change(args)?;
            Ok(ack(
                lean_ctx_cloud::tasks::fields::set_fields(root, n, &change)?,
                "fields",
            ))
        }
        "decide" => {
            vault_person(args, caller)?;
            let (n, accept) = (number(args)?, decision(args)?);
            super::tasks_vault::decide(root, n, accept, reason)
        }
        "stop" => {
            vault_person(args, caller)?;
            super::tasks_vault::stop(root, number(args)?, reason)
        }
        "propose" => Err(Failure::new(
            Code::Forbidden,
            format!(
                "{action} on a task of a linked vault happens in the Cloud (`lean-ctx cloud tasks propose` queues a proposal)"
            ),
        )),
        other => Err(Failure::invalid(format!(
            "unknown tasks action '{other}' (see `lean-ctx tasks --help`)"
        ))),
    }
}

fn vault_of(root: &str) -> Option<String> {
    let store = lean_ctx_cloud::CloudStore::open().ok()?;
    lean_ctx_cloud::vault::connected_map(&store)
        .for_root(root)
        .map(|r| format!("{}/{}", r.ns, r.name))
}

/// `tasks.list` of an unlinked project (also `cloud tasks list --json`).
pub(crate) fn local_list(args: &[String], root: &str) -> Result<LocalList, Failure> {
    let agent = reader(args, &caller())?;
    let agent = agent.as_deref();
    let filter = LocalFilter {
        state: state_filter(args)?,
        role: flag(args, "--role")?.map(str::to_owned),
        mine: args.iter().any(|a| a == "--mine"),
    };
    let board = local::board(Path::new(root))?;
    Ok(LocalList {
        project_root: root.to_owned(),
        vault: None,
        tasks: local::select(&board, &filter, agent)
            .into_iter()
            .map(|t| local_row(t, agent))
            .collect(),
    })
}

/// `tasks.task` of an unlinked project (also `cloud tasks show --json`).
pub(crate) fn local_show(args: &[String], root: &str) -> Result<LocalTaskDoc, Failure> {
    let (n, agent) = (number(args)?, reader(args, &caller())?);
    let board = local::board(Path::new(root))?;
    let task = board.tasks.get(&n).ok_or(TaskError::NotFound(n))?;
    Ok(LocalTaskDoc {
        project_root: root.to_owned(),
        vault: None,
        task: local_detail(task, agent.as_deref()),
    })
}

/// `lean-ctx tasks …`.
pub(crate) fn cmd_tasks(args: &[String]) {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "help"))
    {
        print!("{HELP}");
        return;
    }
    let mut args: Vec<String> = args.to_vec();
    // The action is the first positional, wherever the flags stand.
    if positionals(&args).is_empty() {
        args.insert(0, "list".to_owned());
    }
    let action = positionals(&args)[0].to_owned();
    let caller = caller();
    let caller = &caller;
    if local_read::wants_json(&args) {
        local_read::print(&json_answer(&args, caller, local_read::Via::Cli));
        return;
    }
    let root = match local_read::project_root(&args) {
        Ok(root) => root,
        Err(failure) => exit_text(&failure),
    };
    let path = PathBuf::from(&root);
    match local::linked(&path) {
        Ok(true) if !wants_local(&args) => {
            if let Err(failure) = release_text_write(&action, &args, &root) {
                exit_text(&failure);
            }
            return linked_text(&action, &args, &root, caller);
        }
        Ok(true) => {
            if let Err(failure) = local_in_linked(&path, &action, &args) {
                exit_text(&failure);
            }
        }
        Ok(false) => {}
        // Never fall back to local tasks when the link cannot be read.
        Err(message) => exit_text(&Failure::new(Code::Unavailable, message)),
    }
    match local_text_answer(&action, &args, &root, caller) {
        Ok(text) => println!("{text}"),
        Err(failure) => exit_text(&failure),
    }
}

/// An unlinked project's (or `--local`) plain-text answer: a write passes
/// the release check first (G08), a withheld one writes nothing.
pub(crate) fn local_text_answer(
    action: &str,
    args: &[String],
    root: &str,
    caller: &Caller,
) -> Result<String, Failure> {
    release_text_write(action, args, root)?;
    text_answer(action, args, Path::new(root), caller)
}

/// The plain-text command's error line and status.
fn exit_text(failure: &Failure) -> ! {
    eprintln!("lean-ctx tasks: {}", failure.message);
    std::process::exit(failure.code.exit_status());
}

/// `--local`: on a linked project, act on its own local tasks.
fn wants_local(args: &[String]) -> bool {
    args.iter().any(|a| a == "--local")
}

/// `--local` on a linked project: the project's own local tasks, kept
/// reachable after a link that left them local (or came in through git)
/// until they are settled; never one that was brought into the vault.
fn local_in_linked(path: &Path, action: &str, args: &[String]) -> Result<(), Failure> {
    lean_ctx_cloud::bring_local::local_action_in_linked(path, action, number(args).ok())
        .map_err(|why| Failure::new(Code::Forbidden, why))
}

/// The `--json` document of `tasks <action> …` for `via`: the CLI prints
/// it, the local service sends it. Never ends the process — the socket
/// builds it inside the daemon. A linked project answers from Cloud (its
/// list and show as `cloud tasks`), any other from its local tasks.
pub(crate) fn json_answer(
    args: &[String],
    caller: &Caller,
    via: local_read::Via,
) -> local_read::Answer {
    let mut args: Vec<String> = args.to_vec();
    if positionals(&args).is_empty() {
        args.insert(0, "list".to_owned());
    }
    let action = positionals(&args)[0].to_owned();
    let root = match local_read::project_root(&args) {
        Ok(root) => root,
        Err(failure) => return local_read::Answer::failure(&failure),
    };
    let path = PathBuf::from(&root);
    let linked = match local::linked(&path) {
        Ok(true) if wants_local(&args) => match local_in_linked(&path, &action, &args) {
            Ok(()) => false,
            Err(failure) => return local_read::Answer::failure(&failure),
        },
        Ok(linked) => linked,
        // Never fall back to local tasks when the link cannot be read.
        Err(message) => {
            return local_read::Answer::failure(&Failure::new(Code::Unavailable, message));
        }
    };
    let preview = || write_preview(&action, &args);
    match (linked, action.as_str()) {
        (true, "list" | "show") => local_read::tasks::answer_for(&args, via),
        (true, _) => local_read::answer_released_write(
            "ctx_tasks",
            &root,
            "tasks.ack",
            via,
            &preview(),
            || {
                let change = cloud_action(&action, &args, &path, caller)?;
                Ok(Ack {
                    project_root: root.clone(),
                    vault: vault_of(&root),
                    change: Some(change),
                    task: None,
                })
            },
        ),
        (false, "list") => {
            local_read::answer_released("ctx_tasks", &root, "tasks.list", via, || {
                local_list(&args, &root)
            })
        }
        (false, "show") => {
            local_read::answer_released("ctx_tasks", &root, "tasks.task", via, || {
                local_show(&args, &root)
            })
        }
        (false, _) => local_read::answer_released_write(
            "ctx_tasks",
            &root,
            "tasks.ack",
            via,
            &preview(),
            || {
                let (change, task) = local_action(&action, &args, &path, caller)?;
                Ok(Ack {
                    project_root: root.clone(),
                    vault: None,
                    change: change.as_ref().map(change_row),
                    task,
                })
            },
        ),
    }
}

/// What the app-only person proposal answers (rc4-67, kind
/// `tasks.propose`): the `tasks.ack` fields, plus whether the proposal is
/// still queued and the origin the task carries.
#[derive(Debug, Serialize)]
pub(crate) struct PersonProposal {
    pub project_root: String,
    pub vault: Option<String>,
    /// `null` while the proposal waits in the queue (not sent yet).
    pub change: Option<ChangeRow>,
    pub queued: bool,
    /// `person`; `agent` when the project's Cloud does not take a
    /// person's origin yet (it records the task as before).
    pub origin: &'static str,
    /// The task after the write; local tasks only.
    pub task: Option<LocalDetail>,
}

/// The document of `POST /v1/local/cloud/tasks/propose` (rc4-67): a task the
/// person proposed in LeanCTX Code. App-only (`app_key`), so only the
/// person's confirmed click reaches it, never an agent. On a linked project
/// it is queued and sent with origin `person`; the Cloud names the
/// person this machine is linked to (nothing in the body names anyone). On
/// an unlinked one it is a local task proposed by a person.
pub(crate) fn person_propose_answer(args: &[String]) -> local_read::Answer {
    if local_read::tasks_sign::is_signed(args) {
        return signed_person_propose_answer(args);
    }
    let via = local_read::Via::Socket;
    let root = match local_read::project_root(args) {
        Ok(root) => root,
        Err(failure) => return local_read::Answer::failure(&failure),
    };
    let path = PathBuf::from(&root);
    let linked = match local::linked(&path) {
        Ok(linked) => linked,
        Err(message) => {
            return local_read::Answer::failure(&Failure::new(Code::Unavailable, message));
        }
    };
    let preview = write_preview("propose", args);
    local_read::answer_released_write(
        "ctx_tasks",
        &root,
        PERSON_PROPOSE_KIND,
        via,
        &preview,
        || {
            if !linked {
                let (change, task) = local_action("propose", args, &path, &Caller::Person)?;
                return Ok(PersonProposal {
                    project_root: root.clone(),
                    vault: None,
                    change: change.as_ref().map(change_row),
                    queued: false,
                    origin: "person",
                    task,
                });
            }
            let (change, queued, person) = cloud_person_propose(args, &path)?;
            Ok(PersonProposal {
                project_root: root.clone(),
                vault: vault_of(&root),
                change,
                queued,
                origin: if person { "person" } else { "agent" },
                task: None,
            })
        },
    )
}

/// The kind of [`person_propose_answer`]'s document.
pub(crate) const PERSON_PROPOSE_KIND: &str = "tasks.propose";

/// What `tasks.propose.prepare` answers (rc4-67): either the exact body
/// and the bytes LeanCTX Code signs with its task-propose key, or
/// `signed: false` and why (the app then sends the unsigned form, which a
/// project's Cloud records as an agent's).
#[derive(Debug, Serialize)]
pub(crate) struct PersonPrepared {
    pub project_root: String,
    pub signed: bool,
    /// `not_linked`, `not_connected`, `not_offered` or `no_task_key` when
    /// `signed` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_b64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signing_input_b64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vault_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id_expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl PersonPrepared {
    fn unsigned(project_root: String, reason: &'static str) -> Self {
        Self {
            project_root,
            signed: false,
            reason: Some(reason),
            body_b64: None,
            signing_input_b64: None,
            instance_id: None,
            vault_id: None,
            key_id_expected: None,
            expires_at: None,
        }
    }
}

/// The refusal of a person's proposal whose computer or project id is not
/// the Cloud's form (a connection from an older version).
const IDS_UNEXPECTED_TEXT: &str = "This computer's connection is from an older version; connect it again before proposing a task.";

/// The document of `POST /v1/local/cloud/tasks/propose/prepare` (rc4-67,
/// app-only): the person's proposal prepared for the app's signature. The
/// words pass the release check here, as they would on `tasks.propose`;
/// nothing is queued, sent or signed.
pub(crate) fn person_prepare_answer(args: &[String]) -> local_read::Answer {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
    use lean_ctx_cloud::tasks::propose;
    use local_read::tasks_sign;
    let via = local_read::Via::Socket;
    let root = match local_read::project_root(args) {
        Ok(root) => root,
        Err(failure) => return local_read::Answer::failure(&failure),
    };
    let path = PathBuf::from(&root);
    let preview = write_preview("propose", args);
    local_read::answer_released_write(
        "ctx_tasks",
        &root,
        tasks_sign::PREPARE,
        via,
        &preview,
        || {
            let title = required(args, "--title")?;
            let acceptance = required(args, "--acceptance")?;
            if !local::linked(&path).map_err(|m| Failure::new(Code::Unavailable, m))? {
                return Ok(PersonPrepared::unsigned(root.clone(), "not_linked"));
            }
            let Ok(connected) = cloud_tasks::connected(
                &path,
                lean_ctx_protocol::cloud::lease::CloudRight::TasksPropose,
            ) else {
                return Ok(PersonPrepared::unsigned(root.clone(), "not_connected"));
            };
            if !propose::person_origin_offered(&connected.session) {
                return Ok(PersonPrepared::unsigned(root.clone(), "not_offered"));
            }
            let Some(bound) = lean_ctx_cloud::consent::task_key::bound_task_key(&connected.store)
            else {
                return Ok(PersonPrepared::unsigned(root.clone(), "no_task_key"));
            };
            // Signed as the Cloud checks them (bd S1). Ids of another form
            // are refused, never answered unsigned: the app could then send
            // the person's proposal as an agent's.
            let Some((instance_id, vault_id)) = person_ids(
                &connected.session.instance.instance_id,
                &connected.project.vault_id,
            ) else {
                return Err(Failure::new(Code::InvalidState, IDS_UNEXPECTED_TEXT)
                    .with_reason("ids_unexpected"));
            };
            let fields = propose::Fields {
                title,
                goal: flag(args, "--goal")?,
                acceptance,
                role: flag(args, "--role")?,
            };
            let prepared = propose::prepare_person_task(
                connected.store.data_dir(),
                &path,
                &fields,
                &instance_id,
                &vault_id,
                lean_ctx_time::UtcDateTime::now(),
            )?;
            let signing_input_b64 = B64URL.encode(&prepared.signing_input);
            let body_b64 =
                tasks_sign::store().insert(&root, prepared, std::time::Instant::now())?;
            Ok(PersonPrepared {
                project_root: root.clone(),
                signed: true,
                reason: None,
                body_b64: Some(body_b64),
                signing_input_b64: Some(signing_input_b64),
                instance_id: Some(instance_id),
                vault_id: Some(vault_id),
                key_id_expected: Some(bound.key_id),
                expires_at: tasks_sign::expires_at(),
            })
        },
    )
}

/// `tasks.propose` in its signed form (rc4-67): the prepared body, checked
/// against the app's signature and the bound task-propose key, queued with
/// that signature and sent now with origin `person`.
fn signed_person_propose_answer(args: &[String]) -> local_read::Answer {
    use lean_ctx_cloud::tasks::propose;
    let via = local_read::Via::Socket;
    let root = match local_read::project_root(args) {
        Ok(root) => root,
        Err(failure) => return local_read::Answer::failure(&failure),
    };
    // Checked (the project among it) and claimed; given back below unless
    // the proposal was queued (bd S2).
    let ready = match local_read::tasks_sign::take_signed(args, &root) {
        Ok(ready) => ready,
        Err(failure) => return local_read::Answer::failure(&failure),
    };
    // The release check sees the words that leave, as they were prepared.
    let words = &ready.prepared.proposal;
    let mut fields = vec![
        "--title".to_owned(),
        words.title.clone(),
        "--acceptance".to_owned(),
        words.acceptance.clone(),
    ];
    for (flag, value) in [("--goal", &words.goal), ("--role", &words.role)] {
        if let Some(value) = value {
            fields.extend([flag.to_owned(), value.clone()]);
        }
    }
    let preview = write_preview("propose", &fields);
    let queued_it = std::cell::Cell::new(false);
    let answer = local_read::answer_released_write(
        "ctx_tasks",
        &root,
        PERSON_PROPOSE_KIND,
        via,
        &preview,
        || {
            let store = lean_ctx_cloud::CloudStore::open()?;
            let id = propose::enqueue_signed_person(
                store.data_dir(),
                &ready.prepared,
                &ready.signature,
            )?;
            // Queued: it leaves with the outbox now, sent or not.
            queued_it.set(true);
            let path = PathBuf::from(&root);
            let (change, queued, person) = send_queued_person(&store, &path, &id)?;
            Ok(PersonProposal {
                project_root: root.clone(),
                vault: vault_of(&root),
                change,
                queued,
                origin: if person { "person" } else { "agent" },
                task: None,
            })
        },
    );
    if !queued_it.get() {
        local_read::tasks_sign::store().release(&ready.body_b64);
    }
    answer
}

/// Queue the person's proposal for the linked vault and send it now: the
/// change (`None` while it waits), whether it is still queued, and whether
/// the Cloud records origin `person`.
fn cloud_person_propose(
    args: &[String],
    root: &Path,
) -> Result<(Option<ChangeRow>, bool, bool), Failure> {
    use lean_ctx_cloud::tasks::propose;
    let store = lean_ctx_cloud::CloudStore::open()?;
    let id = propose::propose_person_task(
        store.data_dir(),
        root,
        required(args, "--title")?,
        flag(args, "--goal")?,
        required(args, "--acceptance")?,
        flag(args, "--role")?,
    )?;
    // Unsigned: a Cloud records it as an agent's, whatever it announces.
    send_queued_person(&store, root, &id).map(|(change, queued, _)| (change, queued, false))
}

/// Send the queued person's proposal `id` now: the change (`None` while it
/// waits), whether it is still queued, and whether the Cloud records origin
/// `person`.
fn send_queued_person(
    store: &lean_ctx_cloud::CloudStore,
    root: &Path,
    id: &str,
) -> Result<(Option<ChangeRow>, bool, bool), Failure> {
    use lean_ctx_cloud::tasks::propose::{self, Delivery};
    let Ok(connected) = cloud_tasks::connected(
        root,
        lean_ctx_protocol::cloud::lease::CloudRight::TasksPropose,
    ) else {
        // Not connected now: it stays queued; the last answer of the Cloud
        // says how it will be recorded.
        let person =
            lean_ctx_cloud::session_ref::announced(store, propose::FEATURE_TASK_PERSON_ORIGIN);
        return Ok((None, true, person));
    };
    match propose::send_person_now(&connected.session, id) {
        (Some(Delivery::Sent(number, state)), person) => Ok((
            Some(ChangeRow {
                number,
                event: "proposed",
                state: wire(&state),
                seq: None,
            }),
            false,
            person,
        )),
        (Some(Delivery::Failed(problem)), _) => Err(Failure::new(
            Code::Unavailable,
            format!("the task proposal was not sent: {problem}"),
        )),
        // Waiting, or the scheduler sent it meanwhile: it is on its way.
        (Some(Delivery::Waiting(_)), person) => Ok((None, true, person)),
        (None, person) => Ok((None, false, person)),
    }
}

/// A write's request as the release point sees it before anything is
/// written or sent to Cloud (G08), for `--json`, the socket and plain text
/// alike: a withheld write writes nothing.
fn write_preview(action: &str, args: &[String]) -> serde_json::Value {
    let mut preview = local_read::request_preview(args, WRITE_FIELDS);
    if let serde_json::Value::Object(fields) = &mut preview {
        fields.insert("action".into(), action.into());
        // A summary may also stand as a positional (`update 3 "line"`).
        let text: Vec<&str> = positionals(args).into_iter().skip(2).collect();
        if !text.is_empty() {
            fields.insert("text".into(), text.join(" ").into());
        }
    }
    preview
}

/// The plain-text command's release check before a write (G08), the same
/// decision on the same preview as [`json_answer`]'s: `Err` when withheld,
/// and then nothing is written, locally or to Cloud.
pub(crate) fn release_text_write(action: &str, args: &[String], root: &str) -> Result<(), Failure> {
    if matches!(action, "list" | "show") {
        return Ok(());
    }
    local_read::release_text_write("ctx_tasks", root, "tasks.ack", &write_preview(action, args))
}

/// Every text field a task write sends or stores (the release preview).
const WRITE_FIELDS: &[&str] = &[
    "--title",
    "--goal",
    "--acceptance",
    "--role",
    "--summary",
    "--evidence",
    "--merge",
    "--reason",
    "--findings",
    "--verdict",
    "--agent",
    "--by",
    "--brief-digest",
];

fn text_answer(
    action: &str,
    args: &[String],
    root: &Path,
    caller: &Caller,
) -> Result<String, Failure> {
    let agent = reader(args, caller)?;
    let agent = agent.as_deref();
    match action {
        "list" => {
            let filter = LocalFilter {
                state: state_filter(args)?,
                role: flag(args, "--role")?.map(str::to_owned),
                mine: args.iter().any(|a| a == "--mine"),
            };
            let board = local::board(root)?;
            Ok(local::render_list(
                &local::select(&board, &filter, agent),
                agent,
                100,
            ))
        }
        "show" => {
            let n = number(args)?;
            let board = local::board(root)?;
            let task = board.tasks.get(&n).ok_or(TaskError::NotFound(n))?;
            Ok(local::render_task(task, agent))
        }
        _ => {
            let (change, _) = local_action(action, args, root, caller)?;
            Ok(change.map_or_else(
                || "Your claim is renewed.".to_owned(),
                |c| local::render_change(&c),
            ))
        }
    }
}

/// A linked project's plain-text command: Cloud, exactly as `lean-ctx cloud
/// tasks` (the `--json` documents are [`json_answer`]'s); `list` first
/// names the local tasks that are not shared.
fn linked_text(action: &str, args: &[String], root: &str, caller: &Caller) {
    let ordered = cloud_text_args(action, args, caller).unwrap_or_else(|f| exit_text(&f));
    if action == "list"
        && let Ok(left) = lean_ctx_cloud::bring_local::local_not_shared(Path::new(root))
        && let Some(note) = lean_ctx_cloud::bring_local::not_shared_note(&left)
    {
        println!("{note}");
    }
    if let Err(error) = super::cloud_tasks_cmd::run(&ordered) {
        eprintln!("lean-ctx tasks: {error}");
        std::process::exit(1);
    }
}

/// The arguments `cloud tasks` reads for a linked project's plain-text
/// command: positionals first (it reads the number and summary by
/// position), then the flags; a write carries the caller's agent as
/// `--agent`, exactly as the `--json` path resolves it.
fn cloud_text_args(action: &str, args: &[String], caller: &Caller) -> Result<Vec<String>, Failure> {
    let (positional, flags) = local_read::split_positionals(args);
    let mut ordered: Vec<String> = positional.iter().map(|a| (*a).to_owned()).collect();
    // Priority and labels are a person's (no `--agent`; `cloud tasks` checks).
    let writes = !matches!(action, "list" | "show" | "propose" | "priority" | "labels");
    let agent = if writes {
        Some(
            actor(args, caller)?
                .agent_id()
                .map(str::to_owned)
                .ok_or_else(|| {
                    Failure::invalid("--agent <bus agent id> is required for a Cloud task")
                })?,
        )
    } else {
        None
    };
    let mut skip = false;
    for flag in flags {
        if skip {
            skip = false;
        } else if agent.is_some() && (flag == "--agent" || flag == "--by") {
            skip = true;
        } else {
            ordered.push(flag.to_owned());
        }
    }
    if let Some(agent) = agent {
        ordered.extend(["--agent".to_owned(), agent]);
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_owned()).collect()
    }

    fn doc(kind: &str, body: &impl Serialize) -> Value {
        serde_json::from_str(&local_read::document(kind, body)).expect("one JSON object")
    }

    #[test]
    fn local_tasks_print_local_read_shapes_post_on_the_bus_and_a_linked_root_goes_to_cloud() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let (root, rs) = (dir.path(), dir.path().to_str().expect("utf-8 path"));
        let step = |list: &[&str]| local_action(list[0], &args(list), root, &Caller::Person);
        step(&[
            "propose",
            "--title",
            "Fix the flaky login test",
            "--acceptance",
            "50 green runs",
            "--agent",
            "a1",
        ])
        .expect("proposed");
        step(&["decide", "1", "--accept", "--by", "Yves"]).expect("a person accepts");
        step(&["claim", "1", "--agent", "a1"]).expect("the proposer claims");
        step(&[
            "submit",
            "1",
            "--summary",
            "Fixed the fixture race.",
            "--evidence",
            "commit:7be16a9596",
            "--agent",
            "a1",
        ])
        .expect("submitted");
        let refused = step(&["verify", "1", "--verdict", "accept", "--agent", "a1"])
            .expect_err("self verify");
        assert_eq!(refused.code, Code::Forbidden);
        let (change, task) =
            step(&["verify", "1", "--verdict", "accept"]).expect("a person verifies");
        let ack = doc(
            "tasks.ack",
            &Ack {
                project_root: rs.to_owned(),
                vault: None,
                change: change.as_ref().map(change_row),
                task,
            },
        );
        assert_eq!(
            ack["change"],
            json!({"number": 1, "event": "verified", "state": "done", "seq": 5})
        );
        assert_eq!(ack["vault"], Value::Null);
        assert_eq!(ack["task"]["state"], "done");

        let shown = doc(
            "tasks.task",
            &local_show(&args(&["show", "1"]), rs).expect("show"),
        );
        let task = &shown["task"];
        assert_eq!(shown["vault"], Value::Null);
        assert_eq!(task["result"]["outcome"], "completed");
        assert_eq!(
            task["result"]["evidence"],
            json!([{"kind": "commit", "ref": "7be16a9596"}])
        );
        assert_eq!(
            task["approved_by"],
            json!({"kind": "person", "label": "Yves", "agent": null})
        );
        assert_eq!(task["verification"]["verdict"], "accept");
        assert_eq!(task["shared"], Value::Null);
        let events: Vec<&str> = task["transitions"]
            .as_array()
            .expect("transitions")
            .iter()
            .map(|t| t["event"].as_str().expect("event"))
            .collect();
        assert_eq!(
            events,
            ["proposed", "accepted", "claimed", "submitted", "verified"]
        );
        assert_eq!(
            task["transitions"][2]["by"],
            json!({"kind": "instance", "label": "a1", "agent": "a1"})
        );

        let listed = doc(
            "tasks.list",
            &local_list(&args(&["list"]), rs).expect("list"),
        );
        assert_eq!(listed["tasks"][0]["acceptance"], "50 green runs");
        assert_eq!(listed["tasks"][0]["updated"], task["transitions"][4]["at"]);

        // Each transition is on the bus, keyed task:<n>:<event>:<seq>:<i>.
        let registry = lean_ctx::core::agents::AgentRegistry::load().expect("bus");
        let keys: Vec<&str> = registry
            .scratchpad
            .iter()
            .filter(|e| e.from_agent == local::SENDER)
            .filter_map(|e| e.metadata.get("lean_ctx.request_id").map(String::as_str))
            .collect();
        assert!(keys.contains(&"task:1:proposed:1:0"), "{keys:?}");
        assert!(keys.contains(&"task:1:verified:5:0"), "{keys:?}");

        // A checkout linked to a vault keeps Cloud's tasks.
        let store = lean_ctx_cloud::CloudStore::open().expect("cloud store");
        let mut map = lean_ctx_cloud::vault::VaultMap::default();
        map.vaults.insert(
            "stable".into(),
            lean_ctx_cloud::vault::VaultRecord {
                vault_id: "v_1".into(),
                ns: "acme".into(),
                name: "app".into(),
                sealed: false,
                roots: vec![rs.to_owned()],
            },
        );
        std::fs::create_dir_all(store.data_dir()).expect("cloud dir");
        map.save(store.data_dir()).expect("vault map");
        assert_eq!(local::linked(root), Ok(true));
        let refused = cloud_action(
            "decide",
            &args(&["decide", "1", "--accept"]),
            root,
            &Caller::Person,
        )
        .expect_err("sent to the Cloud, but no instance is connected");
        assert_eq!(refused.code, Code::NotConnected, "{}", refused.message);
        let agent = cloud_action(
            "decide",
            &args(&["decide", "1", "--accept", "--agent", "w1"]),
            root,
            &Caller::Person,
        )
        .expect_err("an agent never decides as the linked person");
        assert_eq!(agent.code, Code::Forbidden);
        // A stop without a reason is refused before the connection matters.
        let unreasoned = cloud_action("stop", &args(&["stop", "1"]), root, &Caller::Person)
            .expect_err("a stop needs a reason");
        assert_eq!(
            unreasoned.code,
            Code::InvalidArgument,
            "{}",
            unreasoned.message
        );
    }

    /// The socket builds `cloud tasks list|show` inside the daemon: a link
    /// state that cannot be read is an `unavailable` error document, never
    /// an exit of the process.
    #[test]
    fn an_unreadable_link_answers_unavailable_and_never_exits() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().to_str().expect("utf-8").to_owned();
        let store = lean_ctx_cloud::CloudStore::open().expect("cloud store");
        std::fs::create_dir_all(store.data_dir()).expect("cloud dir");
        std::fs::write(
            store
                .data_dir()
                .join(lean_ctx::core::vault_map::VAULTS_FILE),
            b"not json",
        )
        .expect("a broken vault map");
        for action in ["list", "show"] {
            let answer =
                local_read::tasks::answer(&args(&[action, "1", "--json", "--project-root", &root]));
            assert_eq!(answer.failed, Some(Code::Unavailable), "{}", answer.text);
        }
    }

    /// The local service's task routes (tasks_part): body keys become the
    /// CLI flags, the socket's reader is a person, and stop is a person
    /// verb that needs a reason and takes no agent.
    #[test]
    fn the_task_routes_propose_decide_and_stop_as_a_person() {
        use local_read::{Via, routes::args_of, tasks_part};
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().to_str().expect("utf-8").to_owned();
        let call = |path: &str, n: Option<&str>, body: Value| {
            let route = tasks_part::ROUTES
                .iter()
                .find(|r| r.path == path)
                .expect("a task route");
            let mut inputs: Vec<(String, Value)> = body
                .as_object()
                .expect("a body")
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            inputs.push(("project_root".into(), json!(root)));
            args_of(route, n, &inputs).map(|a| tasks_part::answer(route.kind, &a, Via::Socket))
        };
        let doc = |answer: local_read::Answer| -> Value {
            serde_json::from_str(&answer.text).expect("a document")
        };

        let proposed = call(
            "/v1/local/tasks/propose",
            None,
            json!({"title": "Fix the login test", "acceptance": "50 green runs"}),
        )
        .expect("routed");
        assert_eq!(doc(proposed)["change"]["event"], "proposed");
        let accepted = call(
            "/v1/local/tasks/{n}/decide",
            Some("1"),
            json!({"accept": true}),
        )
        .expect("routed");
        assert_eq!(doc(accepted)["change"]["state"], "open");

        assert!(
            call(
                "/v1/local/tasks/{n}/stop",
                Some("1"),
                json!({"agent": "w1", "reason": "x"})
            )
            .is_err(),
            "stop takes no agent"
        );
        let no_reason = call("/v1/local/tasks/{n}/stop", Some("1"), json!({})).expect("routed");
        assert_eq!(
            no_reason.failed,
            Some(Code::InvalidArgument),
            "{}",
            no_reason.text
        );
        let stopped = call(
            "/v1/local/tasks/{n}/stop",
            Some("1"),
            json!({"reason": "Not needed.", "by": "Yves"}),
        )
        .expect("routed");
        let stopped = doc(stopped);
        assert_eq!(stopped["change"]["event"], "stopped");
        assert_eq!(stopped["change"]["state"], "cancelled");
    }

    /// rc4-67: the person's proposal from LeanCTX Code is its own app-only
    /// route. Only the app key admits it, the CLI is refused, the body names
    /// no one (no agent, no name), and the task's origin is `person`. The
    /// agent's propose route stays as it was.
    #[test]
    fn the_app_only_route_proposes_as_the_person_and_names_no_one() {
        use local_read::{Via, app_key, routes::args_of, tasks_part};
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().to_str().expect("utf-8").to_owned();
        let route = tasks_part::ROUTES
            .iter()
            .find(|r| r.path == "/v1/local/cloud/tasks/propose")
            .expect("the person's route");
        assert_eq!(route.kind, tasks_part::PERSON_PROPOSE);
        assert!(app_key::guards(route.kind), "app-only");
        assert!(route.cli.is_empty(), "no CLI words");
        let agents = tasks_part::ROUTES
            .iter()
            .find(|r| r.path == "/v1/local/tasks/propose")
            .expect("the agent's route");
        assert!(!app_key::guards(agents.kind));

        let inputs = |body: Value| -> Vec<(String, Value)> {
            let mut inputs: Vec<(String, Value)> = body
                .as_object()
                .expect("a body")
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            inputs.push(("project_root".into(), json!(root)));
            inputs
        };
        for claim in [json!({"agent": "w1"}), json!({"by": "Someone else"})] {
            let mut body = json!({"title": "Fix the login test", "acceptance": "50 green runs"});
            body.as_object_mut()
                .unwrap()
                .extend(claim.as_object().unwrap().clone());
            assert!(
                args_of(route, None, &inputs(body)).is_err(),
                "the body names no one"
            );
        }
        let args = args_of(
            route,
            None,
            &inputs(json!({"title": "Fix the login test", "acceptance": "50 green runs"})),
        )
        .expect("routed");
        let cli = tasks_part::answer(route.kind, &args, Via::Cli);
        assert_eq!(cli.failed, Some(Code::AppOnly), "{}", cli.text);

        let answer = tasks_part::answer(route.kind, &args, Via::Socket);
        assert_eq!(answer.failed, None, "{}", answer.text);
        let doc: Value = serde_json::from_str(&answer.text).expect("a document");
        assert_eq!(doc["kind"], "tasks.propose");
        assert_eq!(doc["origin"], "person");
        assert_eq!(doc["queued"], false);
        assert_eq!(doc["change"]["event"], "proposed");
        assert_eq!(doc["task"]["origin"]["kind"], "person", "{doc}");

        // The signed form's prepare step: app-only too; an unlinked project
        // has nothing to sign (its task is a local one).
        let prepare = tasks_part::ROUTES
            .iter()
            .find(|r| r.path == "/v1/local/cloud/tasks/propose/prepare")
            .expect("the prepare route");
        assert_eq!(prepare.kind, "tasks.propose.prepare");
        assert!(app_key::guards(prepare.kind), "app-only");
        assert!(prepare.cli.is_empty(), "no CLI words");
        let args = args_of(
            prepare,
            None,
            &inputs(json!({"title": "Fix the login test", "acceptance": "50 green runs"})),
        )
        .expect("routed");
        let cli = tasks_part::answer(prepare.kind, &args, Via::Cli);
        assert_eq!(cli.failed, Some(Code::AppOnly), "{}", cli.text);
        let answer = tasks_part::answer(prepare.kind, &args, Via::Socket);
        assert_eq!(answer.failed, None, "{}", answer.text);
        let doc: Value = serde_json::from_str(&answer.text).expect("a document");
        assert_eq!(doc["kind"], "tasks.propose.prepare");
        assert_eq!(doc["signed"], false);
        assert_eq!(doc["reason"], "not_linked");
        assert!(doc.get("body_b64").is_none());

        // A signed form this process never prepared is refused, nothing sent.
        let signed = args_of(
            route,
            None,
            &inputs(json!({
                "body_b64": "bm9wZQ",
                "task_signature": "c2ln",
                "key_id": "abababababababab",
            })),
        )
        .expect("routed");
        let answer = tasks_part::answer(route.kind, &signed, Via::Socket);
        assert_eq!(answer.failed, Some(Code::InvalidState), "{}", answer.text);
        assert!(answer.text.contains("proposal_unknown"), "{}", answer.text);
    }

    #[test]
    fn an_agent_process_acts_as_its_agent_and_never_verifies_its_own_result() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path();
        let step =
            |caller: &Caller, list: &[&str]| local_action(list[0], &args(list), root, caller);
        let worker = &Caller::Agent("w1".to_owned());
        step(
            worker,
            &[
                "propose",
                "--title",
                "Fix the flaky login test",
                "--acceptance",
                "50 green runs",
            ],
        )
        .expect("proposed as w1");
        step(worker, &["decide", "1", "--accept"]).expect("w1 accepts");
        step(worker, &["claim", "1"]).expect("w1 claims");
        step(
            worker,
            &[
                "submit",
                "1",
                "--summary",
                "Fixed it.",
                "--evidence",
                "commit:7be16a9596",
            ],
        )
        .expect("w1 submits");
        // Without --agent the worker's process is still the worker, not a person.
        let own = step(worker, &["verify", "1", "--verdict", "accept"]).expect_err("self verify");
        assert_eq!(own.code, Code::Forbidden);
        assert!(own.message.contains("self_verify"), "{}", own.message);
        for spoof in [
            &["verify", "1", "--verdict", "accept", "--by", "Yves"][..],
            &["verify", "1", "--verdict", "accept", "--agent", "w2"][..],
        ] {
            assert_eq!(
                step(worker, spoof).expect_err("spoofed").code,
                Code::Forbidden
            );
        }
        // A process under an agent host without an id never acts as a person.
        let unnamed = &Caller::UnnamedAgent;
        for as_person in [
            &["verify", "1", "--verdict", "accept"][..],
            &["verify", "1", "--verdict", "accept", "--by", "Yves"][..],
        ] {
            assert_eq!(
                step(unnamed, as_person).expect_err("no person").code,
                Code::Forbidden
            );
        }
        assert_eq!(
            step(
                unnamed,
                &["verify", "1", "--verdict", "accept", "--agent", "w1"]
            )
            .expect_err("still its own result")
            .code,
            Code::Forbidden
        );
        // Another agent's process checks it.
        let (change, _) = step(
            unnamed,
            &["verify", "1", "--verdict", "accept", "--agent", "w2"],
        )
        .expect("verified");
        assert_eq!(change.expect("a transition").state, TaskState::Done);
    }

    #[test]
    fn the_caller_comes_from_the_environment_and_an_agent_id_wins() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(caller_from(env(&[])), Caller::Person);
        for marker in [
            "CLAUDECODE",
            "CODEX_THREAD_ID",
            "CURSOR_TASK_ID",
            "LEAN_CTX_AGENT",
            "AI_AGENT",
        ] {
            let pairs: &'static [(&str, &str)] = Box::leak(Box::new([(marker, "1")]));
            assert_eq!(caller_from(env(pairs)), Caller::UnnamedAgent, "{marker}");
        }
        assert_eq!(
            caller_from(env(&[("CLAUDECODE", "1"), ("LEAN_CTX_AGENT_ID", "w1")])),
            Caller::Agent("w1".to_owned())
        );
        assert_eq!(
            caller_from(env(&[("LEAN_CTX_AGENT_ID", "local")])),
            Caller::Person
        );
        // The process environment itself, through `caller()`.
        let _id = lean_ctx::test_env::EnvVarGuard::set("LEAN_CTX_AGENT_ID", "w9");
        assert_eq!(caller(), Caller::Agent("w9".to_owned()));
    }

    #[test]
    fn a_linked_plain_text_write_carries_the_callers_agent() {
        let worker = &Caller::Agent("w1".to_owned());
        let ordered = cloud_text_args(
            "submit",
            &args(&[
                "--failed",
                "submit",
                "3",
                "Gave up.",
                "--evidence",
                "commit:7be16a9596",
            ]),
            worker,
        )
        .expect("args");
        assert_eq!(
            ordered,
            args(&[
                "submit",
                "3",
                "Gave up.",
                "--failed",
                "--evidence",
                "commit:7be16a9596",
                "--agent",
                "w1"
            ])
        );
        let spoofed = cloud_text_args("verify", &args(&["verify", "3", "--agent", "w2"]), worker);
        assert_eq!(spoofed.expect_err("another agent").code, Code::Forbidden);
        assert!(cloud_text_args("list", &args(&["list"]), &Caller::UnnamedAgent).is_ok());
    }

    #[test]
    fn the_action_and_number_are_positionals_wherever_the_flags_stand() {
        let parsed = args(&["--json", "show", "1"]);
        assert_eq!(positionals(&parsed), ["show", "1"]);
        // --local and --accept are switches: neither takes the action.
        let parsed = args(&["--local", "decide", "1", "--accept"]);
        assert_eq!(positionals(&parsed), ["decide", "1"]);
        let parsed = args(&["--project-root", "/p", "show", "1", "--json"]);
        assert_eq!(positionals(&parsed), ["show", "1"]);
        assert_eq!(number(&parsed), Ok(1));
        let parsed = args(&["submit", "--agent", "w1", "3", "--failed", "Gave up."]);
        assert_eq!(number(&parsed), Ok(3));
        assert_eq!(summary(&parsed), Ok("Gave up.".to_owned()));
    }
}

/// The instance and vault ids a person's proposal is signed with, as the
/// Cloud checks them. A 1.x enrolment stores `inst_<32 hex>`: it is signed
/// as the dashed lowercase UUID the Cloud verifies with (rc4-82), not
/// refused as `ids_unexpected`.
fn person_ids(stored_instance_id: &str, vault_id: &str) -> Option<(String, String)> {
    lean_ctx_cloud::consent::task_key::canonical_person_ids(
        &lean_ctx_cloud::workers::canonical_instance_id(stored_instance_id),
        vault_id,
    )
}

#[cfg(test)]
mod fields_tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_1x_enrolment_proposes_with_the_dashed_instance_uuid() {
        let vault = "0f3c2b6a8d4e4a7b9c105e2f6a7b8c01";
        let want = Some((
            "3f1c2b6a-8d4e-4a7b-9c10-5e2f6a7b8c09".to_owned(),
            vault.to_owned(),
        ));
        assert_eq!(
            person_ids("inst_3F1C2B6A8D4E4A7B9C105E2F6A7B8C09", vault),
            want
        );
        assert_eq!(
            person_ids("3f1c2b6a-8d4e-4a7b-9c10-5e2f6a7b8c09", vault),
            want
        );
        assert_eq!(person_ids("inst_short", vault), None);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn a_person_sets_a_local_tasks_priority_and_labels_and_lists_put_high_first() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let (root, rs) = (dir.path(), dir.path().to_str().expect("utf-8 path"));
        let step = |who: &Caller, list: &[&str]| local_action(list[0], &args(list), root, who);
        for title in ["first", "second"] {
            step(
                &Caller::Person,
                &[
                    "propose",
                    "--title",
                    title,
                    "--acceptance",
                    "done",
                    "--agent",
                    "a1",
                ],
            )
            .expect("proposed");
        }
        let (change, task) = step(
            &Caller::Person,
            &["priority", "2", "high", "--labels", "core,ui"],
        )
        .expect("a person sets it");
        let ack: Value = serde_json::from_str(&local_read::document(
            "tasks.ack",
            &Ack {
                project_root: rs.to_owned(),
                vault: None,
                change: change.as_ref().map(change_row),
                task,
            },
        ))
        .expect("one JSON object");
        assert_eq!(ack["change"]["event"], "fields");
        assert_eq!(ack["change"]["state"], "proposed");
        assert_eq!(ack["task"]["priority"], "high");
        assert_eq!(ack["task"]["labels"], json!(["core", "ui"]));
        assert_eq!(ack["task"]["fields_version"], 1);
        step(&Caller::Person, &["labels", "2", "--clear"]).expect("cleared");

        let list = local_list(&args(&["list"]), rs).expect("list");
        let order: Vec<u64> = list.tasks.iter().map(|t| t.number).collect();
        assert_eq!(order, [2, 1], "high first, then by number");
        assert!(list.tasks[0].labels.is_empty());
        assert_eq!(list.tasks[0].fields_version, Some(2));

        // An agent, or a person's write naming an agent, is refused.
        for (who, words) in [
            (
                Caller::Agent("a1".into()),
                vec!["priority", "1", "high", "--agent", "a1"],
            ),
            (
                Caller::UnnamedAgent,
                vec!["priority", "1", "high", "--agent", "a1"],
            ),
            (
                Caller::Person,
                vec!["priority", "1", "high", "--agent", "a1"],
            ),
        ] {
            let refused = step(&who, &words).expect_err("not a person");
            assert_eq!(refused.code, Code::Forbidden, "{who:?}");
        }
        // A wrong value is refused at once, naming what is allowed.
        let wrong = step(&Caller::Person, &["priority", "1", "urgent"]).expect_err("urgent");
        assert_eq!(wrong.code, Code::InvalidArgument);
        assert!(
            wrong.message.contains("high or normal"),
            "{}",
            wrong.message
        );
        let wrong = step(&Caller::Person, &["labels", "1", "Core"]).expect_err("upper case");
        assert_eq!(wrong.code, Code::InvalidArgument);
        assert_eq!(
            local_show(&args(&["show", "1"]), rs)
                .expect("show")
                .task
                .detail
                .row
                .fields_version,
            None,
            "nothing written"
        );
    }
}
