// SPDX-License-Identifier: Apache-2.0
//! `lean-ctx source run`: keeps the vault linked to a checkout in step with
//! an external knowledge source over the source contract v1
//! ([`lean_ctx_cloud::source`]).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use lean_ctx_cloud::source::RECONCILE;
use lean_ctx_cloud::source::agents;
use lean_ctx_cloud::source::client::SourceClient;
use lean_ctx_cloud::source::cycle::{self, DocVault, Report, SourceError, VaultPage, WriteOutcome};
use lean_ctx_cloud::source::state::SourceState;
use lean_ctx_cloud::{CloudError, CloudStore, docs};
use lean_ctx_server::tools::ctx_doc;
use zeroize::Zeroizing;

const USAGE: &str = "usage: lean-ctx source run --url <https://source> --instance <name> \
[--project-root <dir>] [--key-file <0600 file>] [--once]
       lean-ctx source learn --url … --instance … --ref <item id> --title <t> --body-file <f|->
       lean-ctx source answer --url … --instance … --question <text>

Keeps this checkout's linked vault in step with a knowledge source that
speaks the source contract v1 (/api/source/v1):
  - the source's own items (ids <instance>.<kind>.…) become doc pages,
    withdrawn ones become tombstones;
  - pages other instances shared in the vault go back as mirrors.
Wakes on the source's /events stream and on vault changes, and compares
both sides in full every 60 s. --once runs one full exchange and exits.

Agents: handoffs the source lists become tasks of the vault, and their
progress and results go back; questions other machines ask on the bus
are answered from the source. `learn` sends a learning anchored on a
source item, `answer` asks the source one question. Everything sent is
screened first.

The source key is read from LEAN_CTX_SOURCE_KEY or --key-file (a file only
you can read), never from the command line.";

const KEY_ENV: &str = "LEAN_CTX_SOURCE_KEY";
const TICK: Duration = Duration::from_secs(1);
const EVENTS_RETRY: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_mins(1);

pub(crate) fn run(args: &[String]) {
    let sub = args.first().map(String::as_str);
    match sub {
        Some("run" | "learn" | "answer") => {}
        Some("-h" | "--help" | "help") | None => {
            println!("{USAGE}");
            return;
        }
        Some(other) => {
            eprintln!("lean-ctx source: unknown subcommand {other}\n\n{USAGE}");
            std::process::exit(2);
        }
    }
    let opts = match Options::parse(&args[1..]) {
        Ok(o) => o,
        Err(why) => {
            eprintln!("lean-ctx source: {why}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let done = match sub {
        Some("learn") => learn(&opts),
        Some("answer") => answer(&opts),
        _ => serve(&opts),
    };
    if let Err(why) = done {
        eprintln!("lean-ctx source: {why}");
        std::process::exit(1);
    }
}

#[derive(Debug)]
struct Options {
    url: String,
    instance: String,
    root: String,
    key_file: Option<PathBuf>,
    once: bool,
    reference: Option<String>,
    title: Option<String>,
    body_file: Option<String>,
    question: Option<String>,
}

fn flag<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => args
            .get(i + 1)
            .filter(|v| !v.starts_with("--"))
            .map(|v| Some(v.as_str()))
            .ok_or_else(|| format!("{name} needs a value")),
    }
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        const KNOWN: [&str; 9] = [
            "--url",
            "--instance",
            "--project-root",
            "--key-file",
            "--once",
            "--ref",
            "--title",
            "--body-file",
            "--question",
        ];
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if !KNOWN.contains(&a) {
                return Err(format!("unknown argument {a}"));
            }
            i += if a == "--once" { 1 } else { 2 };
        }
        let url = flag(args, "--url")?.ok_or("--url is required")?.to_owned();
        let instance = flag(args, "--instance")?
            .ok_or("--instance is required")?
            .to_owned();
        if instance.is_empty()
            || !instance
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("--instance must be letters, digits, - or _".into());
        }
        let root = if let Some(r) = flag(args, "--project-root")? {
            r.to_owned()
        } else {
            let cwd = std::env::current_dir().map_err(|e| format!("cwd: {e}"))?;
            lean_ctx::core::protocol::detect_project_root_or_cwd(&cwd.to_string_lossy())
        };
        Ok(Self {
            url,
            instance,
            root,
            key_file: flag(args, "--key-file")?.map(PathBuf::from),
            once: args.iter().any(|a| a == "--once"),
            reference: flag(args, "--ref")?.map(str::to_owned),
            title: flag(args, "--title")?.map(str::to_owned),
            body_file: flag(args, "--body-file")?.map(str::to_owned),
            question: flag(args, "--question")?.map(str::to_owned),
        })
    }
}

/// The source key: `--key-file` (refused when others may read it), else
/// the environment.
fn read_key(file: Option<&Path>) -> Result<Zeroizing<String>, String> {
    let Some(path) = file else {
        return std::env::var(KEY_ENV)
            .map(|k| Zeroizing::new(k.trim().to_owned()))
            .map_err(|_| format!("no source key: set {KEY_ENV} or pass --key-file"));
    };
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{} is readable by others; chmod 600 it",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let text = Zeroizing::new(
        std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?,
    );
    Ok(Zeroizing::new(text.trim().to_owned()))
}

/// The vault linked to `root`, read and written through the doc pipeline
/// (release check, screening, signed events).
struct LinkedVault {
    root: String,
    queued: usize,
}

fn vault_error(e: &CloudError) -> SourceError {
    SourceError::Vault(e.to_string())
}

impl DocVault for LinkedVault {
    fn pages(&mut self) -> Result<Vec<VaultPage>, SourceError> {
        docs::with_vault(&self.root, |v| {
            let space = docs::space(v.target.replica)?;
            let slug_of = |id: &str| space.pages.get(id).map(|p| p.slug().to_owned());
            Ok(space
                .pages
                .values()
                .map(|p| VaultPage {
                    slug: p.slug().to_owned(),
                    markdown: lean_ctx_doc::links::to_slugs(&p.markdown(), slug_of),
                })
                .collect())
        })
        .map_err(|e| vault_error(&e))
    }

    fn write(&mut self, slug: &str, markdown: &str) -> Result<WriteOutcome, SourceError> {
        let preview = serde_json::json!({ "slug": slug, "content": markdown });
        if let Err(f) =
            super::local_read::release_text_write("ctx_doc", &self.root, "docs.saved", &preview)
        {
            return Ok(WriteOutcome::Refused(f.message));
        }
        let args = ctx_doc::Args {
            action: "write",
            slug: Some(slug),
            content: Some(markdown),
            kind: Some("reference"),
            status: Some("canonical"),
            ..ctx_doc::Args::default()
        };
        let queued = docs::with_vault(&self.root, |v| {
            let space = docs::space(v.target.replica)?;
            let specs = ctx_doc::plan_write(&space, &args, &[])?;
            if specs.is_empty() {
                return Ok(0);
            }
            let now = lean_ctx_time::UtcDateTime::now()
                .timestamp_millis()
                .unsigned_abs();
            let mut screen = lean_ctx_cloud::knowledge::screening::Screen::for_installation();
            docs::queue_specs(&v.target, specs, &mut screen, now).map(|ids| ids.len())
        });
        match queued {
            Ok(n) => {
                self.queued += n;
                Ok(WriteOutcome::Written)
            }
            Err(CloudError::Refused(why)) if why.starts_with("screened") => {
                Ok(WriteOutcome::Refused(why))
            }
            Err(e) => Err(vault_error(&e)),
        }
    }
}

impl LinkedVault {
    /// Sends what the last cycle queued.
    fn push(&mut self) {
        if self.queued == 0 {
            return;
        }
        match docs::push_queued(&self.root) {
            Ok(line) => {
                self.queued = 0;
                println!("source: {line}");
            }
            Err(e) => eprintln!("source: vault push not done yet ({e}); retried next cycle"),
        }
    }
}

/// Pulls the vault's newest events (what other instances shared), as
/// `lean-ctx cloud sync` does for this checkout. Best effort: the daemon
/// pulls on `log.advanced` as well.
fn pull(root: &str) -> Result<(), CloudError> {
    let config = lean_ctx::core::config::Config::load().cloud.clone();
    let store = CloudStore::open()?;
    let instance = store.instance()?.ok_or(CloudError::NotConnected)?;
    let record = lean_ctx_cloud::resolution::vault_for_root(&store, Path::new(root))?
        .ok_or_else(|| CloudError::Config("this checkout is not linked to a vault".into()))?;
    let trust = lean_ctx_cloud::root_cert::trust_root(&store, &config, &instance.url)?;
    let session = lean_ctx_cloud::auth::Session::load(store, trust)?;
    let _lock =
        lean_ctx_cloud::sync::auto::lock_vault(session.store.data_dir(), &record.vault_id, true)?;
    let mut screen = lean_ctx_cloud::knowledge::screening::Screen::for_installation();
    let synced =
        lean_ctx_cloud::sync::place::sync_vault(&session, &record, Path::new(root), &mut screen);
    lean_ctx_cloud::sync::auto::note_manual(&session.store, &record, synced.as_ref());
    synced.map(|_| ())
}

/// Size and mtime of the vault replica's files: changes when the daemon
/// stored new events (a `log.advanced` from Cloud) or a page was written.
fn replica_mark(dir: &Path) -> Vec<(u64, Option<SystemTime>)> {
    ["replica.db", "replica.db-wal"]
        .iter()
        .map(|f| {
            std::fs::metadata(dir.join(f))
                .map(|m| (m.len(), m.modified().ok()))
                .unwrap_or((0, None))
        })
        .collect()
}

fn print_report(report: &Report) {
    if report.is_empty() {
        return;
    }
    println!("source: {}", report.summary());
    for id in &report.written {
        println!("  page    {id}");
    }
    for id in &report.withdrawn {
        println!("  withdrawn {id}");
    }
    for id in &report.mirrored {
        println!("  mirror  {id}");
    }
    for id in &report.unmirrored {
        println!("  removed {id}");
    }
    for (id, why) in &report.skipped {
        println!("  skipped {id}: {why}");
    }
}

fn serve(opts: &Options) -> Result<(), String> {
    let key = read_key(opts.key_file.as_deref())?;
    let client = SourceClient::new(&opts.url, key).map_err(|e| e.to_string())?;
    let base = client.base().to_owned();
    if !lean_ctx_cloud::local_docs::is_linked(&opts.root).map_err(|e| e.clone())? {
        return Err(format!(
            "{} is not linked to a vault (`lean-ctx cloud link <workspace>/<vault>`)",
            opts.root
        ));
    }
    let store = CloudStore::open().map_err(|e| e.to_string())?;
    docs::require_docs_protocol(&store).map_err(|e| e.to_string())?;
    let record = lean_ctx_cloud::resolution::vault_for_root(&store, Path::new(&opts.root))
        .map_err(|e| e.to_string())?
        .ok_or("this checkout is not linked to a vault")?;
    let replica_dir = lean_ctx_cloud::replica::store::place_dir(store.data_dir(), &record.vault_id);
    let state_path = SourceState::path(store.data_dir(), &base, Path::new(&opts.root));
    let mut state =
        SourceState::load(&state_path, &base, &opts.instance).map_err(|e| e.to_string())?;
    let mut vault = LinkedVault {
        root: opts.root.clone(),
        queued: 0,
    };
    let mut screen = lean_ctx_cloud::knowledge::screening::Screen::for_installation();
    let mut check = |text: &str| screen.check(text).map_err(|b| b.to_string());

    let mut agents = AgentSide::new(&opts.root, &opts.instance);

    if opts.once {
        if let Err(e) = pull(&opts.root) {
            eprintln!("source: vault pull skipped ({e})");
        }
        let result = cycle::run_once(&client, &mut vault, &mut state, true, &mut check);
        agents.pass(&client, &mut state, &base, true);
        state.save(&state_path).map_err(|e| e.to_string())?;
        vault.push();
        let report = result.map_err(|e| e.to_string())?;
        print_report(&report);
        println!("source: in step with {base} ({})", report.summary());
        return Ok(());
    }

    let (wake, woken) = mpsc::channel::<()>();
    let events = SourceClient::new(&opts.url, read_key(opts.key_file.as_deref())?)
        .map_err(|e| e.to_string())?;
    std::thread::Builder::new()
        .name("source-events".into())
        .spawn(move || {
            loop {
                let sent = wake.clone();
                let ended = events.follow_events(|| {
                    let _ = sent.send(());
                });
                if let Err(e) = ended {
                    eprintln!("source: events: {e}; reconnecting");
                }
                std::thread::sleep(EVENTS_RETRY);
            }
        })
        .map_err(|e| format!("events thread: {e}"))?;
    println!(
        "source: {} ⇄ vault @{}/{} as instance {}",
        base, record.ns, record.name, opts.instance
    );

    let mut last_full: Option<Instant> = None;
    let mut backoff = Duration::ZERO;
    loop {
        let full = last_full.is_none_or(|t| t.elapsed() >= RECONCILE);
        if full && let Err(e) = pull(&opts.root) {
            eprintln!("source: vault pull skipped ({e})");
        }
        let result = cycle::run_once(&client, &mut vault, &mut state, full, &mut check);
        agents.pass(&client, &mut state, &base, full);
        if let Err(e) = state.save(&state_path) {
            eprintln!("source: state not saved ({e})");
        }
        vault.push();
        match result {
            Ok(report) => {
                print_report(&report);
                backoff = Duration::ZERO;
                if full {
                    last_full = Some(Instant::now());
                }
            }
            Err(e) => {
                backoff = (backoff * 2).clamp(Duration::from_secs(2), BACKOFF_MAX);
                eprintln!("source: {e}; next try in {}s", backoff.as_secs());
                std::thread::sleep(backoff);
                continue;
            }
        }
        let mark = replica_mark(&replica_dir);
        loop {
            match woken.recv_timeout(TICK) {
                Ok(()) => {
                    while woken.try_recv().is_ok() {}
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if replica_mark(&replica_dir) != mark
                        || last_full.is_none_or(|t| t.elapsed() >= RECONCILE)
                    {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err("events thread ended".into()),
            }
        }
    }
}

fn client_of(opts: &Options) -> Result<SourceClient, String> {
    SourceClient::new(&opts.url, read_key(opts.key_file.as_deref())?).map_err(|e| e.to_string())
}

/// `lean-ctx source learn`: one learning, anchored on a source item.
fn learn(opts: &Options) -> Result<(), String> {
    let anchor = opts.reference.as_deref().ok_or("--ref is required")?;
    let title = opts.title.as_deref().ok_or("--title is required")?;
    let body = match opts.body_file.as_deref().ok_or("--body-file is required")? {
        "-" => {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                .map_err(|e| format!("stdin: {e}"))?;
            text
        }
        path => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?,
    };
    let client = client_of(opts)?;
    let mut screen = agents::installation_screen();
    agents::post_learning(&client, anchor, title, &body, &mut screen).map_err(|e| e.to_string())?;
    println!("source: learning sent for {anchor}");
    Ok(())
}

/// `lean-ctx source answer`: the source's answer to one question.
fn answer(opts: &Options) -> Result<(), String> {
    let question = opts.question.as_deref().ok_or("--question is required")?;
    let client = client_of(opts)?;
    let mut screen = agents::installation_screen();
    match agents::ask(&client, question, &mut screen).map_err(|e| e.to_string())? {
        Some(text) => println!("{text}"),
        None => println!("source: no answer"),
    }
    Ok(())
}

/// The agent side of a running connector: handoffs as vault tasks and
/// bus questions answered from the source.
struct AgentSide {
    root: String,
    instance: String,
    board: Option<agents::VaultBoard>,
    /// The local bus identity questions are read under.
    bus_id: Option<String>,
    /// A reason already printed (printed again only when it changes).
    told: Option<String>,
}

impl AgentSide {
    fn new(root: &str, instance: &str) -> Self {
        Self {
            root: root.to_owned(),
            instance: instance.to_owned(),
            board: None,
            bus_id: None,
            told: None,
        }
    }

    fn note(&mut self, why: String) {
        if self.told.as_ref() != Some(&why) {
            eprintln!("source: {why}");
            self.told = Some(why);
        }
    }

    /// Handoffs on full passes, questions every pass; problems are
    /// reported, never fatal to the doc exchange.
    fn pass(&mut self, client: &SourceClient, state: &mut SourceState, base: &str, full: bool) {
        if full {
            self.handoffs(client, state, base);
        }
        if let Err(why) = self.questions(client) {
            self.note(format!("bus questions skipped ({why})"));
        }
    }

    fn handoffs(&mut self, client: &SourceClient, state: &mut SourceState, base: &str) {
        if self.board.is_none() {
            match agents::VaultBoard::open(Path::new(&self.root)) {
                Ok(board) => self.board = Some(board),
                Err(e) => {
                    self.note(format!("handoffs skipped ({e})"));
                    return;
                }
            }
        }
        let Some(board) = self.board.as_mut() else {
            return;
        };
        let mut screen = agents::installation_screen();
        match agents::run_handoffs(client, board, &mut state.agents, base, &mut screen) {
            Ok(report) if !report.is_empty() => {
                for (id, n) in &report.taken {
                    println!("  handoff {id} → task #{n}");
                }
                for (id, why) in &report.skipped {
                    println!("  handoff {id} left: {why}");
                }
                println!("source: {}", report.summary());
            }
            Ok(_) => {}
            Err(e) => self.note(format!("handoffs: {e}")),
        }
    }

    /// Answer questions other machines asked on the bus, when the source
    /// has an answer; each question is read once.
    fn questions(&mut self, client: &SourceClient) -> Result<(), String> {
        use lean_ctx::core::agents::AgentRegistry;
        let id = if let Some(id) = self.bus_id.clone() {
            id
        } else {
            let role = format!("source:{}", self.instance);
            let (_, id) = AgentRegistry::mutate_locked(|registry| {
                registry.register("source", Some(&role), &self.root, None)
            })?;
            let id = id?;
            self.bus_id = Some(id.clone());
            id
        };
        let _ = AgentRegistry::heartbeat_persistent(&id);
        // Read and mark under one lock, so a question is taken once.
        let (_, asked) = AgentRegistry::mutate_locked(|registry| {
            let asked: Vec<(String, String, String)> = registry
                .unread_scoped(&id, &self.root)
                .into_iter()
                .filter(|e| e.category == "question" && e.is_cloud_inbound())
                .filter_map(|e| {
                    let (msg, text) = agents::bus_question(&e.message)?;
                    // A question addressed to one worker is that worker's.
                    let head = e.message.split(" — ").next().unwrap_or_default();
                    (!head.contains(" for wkr_"))
                        .then(|| (e.id.clone(), msg.to_owned(), text.to_owned()))
                })
                .collect();
            let ids: Vec<String> = asked.iter().map(|(e, _, _)| e.clone()).collect();
            if !ids.is_empty() {
                registry.mark_read(&id, &ids);
            }
            asked
        })?;
        if asked.is_empty() {
            return Ok(());
        }
        let mut screen = agents::installation_screen();
        for (_, msg, question) in asked {
            match agents::ask(client, &question, &mut screen) {
                Ok(Some(text)) => {
                    let extras = lean_ctx_cloud::bus::messages_v2::Extras {
                        reply_to: Some(&msg),
                        ..Default::default()
                    };
                    lean_ctx_cloud::bus::messages_v2::send(
                        &self.root,
                        &id,
                        Some("answer"),
                        &text,
                        extras,
                    )?;
                    println!("  answered {msg}");
                }
                Ok(None) => {}
                Err(e) => eprintln!("source: question {msg} not answered ({e})"),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn options_need_url_and_instance_and_refuse_unknown_flags() {
        let o = Options::parse(&args(&[
            "--url",
            "https://gts.example",
            "--instance",
            "zh",
            "--project-root",
            "/r",
            "--once",
        ]))
        .expect("parses");
        assert_eq!(
            (o.url.as_str(), o.instance.as_str(), o.root.as_str(), o.once),
            ("https://gts.example", "zh", "/r", true)
        );
        assert!(Options::parse(&args(&["--instance", "zh"])).is_err());
        assert!(Options::parse(&args(&["--url", "https://x", "--instance", "a.b"])).is_err());
        // A key on the command line is never accepted.
        assert!(
            Options::parse(&args(&[
                "--url",
                "https://x",
                "--instance",
                "zh",
                "--key",
                "k"
            ]))
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn key_file_readable_by_others_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("key");
        std::fs::write(&path, "k3y\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(read_key(Some(&path)).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(read_key(Some(&path)).expect("key").as_str(), "k3y");
    }
}
