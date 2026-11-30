// SPDX-License-Identifier: Apache-2.0

//! `lean-ctx cloud connect|status|disconnect|link` end to end against the
//! fake Cloud service, each run in its own throwaway home.
#![cfg(feature = "http-server")]

use crate::support::fake_cloud::{FakeCloud, FakeOptions, RecordedRequest};
use base64::Engine as _;
use lean_ctx_cloud::auth::Session;
use lean_ctx_cloud::status::report;
use lean_ctx_cloud::{CloudConfig, CloudStore};
use lean_ctx_protocol::cloud::lease::{CloudPlan, LeaseState};
use lean_ctx_protocol::cloud::status::CloudCliStatusV1;
use std::path::Path;
use std::process::{Command, Output};

struct Machine {
    home: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            home: tempfile::tempdir().unwrap(),
        };
        let config = machine.home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[cloud]\nroot_key = \"{}\"\n",
                FakeCloud::root_public_key_b64()
            ),
        )
        .unwrap();
        machine
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut full = vec!["cloud"];
        full.extend_from_slice(args);
        self.run_in(self.home.path(), &full)
    }

    /// Any `lean-ctx` command with `dir` as working directory and project root.
    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        let home = self.home.path();
        Command::new(env!("CARGO_BIN_EXE_lean-ctx"))
            .current_dir(dir)
            .env("LEAN_CTX_CLOUD_PREVIEW", "1")
            .env("HOME", home)
            .env("LEAN_CTX_PROJECT_ROOT", dir)
            .env("LEAN_CTX_DATA_DIR", home.join("data"))
            .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
            .env("LEAN_CTX_STATE_DIR", home.join("state"))
            .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
            .env("LEAN_CTX_HOOK_CHILD", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn store(&self) -> CloudStore {
        CloudStore::at(
            self.home.path().join("config/cloud"),
            self.home.path().join("data/cloud"),
        )
    }

    fn status_json(&self) -> CloudCliStatusV1 {
        let output = self.run(&["status", "--json"]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
    }

    fn connect(&self, fake: &FakeCloud) -> Output {
        self.run(&[
            "connect",
            "--url",
            &fake.url,
            "--no-browser",
            "--label",
            "test-box",
        ])
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn config_for(fake: &FakeCloud) -> CloudConfig {
    CloudConfig {
        url: Some(fake.url.clone()),
        root_key: Some(FakeCloud::root_public_key_b64()),
        ..CloudConfig::default()
    }
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// 3.12.0 ships without Cloud: without the test preview, `connect` and `link`
/// refuse with one line, exit non-zero and send nothing, even to a loopback
/// Cloud; `status` still answers "not connected".
#[test]
fn release_switch_refuses_connect_and_link_without_a_request() {
    if lean_ctx_cloud::CLOUD_AVAILABLE {
        return;
    }
    let fake = FakeCloud::start();
    let machine = Machine::new();
    let home = machine.home.path();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lean-ctx"))
            .current_dir(home)
            .env_remove("LEAN_CTX_CLOUD_PREVIEW")
            .env("HOME", home)
            .env("LEAN_CTX_PROJECT_ROOT", home)
            .env("LEAN_CTX_DATA_DIR", home.join("data"))
            .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
            .env("LEAN_CTX_STATE_DIR", home.join("state"))
            .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
            .env("LEAN_CTX_HOOK_CHILD", "1")
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["cloud", "connect", "--url", &fake.url, "--no-browser"][..],
        &["cloud", "connect", "--url", "https://cloud.example.com"][..],
        &["cloud", "connect"][..],
        &["cloud", "link", "acme/payments"][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert_eq!(
            text(&output.stderr).trim_end(),
            lean_ctx_cloud::NOT_AVAILABLE,
            "{args:?}"
        );
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    assert!(
        fake.requests().is_empty(),
        "no request may reach a LeanCTX Cloud server"
    );
    assert!(!home.join(".lean-ctx-cloud.json").exists());
    let status = run(&["cloud", "status"]);
    assert!(status.status.success(), "{status:?}");
    assert!(text(&status.stdout).contains("not connected"), "{status:?}");
}

/// #1314: `cloud status` names the team stop right after `cloud connect`,
/// without waiting for a daemon pass (an app-supervised daemon is not
/// restarted by the connect).
#[test]
fn connect_reads_the_team_stop_at_once() {
    let fake = FakeCloud::start_with(FakeOptions {
        team_stop: true,
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    let output = machine.connect(&fake);
    assert!(output.status.success(), "{output:?}");
    let raw: serde_json::Value =
        serde_json::from_slice(&machine.run(&["status", "--json"]).stdout).unwrap();
    let mut team_stop = raw["team_stop"].clone();
    // Read seconds ago: its age is only bounded.
    let age = team_stop.as_object_mut().and_then(|o| o.remove("age_s"));
    assert!(
        age.and_then(|a| a.as_u64()).is_some_and(|a| a < 60),
        "{raw}"
    );
    assert_eq!(raw["org_slug"], "acme-ag", "{raw}");
    assert_eq!(
        team_stop,
        serde_json::json!({"active": false, "reason": null, "since": null, "by": null,
            "generation": 0, "may_stop": true, "may_release": false, "cache": "fresh"}),
        "{raw}"
    );
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.method == "GET" && r.path.ends_with("/stop")),
        "connect asked the Cloud"
    );
}

#[test]
fn connect_status_disconnect_round_trip() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(!machine.status_json().connected);

    let output = machine.connect(&fake);
    assert!(output.status.success(), "{output:?}");
    let stdout = text(&output.stdout);
    assert!(stdout.contains("FAKE-"), "the user code is shown: {stdout}");
    // Personal, Team, Company: the team's company and the product plan name.
    assert!(
        stdout.contains("Connected test-box to Company Acme Group · Team Acme AG (Team plan)."),
        "{stdout}"
    );

    let status = machine.status_json();
    assert!(status.connected);
    assert_eq!(
        status.instance.as_ref().map(|i| i.label.as_str()),
        Some("test-box")
    );
    assert_eq!(
        status.org.as_ref().map(|o| o.name.as_str()),
        Some("Acme AG")
    );
    assert_eq!(status.url, fake.url);
    assert!(status.last_seen.is_some());
    let raw: serde_json::Value =
        serde_json::from_slice(&machine.run(&["status", "--json"]).stdout).unwrap();
    let mut keys: Vec<&str> = raw
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "available",
            "connected",
            "drafts",
            "filter_packs",
            "instance",
            "last_seen",
            "metrics_v2",
            "org",
            "policy_refusal",
            "url",
            "web_url"
        ]
    );
    // #1314: connect asked this Cloud, which does not offer the team stop.
    assert!(raw.get("team_stop").is_none(), "{raw}");
    assert_eq!(
        raw["drafts"],
        serde_json::json!({"queued": 0, "refused": 0})
    );
    // Local Read v1 only on opt-in (docs/contracts/local-read-v1.md): the
    // cockpit fields, plus the lease as a local reader sees it.
    let local: serde_json::Value = serde_json::from_slice(
        &machine
            .run(&["status", "--json", "--contract", "local-read/1"])
            .stdout,
    )
    .unwrap();
    assert_eq!(local["contract"], "local-read/1");
    assert_eq!(local["kind"], "cloud.status");
    assert_eq!(local["connected"], true);
    assert_eq!(local["plan"], "team");
    assert_eq!(local["lease_state"], "valid");
    assert!(local["lease_valid_until"].is_string());
    assert!(local["rights"].as_array().is_some_and(|r| !r.is_empty()));
    assert_eq!(local["trial_ends_at"], serde_json::Value::Null);

    let human = text(&machine.run(&["status"]).stdout);
    assert!(human.contains("Lease:        valid until"), "{human}");
    assert!(
        human.contains("Plan:         Team · up to 25 hosts connected at once"),
        "{human}"
    );
    assert!(
        human.contains("Workspace:    Company Acme Group · Team Acme AG"),
        "{human}"
    );

    let store = machine.store();
    let seed = std::fs::read_to_string(store.config_dir().join("instance.key")).unwrap();
    for request in fake.requests() {
        assert!(
            !request.body.contains(seed.trim()),
            "the instance key never leaves the machine"
        );
    }
    #[cfg(unix)]
    for file in [
        "instance.key",
        "kx.key",
        "instance.json",
        "lease.json",
        "keys.json",
        "token.json",
    ] {
        assert_eq!(mode(&store.config_dir().join(file)), 0o600, "{file}");
    }

    let again = machine.connect(&fake);
    assert!(
        text(&again.stdout).contains("Already connected"),
        "{again:?}"
    );
    assert_eq!(fake.seats_used(), 1);
    // Outside a project (no git remote) sharing is not asked and nothing is
    // recorded; the `[cloud]` settings apply as before (E2E 27.10. E3).
    // Connect says only that this computer is connected (MR !569).
    assert!(
        text(&again.stdout).contains("Done. This computer is connected to Acme AG."),
        "{again:?}"
    );
    assert!(!text(&again.stdout).contains("not shared"), "{again:?}");
    assert!(!store.config_dir().join("sharing.json").exists());

    let output = machine.run(&["disconnect"]);
    assert!(output.status.success(), "{output:?}");
    let said = text(&output.stdout);
    assert!(
        said.contains("revoked this host. Its connection is free now."),
        "{said}"
    );
    assert!(
        said.contains("on Personal it stays registered for 7 days"),
        "{said}"
    );
    assert!(!said.contains("seat is free"), "{said}");
    assert_eq!(fake.seats_used(), 0);
    let status = machine.status_json();
    assert!(!status.connected && status.instance.is_none());
}

/// CHECKLIST 2.1.1 + 2.1.3: one `connect` in a project signs in and records
/// the sharing answer for the workspace. The project's first share then
/// waits for the person's `link_vault` yes: no resolve (which would create
/// a vault) and no sync before it. After the yes, connect maps the project;
/// the next connect asks nothing and needs no request for the known vault.
#[test]
fn connect_confirms_sharing_once_and_maps_the_project_here() {
    use lean_ctx_cloud::consent::broker::Approval;
    use lean_ctx_cloud::consent::{Broker, Kind, State, Trust};
    let fake = FakeCloud::start();
    let machine = Machine::new();
    let repo = machine.home.path().join("payments");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        repo.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:acme/payments.git\n",
    )
    .unwrap();
    let connect = |extra: &[&str]| {
        let mut args = vec!["cloud", "connect", "--url", &fake.url, "--no-browser"];
        args.extend_from_slice(extra);
        machine.run_in(&repo, &args)
    };
    let resolves = || {
        fake.requests()
            .iter()
            .filter(|r| r.path == "/v1/vaults/resolve")
            .count()
    };

    let first = connect(&["--label", "test-box", "--yes"]);
    assert!(first.status.success(), "{first:?}");
    let stdout = text(&first.stdout);
    assert!(stdout.contains("choose the workspace"), "{stdout}");
    assert!(stdout.contains("From this machine that is:"), "{stdout}");
    assert!(
        stdout.contains("stays on this machine until you confirm"),
        "--yes never answers the first share: {stdout}"
    );
    assert_eq!(resolves(), 0, "no vault is created without the yes");
    let sharing = machine.store().config_dir().join("sharing.json");
    let decided: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sharing).unwrap()).unwrap();
    assert_eq!(decided["shared"], true);
    #[cfg(unix)]
    assert_eq!(mode(&sharing), 0o600);

    let sync = machine.run_in(&repo, &["cloud", "sync"]);
    let said = format!("{}{}", text(&sync.stdout), text(&sync.stderr));
    assert!(said.contains("consent_required"), "{said}");
    assert!(
        !said.contains("cns_"),
        "the request id is not printed: {said}"
    );
    assert_eq!(resolves(), 0, "sync waits for the yes too");

    // The person approves in their own terminal (`cloud consent approve`);
    // the test stands in for the typed confirmation.
    let store = machine.store();
    let broker = Broker::open(&store, Trust::load(&store, &config_for(&fake)));
    let pending = broker
        .list()
        .unwrap()
        .into_iter()
        .map(|l| l.record)
        .find(|r| r.state == State::Pending)
        .expect("a pending first-share request");
    assert_eq!(pending.kind, Kind::LinkVault);
    assert_eq!(pending.subject["vault"], "new/payments");
    let now = u64::try_from(lean_ctx_time::UtcDateTime::now().timestamp_millis()).unwrap();
    broker
        .approve(
            &pending.consent_id,
            Approval::TtyOnly { approved_at: now },
            now,
        )
        .unwrap();

    let mapped = connect(&[]);
    assert!(mapped.status.success(), "{mapped:?}");
    let stdout = text(&mapped.stdout);
    assert!(
        stdout.contains("This project syncs with the vault "),
        "{stdout}"
    );
    assert_eq!(resolves(), 1);

    let again = connect(&[]);
    assert!(again.status.success(), "{again:?}");
    let stdout = text(&again.stdout);
    assert!(stdout.contains("Already connected"), "{stdout}");
    assert!(
        !stdout.contains("From this machine that is:"),
        "answered once: {stdout}"
    );
    assert!(
        stdout.contains("This project syncs with the vault "),
        "{stdout}"
    );
    assert_eq!(resolves(), 1, "the known vault needs no request");

    assert!(machine.run(&["disconnect"]).status.success());
    assert!(!sharing.exists(), "the answer goes with the enrollment");
}

/// C0 2.1 "Connect and share": against a Cloud that offers the device
/// setup, connect names the project before the approval, takes the page's
/// answer from the enrollment (recorded with source `browser`), and `--yes`
/// answers nothing about sharing; the page learns how the step ended.
#[test]
fn connect_takes_the_sharing_answer_from_the_approval_page() {
    for share in [false, true] {
        let fake = FakeCloud::start_with(FakeOptions {
            device_setup: Some(share),
            ..FakeOptions::default()
        });
        let machine = Machine::new();
        let repo = git_project(&machine, "payments", "git@github.com:acme/payments.git");
        let out = machine.run_in(
            &repo,
            &[
                "cloud",
                "connect",
                "--url",
                &fake.url,
                "--no-browser",
                "--label",
                "test-box",
                "--yes",
            ],
        );
        assert!(out.status.success(), "{out:?}");
        let stdout = text(&out.stdout);
        assert!(
            stdout.contains("confirm what this machine shares"),
            "{stdout}"
        );
        assert!(
            !stdout.contains("From this machine that is:"),
            "the terminal does not ask again: {stdout}"
        );
        let expected = if share {
            "answered in the browser: shared with"
        } else {
            "answered in the browser: not shared"
        };
        assert!(stdout.contains(expected), "{stdout}");

        let requests = fake.requests();
        let setup = requests
            .iter()
            .find(|r| r.path == "/v1/device/setup")
            .expect("the project is announced");
        let body: serde_json::Value = serde_json::from_str(&setup.body).unwrap();
        assert_eq!(body["schema"], "leanctx.cloud.device-setup/v1");
        assert_eq!(body["project"]["name"], "payments");
        assert!(
            body["project"]["remote"]
                .as_str()
                .is_some_and(|r| r.contains("acme/payments")),
            "the remote the engine sees: {body}"
        );
        assert!(body["shares"].as_array().is_some_and(|s| !s.is_empty()));
        let result = requests
            .iter()
            .find(|r| r.path == "/v1/device/setup/result")
            .expect("the page learns how the project step ended");
        let result: serde_json::Value = serde_json::from_str(&result.body).unwrap();
        if !share {
            assert_eq!(result["state"], "kept_local");
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.path == "/v1/vaults/resolve")
                    .count(),
                0,
                "nothing is shared after a no on the page"
            );
        }

        let sharing = machine.store().config_dir().join("sharing.json");
        let decided: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&sharing).unwrap()).unwrap();
        assert_eq!(decided["shared"], share);
        assert_eq!(decided["source"], "browser");
    }
}

/// rc4-81: a "no" on the approval page switches every upload off; a later
/// yes on the page turns them back on (and the page lists what it turns
/// on), instead of recording a yes that still shares nothing.
#[test]
fn a_yes_after_a_no_on_the_approval_page_turns_sharing_back_on() {
    let machine = Machine::new();
    let repo = git_project(&machine, "payments", "git@github.com:acme/payments.git");
    let config = machine.home.path().join("config/config.toml");
    let connect = |fake: &FakeCloud| {
        let out = machine.run_in(
            &repo,
            &[
                "cloud",
                "connect",
                "--url",
                &fake.url,
                "--no-browser",
                "--label",
                "test-box",
                "--yes",
            ],
        );
        assert!(out.status.success(), "{out:?}");
        text(&out.stdout)
    };

    let no = FakeCloud::start_with(FakeOptions {
        device_setup: Some(false),
        ..FakeOptions::default()
    });
    let said = connect(&no);
    assert!(
        said.contains("answered in the browser: not shared"),
        "{said}"
    );
    let off = std::fs::read_to_string(&config).unwrap();
    assert!(
        off.contains("bus = \"off\""),
        "a no turns the bus off: {off}"
    );
    assert!(machine.run(&["disconnect"]).status.success());

    let yes = FakeCloud::start_with(FakeOptions {
        device_setup: Some(true),
        ..FakeOptions::default()
    });
    let said = connect(&yes);
    assert!(
        said.contains("answered in the browser: shared with"),
        "{said}"
    );
    let on = std::fs::read_to_string(&config).unwrap();
    assert!(
        !on.contains("bus = \"off\""),
        "the yes turned the bus on: {on}"
    );
    let requests = yes.requests();
    let setup = requests
        .iter()
        .find(|r| r.path == "/v1/device/setup")
        .expect("the project is announced");
    let body: serde_json::Value = serde_json::from_str(&setup.body).unwrap();
    assert!(
        body["shares"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v == "bus")),
        "the page lists what its yes turns on: {body}"
    );
}

/// The folder name and git remote reach Cloud only after a yes: without a
/// terminal and without `--yes`, the device setup names no project and
/// announces only the channels this version really sends.
#[test]
fn connect_names_no_project_to_cloud_before_a_yes() {
    let fake = FakeCloud::start_with(FakeOptions {
        device_setup: Some(true),
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    let repo = git_project(&machine, "payments", "git@github.com:acme/payments.git");
    let out = machine.run_in(
        &repo,
        &[
            "cloud",
            "connect",
            "--url",
            &fake.url,
            "--no-browser",
            "--label",
            "test-box",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    for request in fake.requests() {
        assert!(
            !request.body.contains("acme/payments") && !request.body.contains("\"payments\""),
            "{} {} named the project before a yes: {}",
            request.method,
            request.path,
            request.body
        );
    }
    let setup = fake
        .requests()
        .into_iter()
        .find(|r| r.path == "/v1/device/setup")
        .expect("the setup still announces the channels");
    let body: serde_json::Value = serde_json::from_str(&setup.body).unwrap();
    assert!(
        body.get("project").is_none_or(serde_json::Value::is_null),
        "{body}"
    );
    let shares = body["shares"].to_string();
    assert!(
        !shares.contains("receipts") && !shares.contains("usage"),
        "{shares}"
    );
}

/// The `Cloud-Protocol` header `request` was sent with.
fn sent_protocol(request: &RecordedRequest) -> Option<&str> {
    request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(lean_ctx_protocol::cloud::HEADER_PROTOCOL))
        .map(|(_, value)| value.as_str())
}

/// Every request, enrollment and session alike, sends `Cloud-Protocol: 2.1`, also when the instance card was not
/// answered (this fake has none), and the fake answers 1.x with `426`.
#[test]
fn every_request_sends_protocol_2_even_without_an_instance_card() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    let output = machine.connect(&fake);
    assert!(output.status.success(), "{output:?}");
    let requests = fake.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.method == "PATCH" && r.path.ends_with("/card")),
        "connect asks for the instance card"
    );
    assert!(requests.iter().any(|r| r.path == "/v1/device/code"));
    for request in &requests {
        assert_eq!(
            sent_protocol(request),
            Some("2.2"),
            "{} {}",
            request.method,
            request.path
        );
    }
    assert!(machine.status_json().connected);
}

/// Against a Cloud that speaks C0 2.0 the request header decides how Cloud
/// answers: every authenticated request, the token mint included, sends
/// `Cloud-Protocol: 2.x`, and so does the enrollment
/// before it (device code, token and setup), from the first request.
#[test]
fn against_a_2x_cloud_every_session_request_sends_protocol_2() {
    let fake = FakeCloud::start_with(FakeOptions {
        device_setup: Some(true),
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let enrollment: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/v1/device/") && r.path != "/v1/device/setup/result")
        .collect();
    for path in ["/v1/device/code", "/v1/device/token", "/v1/device/setup"] {
        assert!(
            enrollment.iter().any(|r| r.path == path),
            "{path}: {:?}",
            enrollment.iter().map(|r| &r.path).collect::<Vec<_>>()
        );
    }
    for request in &enrollment {
        assert!(
            sent_protocol(request).is_some_and(|v| v.trim_start().starts_with('2')),
            "{} {} sent Cloud-Protocol {:?}",
            request.method,
            request.path,
            sent_protocol(request)
        );
    }
    let store = machine.store();
    std::fs::remove_file(store.config_dir().join("token.json")).ok();
    let before = fake.requests().len();
    // `disconnect` tells Cloud through the session, minting a token first.
    let _ = machine.run(&["disconnect"]);
    let sent = fake.requests().split_off(before);
    assert!(
        sent.iter().any(|r| r.path.ends_with("/token")),
        "a token was minted: {:?}",
        sent.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    let session_requests = sent.iter().filter(|r| {
        r.path.ends_with("/token")
            || r.headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    });
    for request in session_requests {
        let protocol = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(lean_ctx_protocol::cloud::HEADER_PROTOCOL))
            .map(|(_, value)| value.as_str());
        assert!(
            protocol.is_some_and(|v| v.trim_start().starts_with('2')),
            "{} {} sent Cloud-Protocol {protocol:?}",
            request.method,
            request.path
        );
    }
}

/// Another root key than the one the fake signs with (32 bytes of 7).
const OTHER_ROOT: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

/// Cloud task #1: Cloud enrolled the key, the engine then refused the
/// answer (a key set not signed by its root). The spent key goes, the error
/// says how to go on, and the next connect works with a fresh key.
#[test]
fn a_connect_refused_after_enrolment_drops_its_key_and_the_next_one_works() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    let config = machine.home.path().join("config/config.toml");
    let right = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("[cloud]\nroot_key = \"{OTHER_ROOT}\"\n")).unwrap();

    let refused = machine.connect(&fake);
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("not signed by"), "{stderr}");
    // Cloud task lean-ctx #2: which root, and how to use the right one.
    assert!(
        stderr.contains("development root key from `[cloud] root_key`")
            && stderr.contains("remove `root_key` from `[cloud]`")
            && stderr.contains(&fake.url),
        "the error names the configured root and the fix: {stderr}"
    );
    assert!(
        stderr.contains("unused instance key was removed")
            && stderr.contains("lean-ctx cloud connect"),
        "the error names the way on: {stderr}"
    );
    let keys = machine.home.path().join("config/cloud");
    assert!(!keys.join("instance.key").exists() && !keys.join("kx.key").exists());
    assert!(!machine.status_json().connected);

    std::fs::write(&config, right).unwrap();
    let output = machine.connect(&fake);
    assert!(output.status.success(), "{output:?}");
    assert!(machine.status_json().connected);
}

/// Cloud task #1: `disconnect` on a machine that is not connected but holds
/// a key an unfinished connect left removes it.
#[test]
fn disconnect_removes_a_key_an_unfinished_connect_left() {
    let machine = Machine::new();
    lean_ctx_cloud::instance_key::InstanceKeys::load_or_create(&machine.store()).unwrap();
    let output = machine.run(&["disconnect"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        text(&output.stdout).contains("Removed the instance key an unfinished connect left"),
        "{output:?}"
    );
    assert!(lean_ctx_cloud::instance_key::InstanceKeys::load(&machine.store()).is_err());
    let again = machine.run(&["disconnect"]);
    assert_eq!(text(&again.stdout).trim(), "Not connected to the Cloud.");
}

/// Dogfood 25.10.: disconnect said "removed" while the instance stayed
/// active in Cloud. Cloud is told first; unreachable, nothing is removed and
/// the disconnect stays pending.
#[test]
fn an_unreachable_cloud_keeps_the_engine_and_a_pending_disconnect() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    let connected = machine.connect(&fake);
    assert!(connected.status.success(), "{connected:?}");
    drop(fake);
    let output = machine.run(&["disconnect"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Nothing was removed"), "{stdout}");
    assert!(!stdout.contains("Removed"), "{stdout}");
    let store = machine.store();
    assert!(store.instance().unwrap().is_some(), "credentials kept");
    assert!(store.config_dir().join("disconnect-pending.json").exists());
    let status = machine.run(&["status"]);
    assert!(
        text(&status.stdout).contains("Disconnect:   pending"),
        "{status:?}"
    );
}

#[test]
fn plan_and_seat_limits_are_explained_without_retrying() {
    let fake = FakeCloud::start_with(FakeOptions {
        seats_limit: 1,
        ..FakeOptions::default()
    });
    let first = Machine::new();
    assert!(first.connect(&fake).status.success());
    let second = Machine::new();
    let output = second.connect(&fake);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("all hosts the plan includes are registered (1 of 1)"),
        "{output:?}"
    );
    assert!(!second.status_json().connected);

    let no_plan = FakeCloud::start_with(FakeOptions {
        plan: None,
        ..FakeOptions::default()
    });
    let output = Machine::new().connect(&no_plan);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("Personal up to 3 hosts registered, up to 2 connected at once; Team and Enterprise up to 3 hosts registered, up to 2 connected at once per seat"),
        "{output:?}"
    );

    let old = FakeCloud::start_with(FakeOptions {
        min_instance: Some("9.0.0".into()),
        ..FakeOptions::default()
    });
    let output = Machine::new().connect(&old);
    assert!(
        text(&output.stderr).contains("needs lean-ctx 9.0.0"),
        "{output:?}"
    );
}

/// P7: a Personal slot that is cooling down after a revocation is explained
/// with its end and the web recovery, and `cloud status` keeps saying it.
#[test]
fn a_cooling_engine_slot_points_to_the_web_recovery_and_stays_in_status() {
    let reset = (lean_ctx_time::UtcDateTime::now() + lean_ctx_time::Duration::days(3))
        .to_rfc3339_opts(lean_ctx_time::SecondsFormat::Secs, true);
    let fake = FakeCloud::start_with(FakeOptions {
        seats_limit: 1,
        slot_cooldown_until: Some(reset.clone()),
        ..FakeOptions::default()
    });
    let first = Machine::new();
    assert!(first.connect(&fake).status.success());
    let second = Machine::new();
    let output = second.connect(&fake);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "all hosts the plan includes are registered (1 of 1); nothing is charged for more; \
             a revoked host stays registered until {reset} (7-day cool-down), or for a lost or broken \
             device, recover its slot now on the Cloud website (Hosts › Recover the slot now, with your \
             second factor; once per 30 days)"
        )),
        "{output:?}"
    );
    assert!(
        text(&output.stdout).contains(&format!("Hosts:        {} (Hosts page)", fake.url)),
        "{output:?}"
    );
    let status = second.run(&["status"]);
    assert!(
        text(&status.stdout).contains(&format!("Throttled:    connect until {reset}: ")),
        "{status:?}"
    );
    assert!(!second.status_json().connected);
}

#[test]
fn status_is_local_and_the_lease_moves_through_grace_to_lapsed() {
    let fake = FakeCloud::start_with(FakeOptions {
        plan: Some(CloudPlan::Personal),
        seats_limit: 2,
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let store = machine.store();
    let config = config_for(&fake);

    let root: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(FakeCloud::root_public_key_b64())
        .unwrap()
        .try_into()
        .unwrap();
    let mut session = Session::load(store.clone(), root).unwrap();
    let first = session.lease.lease.lease_id.clone();
    session.renew().unwrap();
    assert_ne!(
        session.lease.lease.lease_id, first,
        "renew issues a new signed lease"
    );

    let expires =
        lean_ctx_time::OffsetDateTime::parse_from_rfc3339(session.lease.lease.expires_at.as_str())
            .unwrap()
            .to_utc();
    let local = |at: lean_ctx_time::UtcDateTime| {
        at - lean_ctx_time::Duration::seconds(session.lease.offset_seconds)
    };
    let in_grace = report(
        &store,
        &config,
        local(expires + lean_ctx_time::Duration::hours(1)),
    );
    assert_eq!(in_grace.lease_state, Some(LeaseState::Grace));
    assert!(in_grace.cli_status().connected);
    let lapsed = report(
        &store,
        &config,
        local(expires + lean_ctx_time::Duration::days(8)),
    );
    assert_eq!(lapsed.lease_state, Some(LeaseState::Lapsed));
    assert!(!lapsed.cli_status().connected);

    // Without the service the status still answers from local state.
    drop(fake);
    assert!(machine.status_json().connected);

    // A tampered lease is never trusted.
    let lease_file = store.config_dir().join("lease.json");
    let tampered = std::fs::read_to_string(&lease_file)
        .unwrap()
        .replace("\"plan\": \"personal\"", "\"plan\": \"enterprise\"");
    std::fs::write(&lease_file, tampered).unwrap();
    let status = machine.status_json();
    assert!(!status.connected);
    assert!(text(&machine.run(&["status"]).stdout).contains("Problem:"));
}

#[test]
fn link_writes_the_repo_binding_and_help_has_no_side_effects() {
    let machine = Machine::new();
    let output = machine.run(&["--help"]);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("lean-ctx cloud connect"));
    assert!(!machine.home.path().join("config/cloud").exists());

    let output = machine.run(&["link", "acme/payments"]);
    assert!(output.status.success(), "{output:?}");
    let link: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(machine.home.path().join(".lean-ctx-cloud.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        link["repo"],
        serde_json::json!({"ns": "acme", "name": "payments"})
    );
    assert!(machine.home.path().join(".lean-ctx-id").exists());

    let output = machine.run(&["link", "no-slash"]);
    assert_eq!(output.status.code(), Some(1));
}

/// `cloud <sub> --help` prints that subcommand's usage, wherever the flag
/// stands; `cloud tasks help` too.
#[test]
fn cloud_subcommand_help_shows_its_own_usage() {
    let m = Machine::new();
    for (args, expected) in [
        (
            &["tasks", "--help"][..],
            "lean-ctx cloud tasks claim <number> --agent",
        ),
        (
            &["tasks", "help"][..],
            "lean-ctx cloud tasks claim <number> --agent",
        ),
        (
            &["tasks", "claim", "--help"][..],
            "lean-ctx cloud tasks claim <number> --agent",
        ),
        (&["worker", "--help"][..], "worker      Worker mode"),
    ] {
        let out = m.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let stdout = text(&out.stdout);
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
        assert!(
            !stdout.contains("Full command reference"),
            "{args:?}: {stdout}"
        );
    }
}

/// A git checkout with `README.md` committed at `HEAD` (the reference
/// [`remember`] gives every fact, so it passes the capture gate) and
/// `origin` as its remote.
fn git_project(machine: &Machine, name: &str, origin: &str) -> std::path::PathBuf {
    let project = machine.home.path().join(name);
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), format!("# {name}\n")).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["remote", "add", "origin", origin]);
    project
}

fn remember(machine: &Machine, project: &Path, value: &str, category: &str, key: &str) {
    let output = machine.run_in(
        project,
        &[
            "knowledge",
            "remember",
            value,
            "--category",
            category,
            "--key",
            key,
            "--ref",
            "file:README.md",
        ],
    );
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn session_learnings_stream_out_as_screened_drafts_and_revisions_stream_back() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(
        &machine,
        "payments",
        "https://ci-bot:ghp_tokentoken@github.com/acme/payments.git",
    );

    let canary = "ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789";
    remember(
        &machine,
        &project,
        "Billing uses Postgres 16 with logical replication.",
        "architecture-decision",
        "billing-db",
    );
    remember(
        &machine,
        &project,
        &format!("CI token is {canary}."),
        "architecture-decision",
        "ci-token",
    );
    remember(
        &machine,
        &project,
        "Escalations go to jane.doe@example.com.",
        "architecture-decision",
        "escalation",
    );

    let output = machine.run_in(&project, &["cloud", "sync"]);
    assert!(output.status.success(), "{output:?}");
    assert!(text(&output.stdout).contains("Sent draft #1"), "{output:?}");

    let requests = fake.requests();
    let home = machine.home.path().to_string_lossy().into_owned();
    for request in &requests {
        for leak in [
            canary,
            "ghp_tokentoken",
            "ci-bot",
            "jane.doe@example.com",
            home.as_str(),
        ] {
            assert!(
                !request.body.contains(leak),
                "{leak} left the machine in {}",
                request.path
            );
        }
    }
    for request in &requests {
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "cloud-names" && value == "vault"),
            "{} asked for the old names",
            request.path
        );
    }
    let resolve = requests
        .iter()
        .find(|r| r.path == "/v1/vaults/resolve")
        .unwrap();
    let resolve: serde_json::Value = serde_json::from_str(&resolve.body).unwrap();
    assert_eq!(resolve["label"], "payments");
    let draft_request = requests
        .iter()
        .find(|r| r.path.ends_with("/proposals") && r.method == "POST")
        .unwrap();
    let project_id = draft_request.path.split('/').nth(3).unwrap().to_string();
    let drafts = fake.proposals(&project_id);
    assert_eq!(drafts.len(), 1);
    let ops = drafts[0]["context_patch"]["ops"].as_array().unwrap();
    assert_eq!(ops.len(), 1, "only the clean fact is proposed: {ops:?}");
    assert_eq!(ops[0]["fact"]["kind"], "decision");
    assert!(
        drafts[0]["engine_screening"]["items_dropped"]
            .as_u64()
            .unwrap()
            >= 1
    );

    // A second sync has nothing new to say.
    let again = machine.run_in(&project, &["cloud", "sync"]);
    assert!(text(&again.stdout).contains("Nothing new"), "{again:?}");
    assert_eq!(fake.proposals(&project_id).len(), 1);

    // A reviewer merges a revision in Cloud; the next sync brings it to the agent.
    let revision = fake.publish_revision(
        &project_id,
        serde_json::json!({
            "format": "ctxpkg.research-context.v1",
            "facts": [{"id": "billing.replication", "kind": "decision",
                       "statement": "Billing replicates to the analytics cluster nightly."}],
            "relations": [],
        }),
    );
    let output = machine.run_in(&project, &["cloud", "sync"]);
    assert!(
        text(&output.stdout).contains(&format!("revision {revision} (1 facts)")),
        "{output:?}"
    );
    let recalled = machine.run_in(&project, &["knowledge", "recall", "--json", "replicates"]);
    assert!(
        text(&recalled.stdout).contains("Billing replicates to the analytics cluster nightly."),
        "{recalled:?}"
    );

    let status = text(&machine.run(&["status"]).stdout);
    assert!(
        status.contains("Drafts:       0 queued, 0 refused"),
        "{status}"
    );
}

/// A TOML org policy signed now with the fixture signer seed, requiring
/// filter packs, as a Cloud before 2.1 sent it (Cloud contract 1.8).
fn signed_org_policy_requiring(
    version: u64,
    pack: &str,
    required: Vec<lean_ctx_protocol::cloud::policy::RequiredFilterPackV1>,
) -> serde_json::Value {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ed25519_dalek::Signer as _;
    use sha2::Digest as _;
    let key = ed25519_dalek::SigningKey::from_bytes(&[0x4f; 32]);
    let public = key.verifying_key().to_bytes();
    let hex = |b: &[u8]| hex::encode(b);
    let at = |d: lean_ctx_time::Duration| {
        (lean_ctx_time::UtcDateTime::now() + d)
            .to_rfc3339_opts(lean_ctx_time::SecondsFormat::Secs, true)
    };
    // Declaration order of OrgPolicyStatementV2 is the signed order.
    #[derive(serde::Serialize)]
    struct Statement {
        schema: &'static str,
        organization_id: &'static str,
        key_id: String,
        policy_version: u64,
        issued_at: String,
        not_before: String,
        not_after: String,
        grace_seconds: u64,
        pack_digest: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        required_filter_packs: Vec<lean_ctx_protocol::cloud::policy::RequiredFilterPackV1>,
    }
    let statement = Statement {
        schema: "leanctx.org-policy/v2",
        organization_id: "org_acme",
        key_id: format!("key:ed25519-{}", &hex(&sha2::Sha256::digest(public))[..32]),
        policy_version: version,
        issued_at: at(lean_ctx_time::Duration::minutes(-5)),
        not_before: at(lean_ctx_time::Duration::minutes(-5)),
        not_after: at(lean_ctx_time::Duration::days(30)),
        grace_seconds: 86_400,
        pack_digest: format!("sha256:{}", hex(&sha2::Sha256::digest(pack.as_bytes()))),
        required_filter_packs: required,
    };
    let mut signing = b"leanctx.org-policy.v2\n".to_vec();
    signing.extend(serde_json::to_vec(&statement).unwrap());
    serde_json::json!({
        "statement": statement,
        "public_key": URL_SAFE_NO_PAD.encode(public),
        "signature": URL_SAFE_NO_PAD.encode(key.sign(&signing).to_bytes()),
        "pack_toml": pack,
    })
}

/// Cloud-Protocol 2.1 retired the TOML org policy: a bundle that still
/// carries a signed one (requiring a filter pack) is taken for its filter
/// packs only, `cloud status` shows no company policy, and a later bundle
/// without the policy and without the pack is accepted, never refused for
/// dropping it.
#[test]
fn a_toml_org_policy_is_ignored_and_never_refuses_a_bundle() {
    let fake = FakeCloud::start_with(FakeOptions::default());
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let pack = "name = \"acme-floor\"\nversion = \"1.0.0\"\ndescription = \"floor\"\n\n[context]\ndeny_tools = [\"ctx_url_read\"]\n";
    let filters = signed_filter_pack("acme-codenames", 1, "project-falcon", "block");
    let required = vec![lean_ctx_protocol::cloud::policy::RequiredFilterPackV1 {
        pack_id: "acme-codenames".into(),
        version: 1,
        sha256: filters["sha256"].as_str().unwrap().into(),
    }];
    let bundle = |version: u64, policy: serde_json::Value, packs: serde_json::Value| {
        serde_json::json!({
            "schema": "leanctx.cloud.policy-bundle/v1", "policy_version": version,
            "org_policy": policy, "unpin": null, "filter_packs": packs,
        })
    };
    fake.set_policy_bundle(bundle(
        1,
        signed_org_policy_requiring(1, pack, required),
        serde_json::json!([filters]),
    ));
    let output = machine.run(&["sync"]);
    assert!(
        text(&output.stdout).contains("Policy bundle verified (1 filter packs)."),
        "{output:?}"
    );
    let status = text(&machine.run(&["status"]).stdout);
    assert!(!status.contains("Company policy"), "{status}");
    assert!(
        status.contains("Filter packs: acme-codenames v1"),
        "{status}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&text(&machine.run(&["status", "--json"]).stdout)).unwrap();
    assert!(json.get("policy").is_none(), "{json}");

    // Cloud 2.1 sends neither the policy nor, here, the pack it listed.
    fake.set_policy_bundle(bundle(0, serde_json::Value::Null, serde_json::json!([])));
    let output = machine.run(&["sync"]);
    assert!(
        text(&output.stdout).contains("Policy bundle verified (0 filter packs)."),
        "{output:?}"
    );
    assert!(!text(&output.stderr).contains("refused"), "{output:?}");
    let status = text(&machine.run(&["status"]).stdout);
    assert!(!status.contains("Policy refused"), "{status}");
}

/// A filter pack signed with the fake's Cloud key, as Cloud lists it.
fn signed_filter_pack(
    pack_id: &str,
    version: u64,
    pattern: &str,
    action: &str,
) -> serde_json::Value {
    use base64::engine::general_purpose::STANDARD;
    use ed25519_dalek::Signer as _;
    use sha2::Digest as _;
    let statement = lean_ctx_protocol::cloud::canonical_json(&serde_json::json!({
        "schema": "leanctx.filter-pack/v1", "pack_id": pack_id, "version": version,
        "patterns": [{"id": "codename", "kind": "regex", "pattern": pattern, "action": action}],
    }))
    .unwrap();
    let mut signing = b"leanctx.filter-pack.v1\n".to_vec();
    signing.extend_from_slice(&statement);
    let signature = ed25519_dalek::SigningKey::from_bytes(&[0x53; 32]).sign(&signing);
    serde_json::json!({
        "pack_id": pack_id, "version": version,
        "sha256": hex::encode(sha2::Sha256::digest(&statement)),
        "envelope": {"statement_b64": STANDARD.encode(&statement), "kid": "cloud-2026-10",
                     "signature": STANDARD.encode(signature.to_bytes())},
    })
}

#[test]
fn org_filter_packs_keep_matching_learnings_on_the_machine() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    fake.set_policy_bundle(serde_json::json!({
        "schema": "leanctx.cloud.policy-bundle/v1", "policy_version": 0,
        "org_policy": null, "unpin": null,
        "filter_packs": [signed_filter_pack("acme-codenames", 1, "project-falcon", "block")],
    }));
    let output = machine.run(&["sync"]);
    assert!(
        text(&output.stdout).contains("1 filter packs"),
        "{output:?}"
    );
    assert!(text(&machine.run(&["status"]).stdout).contains("Filter packs: acme-codenames v1"));

    let project = git_project(&machine, "falcon", "git@github.com:acme/falcon.git");
    remember(
        &machine,
        &project,
        "Launch of project-falcon is in March.",
        "decision",
        "launch",
    );
    remember(
        &machine,
        &project,
        "Deploys run on Fridays after review.",
        "deploy",
        "day",
    );
    let output = machine.run_in(&project, &["cloud", "sync"]);
    assert!(text(&output.stdout).contains("Sent draft"), "{output:?}");
    for request in fake.requests() {
        assert!(
            !request.body.contains("project-falcon"),
            "the codename left the machine"
        );
    }

    // A pack whose signature was made by another key is refused; the good one stays.
    let mut forged = signed_filter_pack("acme-codenames", 2, "x", "block");
    forged["envelope"]["signature"] =
        signed_filter_pack("other", 1, "y", "block")["envelope"]["signature"].clone();
    fake.set_policy_bundle(serde_json::json!({
        "schema": "leanctx.cloud.policy-bundle/v1", "policy_version": 0,
        "org_policy": null, "unpin": null, "filter_packs": [forged],
    }));
    let output = machine.run(&["sync"]);
    assert!(
        text(&output.stderr).contains("signature does not verify"),
        "{output:?}"
    );
    assert!(text(&machine.run(&["status"]).stdout).contains("Filter packs: acme-codenames v1"));
}

#[test]
fn drafts_wait_in_the_outbox_while_cloud_is_offline() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(&machine, "offline", "git@github.com:acme/offline.git");
    remember(
        &machine,
        &project,
        "Releases are cut on Tuesdays.",
        "release",
        "cadence",
    );
    drop(fake);

    let output = machine.run_in(&project, &["cloud", "sync"]);
    assert!(
        output.status.success(),
        "a failed sync is no error: {output:?}"
    );
    let status = text(&machine.run(&["status"]).stdout);
    assert!(status.contains("Drafts:       1 queued"), "{status}");
    assert!(status.contains("Captured 1 fact"), "{status}");
}

#[test]
fn receipts_follow_the_engine_and_lease_switches() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let status = text(&machine.run(&["status"]).stdout);
    assert!(
        status.contains("Receipts:     not sent: the lease does not include receipts.upload"),
        "a Team lease has no receipts right: {status}"
    );
    let config = machine.home.path().join("config/config.toml");
    let mut toml = std::fs::read_to_string(&config).unwrap();
    toml.push_str("receipts_upload = false\n");
    std::fs::write(&config, toml).unwrap();
    let status = text(&machine.run(&["status"]).stdout);
    assert!(
        status.contains("Receipts:     not sent: switched off on this instance"),
        "{status}"
    );
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// A 2.x Cloud: the relay connects once the instance card answered.
fn cloud_2x() -> FakeCloud {
    FakeCloud::start_with(FakeOptions {
        instance_card: true,
        ..FakeOptions::default()
    })
}

/// `#ns/name` of the vault the machine's first linked checkout belongs to.
fn vault_address(home: &Path) -> String {
    let vaults: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("data/cloud/projects.json")).unwrap())
            .unwrap();
    let vault = vaults["projects"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    format!(
        "#{}/{}",
        vault["ns"].as_str().unwrap(),
        vault["name"].as_str().unwrap()
    )
}

/// `lean-ctx cloud bus relay --for <seconds>` on the machine at `home`.
fn relay_command(home: &Path, seconds: &str) -> Command {
    let mut relay = Command::new(env!("CARGO_BIN_EXE_lean-ctx"));
    relay
        .current_dir(home)
        .env("LEAN_CTX_CLOUD_PREVIEW", "1")
        .env("HOME", home)
        .env("LEAN_CTX_PROJECT_ROOT", home)
        .env("LEAN_CTX_DATA_DIR", home.join("data"))
        .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
        .env("LEAN_CTX_STATE_DIR", home.join("state"))
        .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
        .env("LEAN_CTX_HOOK_CHILD", "1")
        .args(["cloud", "bus", "relay", "--for", seconds]);
    relay
}

/// Another machine's worker, as the C0 fixtures name it.
const OTHER_WORKER: &str = "wkr_gawyravj36igdp3irdfo";

/// The relay follows the vault buses its active agents work in: what it
/// missed comes from its hello cursors, live messages over the open socket,
/// both into the local bus (fenced); the cursor is saved, so a restart
/// replays nothing.
#[test]
fn the_bus_relay_catches_up_from_its_cursors_and_files_deliveries_locally() {
    let fake = cloud_2x();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(&machine, "bus", "git@github.com:acme/bus.git");
    assert!(
        machine
            .run_in(&project, &["cloud", "sync"])
            .status
            .success()
    );
    let home = machine.home.path().to_path_buf();
    let address = vault_address(&home);
    let mut host = McpSession::start(&machine, &project);
    let registered = host.call(
        "ctx_agent",
        &serde_json::json!({"action": "register", "agent_type": "claude", "role": "dev"}),
    );
    assert!(registered.contains("Agent registered"), "{registered}");

    // Missed while offline: replayed from the hello cursors.
    let missed = fake.inject_event(
        &address,
        OTHER_WORKER,
        "progress",
        &serde_json::json!({"step": "E4 merged"}),
    );
    let mut relay = relay_command(&home, "30").spawn().unwrap();
    let delivered = |seq: u64| {
        fake.bus_deliveries()
            .iter()
            .any(|(_, to, s)| to == &address && *s == seq)
    };
    wait_for("the missed message", || delivered(missed));

    // Live: delivered over the open socket.
    let live = fake.inject_event(
        &address,
        OTHER_WORKER,
        "progress",
        &serde_json::json!({"step": "your turn"}),
    );
    wait_for("the live message", || delivered(live));
    let state = home.join("data/cloud/bus/state_v2.json");
    let cursor = || {
        std::fs::read(&state)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value["cursors"][&address].as_u64())
    };
    wait_for("the cursor saved", || cursor() == Some(live));
    let read = host.call("ctx_agent", &serde_json::json!({"action": "read"}));
    assert!(
        read.contains("E4 merged") && read.contains("your turn"),
        "{read}"
    );
    assert!(read.contains("[cloud]"), "fenced as foreign data: {read}");
    relay.kill().ok();
    relay.wait().ok();

    // A restart resumes after the cursor: nothing is delivered twice.
    let before = fake.bus_deliveries().len();
    let output = machine.run(&["bus", "relay", "--for", "3"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fake.bus_deliveries().len(),
        before,
        "no replay after the cursor"
    );
}

/// H2: tasks of a linked project are read through the contract, text from
/// Cloud arrives fenced as foreign data (X5), a task an agent proposes goes out
/// with the next sync (once, under its idempotency key) and is open at once
/// (agents orchestrate tasks, no person approves), and a claim goes out only
/// under the engine's opt-in.
#[test]
fn project_tasks_are_listed_opened_once_and_claimed_only_under_the_optin() {
    use lean_ctx_protocol::cloud::lease::CloudRight;
    let mut rights = FakeOptions::default().rights;
    rights.extend([
        CloudRight::TasksRead,
        CloudRight::TasksWork,
        CloudRight::TasksPropose,
    ]);
    let fake = FakeCloud::start_with(FakeOptions {
        rights,
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(&machine, "payments", "https://github.com/acme/payments.git");
    assert!(
        machine
            .run_in(&project, &["cloud", "sync"])
            .status
            .success()
    );
    let project_id = fake.project_ids().pop().expect("project resolved");
    let number = fake.add_task(
        &project_id,
        "Explain the retry budget",
        "A fact states the budget and why",
    );

    let list = machine.run_in(&project, &["cloud", "tasks", "list", "--state", "open"]);
    assert!(list.status.success(), "{list:?}");
    let listed = text(&list.stdout);
    let fence = listed
        .find("<<foreign-data kind=task_body")
        .expect("data header");
    assert!(
        listed.find("Explain the retry budget").unwrap() > fence,
        "{listed}"
    );
    let shown = text(
        &machine
            .run_in(&project, &["cloud", "tasks", "show", &number.to_string()])
            .stdout,
    );
    assert!(
        shown.starts_with(&format!("Cloud task #{number} — open (person)")),
        "{shown}"
    );
    assert!(shown.contains("Done when: A fact states the budget and why"));

    let claim = || {
        machine.run_in(
            &project,
            &[
                "cloud",
                "tasks",
                "claim",
                &number.to_string(),
                "--agent",
                "claude-a",
            ],
        )
    };
    // No opt-in: the worker gate refuses before anything is requested.
    let refused = claim();
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        text(&refused.stderr).contains("worker mode is not enabled for this task"),
        "{refused:?}"
    );
    assert!(
        fake.requests().iter().all(|r| !r.path.ends_with("/claim")),
        "no claim left the machine"
    );
    // Opted in for this repo: the claim goes out under the opt-in.
    let mut optin: serde_json::Value = serde_json::from_str(include_str!(
        "../../crates/lean-ctx-protocol/tests/fixtures/cloud/instance_optin.response.json"
    ))
    .unwrap();
    optin["vaults"] = serde_json::json!([project_id]);
    optin["used_today"]["day"] = serde_json::json!(
        lean_ctx_time::UtcDateTime::now()
            .format("%Y-%m-%d")
            .to_string()
    );
    fake.set_optin(optin.clone());
    let granted = claim();
    assert!(granted.status.success(), "{granted:?}");
    assert!(
        text(&granted.stdout).starts_with(&format!("Claimed task #{number} until ")),
        "{granted:?}"
    );
    let claimed = fake
        .requests()
        .into_iter()
        .rfind(|r| r.path.ends_with("/claim"))
        .expect("claim sent");
    let body: serde_json::Value = serde_json::from_str(&claimed.body).unwrap();
    assert_eq!(body["optin_id"], optin["optin_id"]);
    let cache = machine.home.path().join("data/cloud/task-claims.json");
    #[cfg(unix)]
    assert_eq!(mode(&cache) & 0o077, 0, "the claim cache is private");
    let lease =
        serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&cache).unwrap())
            .unwrap()["claims"][0]["claim"]["lease_id"]
            .as_str()
            .unwrap()
            .to_owned();
    assert!(
        !text(&granted.stdout).contains(&lease),
        "the lease id is never printed"
    );

    let propose = |title: &str| {
        machine.run_in(
            &project,
            &[
                "cloud",
                "tasks",
                "propose",
                "--title",
                title,
                "--acceptance",
                "The flaky timer test passes 100 runs in a row",
            ],
        )
    };
    // A linked repo's proposal goes out at once, not with the next sync (#280).
    let proposed = propose("Stabilise the timer test");
    assert!(proposed.status.success(), "{proposed:?}");
    assert!(
        text(&proposed.stdout).contains(&format!(
            "Created task #{}, open now (any agent may claim it).",
            number + 1
        )),
        "{proposed:?}"
    );
    // The same proposal again is the same task (idempotency key).
    assert!(propose("Stabilise the timer test").status.success());
    assert!(
        machine
            .run_in(&project, &["cloud", "sync"])
            .status
            .success()
    );
    let tasks = fake.tasks(&project_id);
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    assert_eq!(tasks[1]["state"], "open");
    assert_eq!(tasks[1]["origin"]["kind"], "agent");

    let secret = propose(&format!("Rotate {}", concat!("AKIA", "IOSFODNN7EXAMPLE")));
    assert_eq!(secret.status.code(), Some(1));
    assert!(
        text(&secret.stderr).contains("the title was not sent"),
        "{secret:?}"
    );
}

/// A `lean-ctx mcp` session on stdio, as an agent host runs it.
struct McpSession {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl McpSession {
    fn start(machine: &Machine, dir: &Path) -> Self {
        Self::start_in_app_session(machine, dir, None)
    }

    /// As [`Self::start`], launched by the app as its session `app_session`
    /// (`LEAN_CTX_SESSION_ID`).
    fn start_in_app_session(machine: &Machine, dir: &Path, app_session: Option<&str>) -> Self {
        let home = machine.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lean-ctx"));
        if let Some(app_session) = app_session {
            command.env("LEAN_CTX_SESSION_ID", app_session);
        }
        let mut child = command
            .current_dir(dir)
            .env("LEAN_CTX_CLOUD_PREVIEW", "1")
            .env("HOME", home)
            .env("LEAN_CTX_PROJECT_ROOT", dir)
            .env("LEAN_CTX_DATA_DIR", home.join("data"))
            .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
            .env("LEAN_CTX_STATE_DIR", home.join("state"))
            .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
            .env("LEAN_CTX_HOOK_CHILD", "1")
            .arg("mcp")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut session = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: std::io::BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
        };
        session.request(
            "initialize",
            &serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "cloud-suite", "version": "1"}}),
        );
        session
            .write(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        session
    }

    fn write(&mut self, message: &serde_json::Value) {
        use std::io::Write as _;
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
        use std::io::BufRead as _;
        self.next_id += 1;
        let id = self.next_id;
        self.write(
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "mcp closed");
            let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: &serde_json::Value) -> String {
        let reply = self.request(
            "tools/call",
            &serde_json::json!({"name": tool, "arguments": arguments}),
        );
        reply["result"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect()
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An agent that registers while the relay is connected is announced in a
/// fresh hello (the relay reconnects for it) and can post at once (Cloud,
/// like the fake, refuses a publish from a worker no hello announced).
#[test]
fn an_agent_registered_after_the_relay_connected_is_announced_and_can_send() {
    let fake = cloud_2x();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(&machine, "late", "git@github.com:acme/late.git");
    assert!(
        machine
            .run_in(&project, &["cloud", "sync"])
            .status
            .success()
    );
    let home = machine.home.path().to_path_buf();
    let mut relay = relay_command(&home, "60").spawn().unwrap();
    wait_for("the relay's first hello", || !fake.bus_hellos().is_empty());
    let sessions = fake.bus_sessions();

    // HN0: of this Instance's agents only the Queen the app registered
    // speaks on the vault bus; the late agent is that Queen session.
    const QUEEN_SESSION: &str = "app-session-late-queen";
    lean_ctx_cloud::queens::register_in(
        &home.join("data"),
        QUEEN_SESSION,
        Some("Late"),
        "2026-11-09T00:00:00Z",
    )
    .unwrap();
    let mut host = McpSession::start_in_app_session(&machine, &project, Some(QUEEN_SESSION));
    let registered = host.call(
        "ctx_agent",
        &serde_json::json!({"action": "register", "agent_type": "claude", "role": "late"}),
    );
    assert!(registered.contains("Agent registered"), "{registered}");
    // D6: only an explicitly addressed post leaves the machine; address it
    // to the vault this checkout is linked to.
    let address = vault_address(&home);
    let posted = host.call(
        "ctx_agent",
        &serde_json::json!({"action": "post", "message": "late agent reports in", "category": "status", "to_agent": address}),
    );
    assert!(posted.contains("Posted"), "{posted}");

    let late_worker = || {
        fake.bus_hellos().last().and_then(|(_, presence)| {
            presence
                .iter()
                // An app session's worker role carries its session suffix.
                .find(|p| {
                    p["role"]
                        .as_str()
                        .is_some_and(|r| r == "late" || r.starts_with("late-"))
                })
                .and_then(|p| p["worker_id"].as_str().map(str::to_string))
        })
    };
    wait_for("a hello announcing the late agent", || {
        late_worker().is_some()
    });
    let worker = late_worker().unwrap();
    wait_for("the late agent's post on the bus", || {
        fake.bus_events().iter().any(|message| {
            message["worker_id"] == worker.as_str()
                && message["type"] == "progress"
                && message["body"]["step"] == "late agent reports in"
        })
    });
    assert!(
        fake.bus_sessions() > sessions,
        "the fresh hello opened a new session"
    );
    relay.kill().ok();
    relay.wait().ok();
}

/// #252: a remote worker's role-gated claim was refused "[check: presence]"
/// although the worker was active on the local bus, and `cloud bus relay`
/// printed nothing. Cloud keeps a worker present only while the relay that
/// announced it is connected. Here the relay prints whom it announced (and
/// why another agent is not on a bus), the worker is present on the vault
/// address in its role, its claim of a role-gated task succeeds while the
/// relay runs, and once the relay is gone a claim is refused again.
#[test]
fn the_relay_announces_a_remote_worker_so_its_role_gated_claim_succeeds() {
    use lean_ctx_protocol::cloud::lease::CloudRight;
    let mut rights = FakeOptions::default().rights;
    rights.extend([CloudRight::TasksRead, CloudRight::TasksWork]);
    let fake = FakeCloud::start_with(FakeOptions {
        rights,
        instance_card: true,
        ..FakeOptions::default()
    });
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = git_project(&machine, "remote", "git@github.com:acme/remote.git");
    assert!(
        machine
            .run_in(&project, &["cloud", "sync"])
            .status
            .success()
    );
    let home = machine.home.path().to_path_buf();
    let address = vault_address(&home);
    let project_id = fake.project_ids().pop().expect("project resolved");
    let first = fake.add_task(&project_id, "Run the E2E", "Both instances pass");
    let second = fake.add_task(&project_id, "Run it again", "Both pass again");
    fake.set_task_role(&project_id, first, "tester");
    fake.set_task_role(&project_id, second, "tester");
    let mut optin: serde_json::Value = serde_json::from_str(include_str!(
        "../../crates/lean-ctx-protocol/tests/fixtures/cloud/instance_optin.response.json"
    ))
    .unwrap();
    optin["vaults"] = serde_json::json!([project_id]);
    optin["used_today"]["day"] = serde_json::json!(
        lean_ctx_time::UtcDateTime::now()
            .format("%Y-%m-%d")
            .to_string()
    );
    fake.set_optin(optin);

    let mut tester = McpSession::start(&machine, &project);
    let registered = tester.call(
        "ctx_agent",
        &serde_json::json!({"action": "register", "agent_type": "claude", "role": "tester"}),
    );
    let agent = registered
        .split("Agent registered: ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("an agent id in {registered}"))
        .to_string();
    // An agent in a checkout no vault is linked to: active, but on no bus.
    let loose = home.join("loose");
    std::fs::create_dir_all(&loose).unwrap();
    let mut stray = McpSession::start(&machine, &loose);
    let stray_said = stray.call(
        "ctx_agent",
        &serde_json::json!({"action": "register", "agent_type": "claude", "role": "stray"}),
    );
    assert!(stray_said.contains("Agent registered"), "{stray_said}");

    let claim = |number: u64| {
        machine.run_in(
            &project,
            &[
                "cloud",
                "tasks",
                "claim",
                &number.to_string(),
                "--agent",
                &agent,
            ],
        )
    };
    // Before any relay: not present, refused with the presence check.
    let before = claim(first);
    assert_eq!(before.status.code(), Some(1), "{before:?}");
    assert!(
        text(&before.stderr).contains("[check: presence]"),
        "{before:?}"
    );

    let relay = relay_command(&home, "12")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let present = || {
        fake.bus_presence()
            .iter()
            .any(|((to, _), (_, role))| to == &address && role == "tester")
    };
    wait_for("the tester present on the vault address", present);
    let granted = claim(first);
    assert!(granted.status.success(), "{granted:?}");
    assert!(
        text(&granted.stdout).starts_with(&format!("Claimed task #{first} until ")),
        "{granted:?}"
    );

    let output = relay.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "bus relay: connected to the Cloud; announced on {address}:"
        )),
        "the relay says where it announced: {said}"
    );
    let worker_line = said
        .lines()
        .find(|line| line.contains(&format!("(agent {agent} in ")))
        .unwrap_or_else(|| panic!("a line for {agent}: {said}"));
    assert!(
        worker_line.trim_start().starts_with("wkr_") && worker_line.contains("· tester ·"),
        "{worker_line}"
    );
    assert!(
        said.lines().any(|line| line.contains("stray")
            && line.contains("not on a bus: its checkout is not linked to a Cloud vault")),
        "the relay says why the stray agent is on no bus: {said}"
    );
    assert!(
        said.contains("The Cloud keeps a worker on the bus only while a relay is connected"),
        "{said}"
    );
    // The announce requests both registrations left before the relay ran
    // are answered by its first hello: it does not reconnect right after
    // it, which dropped the presence while the claim was on its way.
    assert!(
        !said.contains("announcing this machine's agents afresh"),
        "the relay announced once: {said}"
    );

    // The relay is gone: so is the presence, and the next claim is refused.
    wait_for("the presence dropped", || !present());
    let after = claim(second);
    assert_eq!(after.status.code(), Some(1), "{after:?}");
    assert!(
        text(&after.stderr).contains("[check: presence]"),
        "{after:?}"
    );
}

/// 24.10. prod deploy: after a Cloud restart every presence was gone until
/// the relays said hello again ~5 min later, because a session that ended
/// with an error kept the backoff of an earlier outage. Here Cloud is down
/// for two connects (the backoff grows), comes back, then restarts: the
/// relay is back with a hello within seconds, not after the old backoff.
#[test]
fn after_an_cloud_restart_the_relay_says_hello_again_within_seconds() {
    let fake = cloud_2x();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let home = machine.home.path().to_path_buf();
    let mut relay = relay_command(&home, "90").spawn().unwrap();
    wait_for("the relay's first hello", || fake.bus_hellos().len() == 1);

    // Down for two connects, then up again.
    fake.refuse_bus(2);
    fake.restart_bus();
    wait_for("a hello after the outage", || fake.bus_hellos().len() == 2);

    // A plain restart now: back within RECONNECT_FIRST + jitter (≤ 4 s).
    let restarted = std::time::Instant::now();
    fake.restart_bus();
    wait_for("a hello after the restart", || fake.bus_hellos().len() == 3);
    let back = restarted.elapsed();
    assert!(
        back < std::time::Duration::from_secs(8),
        "the relay came back after {back:?}"
    );
    assert_eq!(fake.bus_sessions(), 3, "one session per hello");
    relay.kill().ok();
    relay.wait().ok();
}

/// The bus CLI agents read with (lead, 25.10.): a mistyped subcommand fails
/// with exit 2 instead of printing the help with exit 0 (it looked like an
/// empty read), the help itself stays exit 0, and `agent read` names an
/// unknown bus id instead of reading nothing.
#[test]
fn agent_cli_refuses_unknown_subcommands_and_reads_once() {
    let machine = Machine::new();
    let home = machine.home.path();
    let typo = machine.run_in(home, &["agent", "reed", "--id", "x"]);
    assert_eq!(typo.status.code(), Some(2), "{typo:?}");
    assert!(
        String::from_utf8_lossy(&typo.stderr).contains("unknown subcommand 'reed'"),
        "{typo:?}"
    );
    let help = machine.run_in(home, &["agent"]);
    assert!(help.status.success(), "{help:?}");
    assert!(String::from_utf8_lossy(&help.stdout).contains("agent read --id"));
    let unknown = machine.run_in(home, &["agent", "read", "--id", "mcp-0-nobody"]);
    assert!(!unknown.status.success(), "{unknown:?}");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("not registered"),
        "{unknown:?}"
    );
}

/// Engine metrics v2 against the fake wire: held back without the release
/// switch; with it, signed hourly buckets per vault, idempotent per hour and
/// rev; policy off sends nothing and drops the buffer (K3, K15, K16).
#[test]
fn engine_metrics_go_signed_per_vault_hour_and_stop_when_policy_turns_them_off() {
    use lean_ctx_cloud::vault::{VaultMap, VaultRecord};
    use lean_ctx_protocol::cloud::metrics_v2::{
        PlanDefault, PolicyLevel, SharingPolicyValueV2, SharingStateV2, SharingValue,
    };
    use sha2::Digest as _;
    const VAULT: &str = "3f9a1c7e5b2d4a6f8e0c1b3d5f7a9c2e";
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let project = machine.home.path().join("payments");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    // The ledger's spelling of the root (no Windows `\\?\` prefix), as its repo_hash is taken.
    let canonical = lean_ctx::core::pathutil::safe_canonicalize(&project).unwrap();
    let mut map = VaultMap::default();
    map.vaults.insert(
        "stable".into(),
        VaultRecord {
            vault_id: VAULT.into(),
            ns: "acme".into(),
            name: "payments".into(),
            sealed: false,
            roots: vec![canonical.to_string_lossy().into_owned()],
        },
    );
    map.save(machine.store().data_dir()).unwrap();
    // A verified effective policy is in force (no bundle = nothing is sent).
    let floor_dir = machine.store().data_dir().join("policy/effective");
    std::fs::create_dir_all(&floor_dir).unwrap();
    let effective = serde_json::json!({
        "schema": lean_ctx_protocol::cloud::effective_policy::POLICY_DOCUMENT_SCHEMA,
        "security": {}, "context": {}, "sharing": {}
    });
    std::fs::write(
        floor_dir.join("floor.json"),
        serde_json::json!({
            "schema": lean_ctx_cloud::effective_floor::FLOOR_SCHEMA,
            "version": 1, "digest": "sha256:test",
            "not_after": (lean_ctx_time::UtcDateTime::now() + lean_ctx_time::Duration::days(1))
                .to_rfc3339_opts(lean_ctx_time::SecondsFormat::Secs, true),
            "policy": {"effective": effective, "vaults": []}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(floor_dir.join("required.json"), r#"{"version":1}"#).unwrap();
    let digest = sha2::Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hash: String = hex::encode(digest)[..16].into();
    let ledger = machine.home.path().join("data/savings/ledger.jsonl");
    std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    // Every ledger line carries one instant taken once, so all of them fall in
    // the same hour even when the test runs across an hour boundary (it failed
    // at 17:00:00Z with the lines split into two buckets). The plan default is
    // on since long ago (backfill), and the engine rebuilds the previous and the
    // current hour on each pass, so this hour is always collected and replaced.
    let at = lean_ctx_time::UtcDateTime::now().to_rfc3339();
    let line = |saved: u64| {
        format!(
            "{}\n",
            serde_json::json!({
                "ts": at,
                "tool": "ctx_read", "baseline_tokens": saved * 2, "actual_tokens": saved,
                "saved_tokens": saved, "repo_hash": hash, "evidence_class": "measured",
            })
        )
    };
    std::fs::write(&ledger, line(500)).unwrap();
    let hours = || {
        fake.requests()
            .iter()
            .filter(|r| r.path == "/v1/metrics/hours")
            .count()
    };
    let sync_released = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lean-ctx"));
        let home = machine.home.path();
        command
            .current_dir(home)
            .env("LEAN_CTX_CLOUD_PREVIEW", "1")
            .env("HOME", home)
            .env("LEAN_CTX_PROJECT_ROOT", home)
            .env("LEAN_CTX_DATA_DIR", home.join("data"))
            .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
            .env("LEAN_CTX_STATE_DIR", home.join("state"))
            .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
            .env("LEAN_CTX_HOOK_CHILD", "1")
            .env("LEAN_CTX_CLOUD_ENGINE_METRICS", "fake-wire")
            .args(["cloud", "sync"]);
        command.output().unwrap()
    };

    // Released (owner go 03.11.2026): one signed bucket with the vault's slice,
    // and status names the sharing without a release hold.
    let sync = sync_released();
    assert!(sync.status.success(), "{sync:?}");
    assert_eq!(hours(), 1, "{sync:?}");
    let status = text(&machine.run(&["status"]).stdout);
    assert!(
        status.contains("Sharing instance metrics with") && !status.contains("not released yet"),
        "{status}"
    );
    let stored = fake.metrics_hours();
    assert_eq!(stored.len(), 1);
    let (_, rev, bucket) = &stored[0];
    let slice = &bucket["slices"][0];
    assert_eq!(slice["vault"], VAULT);
    assert_eq!(slice["tokens"]["saved"], 500);
    assert_eq!(slice["savings"]["measured"], 500);
    let body = &fake
        .requests()
        .into_iter()
        .find(|r| r.path == "/v1/metrics/hours")
        .unwrap()
        .body;
    for leaked in [
        canonical.to_string_lossy().as_ref(),
        hash.as_str(),
        "payments",
    ] {
        assert!(!body.contains(leaked), "{leaked} left the engine: {body}");
    }

    // Nothing new: nothing is resent; new activity: a higher rev replaces it.
    assert!(sync_released().status.success());
    assert_eq!(hours(), 1, "an acked hour is not sent again");
    std::fs::write(&ledger, line(500) + &line(300)).unwrap();
    assert!(sync_released().status.success());
    let stored = fake.metrics_hours();
    assert_eq!(stored.len(), 1, "one bucket per hour");
    assert!(stored[0].1 > *rev, "a higher rev replaced the hour");
    assert_eq!(stored[0].2["slices"][0]["tokens"]["saved"], 800);

    // The workspace turns the rule off: nothing is sent, nothing stays buffered.
    fake.set_metrics_sharing(Some(SharingStateV2 {
        state: SharingValue::Off,
        plan_default: PlanDefault::On,
        policy: Some(SharingPolicyValueV2 {
            value: false,
            level: PolicyLevel::Workspace,
        }),
        confirmed_at: None,
        since: None,
    }));
    std::fs::write(&ledger, line(500) + &line(300) + &line(100)).unwrap();
    let before = hours();
    let off = sync_released();
    assert!(off.status.success(), "{off:?}");
    assert!(
        text(&off.stdout).contains("Instance metrics not sent: off (policy, set by Workspace)"),
        "{off:?}"
    );
    assert_eq!(hours(), before, "policy off sends nothing");
    assert_eq!(
        fake.metrics_hours()[0].2["slices"][0]["tokens"]["saved"],
        800
    );
    let buffer = machine.home.path().join("data/cloud/metrics-v2/buffer");
    assert!(
        !buffer.exists() || std::fs::read_dir(&buffer).unwrap().next().is_none(),
        "the buffer is dropped"
    );
}

/// Requests to `/v1/metrics` so far. Connect itself asks the workspace for
/// the sharing state and confirms the unset default (MR !569); a later
/// command is checked against the count after connect.
fn metrics_requests(fake: &FakeCloud) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.path.starts_with("/v1/metrics"))
        .count()
}

/// `cloud metrics confirm` is a person's act: never from a pipe or an agent.
#[test]
fn engine_metrics_confirmation_needs_a_terminal() {
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let after_connect = metrics_requests(&fake);
    let home = machine.home.path();
    let confirm = Command::new(env!("CARGO_BIN_EXE_lean-ctx"))
        .current_dir(home)
        .env("LEAN_CTX_CLOUD_PREVIEW", "1")
        .env("HOME", home)
        .env("LEAN_CTX_PROJECT_ROOT", home)
        .env("LEAN_CTX_DATA_DIR", home.join("data"))
        .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
        .env("LEAN_CTX_STATE_DIR", home.join("state"))
        .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
        .env("LEAN_CTX_HOOK_CHILD", "1")
        .env("LEAN_CTX_CLOUD_ENGINE_METRICS", "fake-wire")
        .args(["cloud", "metrics", "confirm"])
        .output()
        .unwrap();
    assert!(!confirm.status.success(), "{confirm:?}");
    assert!(
        text(&confirm.stderr).contains("confirmed by a person in a terminal"),
        "{confirm:?}"
    );
    let preview = machine.run(&["metrics", "preview"]);
    assert!(preview.status.success(), "{preview:?}");
    let out = text(&preview.stdout);
    assert!(out.contains("Instance metrics."), "{out}");
    assert!(out.contains("/privacy/instance-metrics"), "{out}");
    assert_eq!(
        metrics_requests(&fake),
        after_connect,
        "preview and confirm send nothing"
    );
}

/// The preview for a sample hour, on an isolated engine against the fake
/// Cloud (scratch HOME): prints what would be sent, sends nothing.
#[test]
fn engine_metrics_preview_shows_a_sample_hour_and_sends_nothing() {
    use lean_ctx_cloud::vault::{VaultMap, VaultRecord};
    use sha2::Digest as _;
    const VAULT: &str = "3f9a1c7e5b2d4a6f8e0c1b3d5f7a9c2e";
    let fake = FakeCloud::start();
    let machine = Machine::new();
    assert!(machine.connect(&fake).status.success());
    let after_connect = metrics_requests(&fake);
    let project = machine.home.path().join("payments");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let canonical = lean_ctx::core::pathutil::safe_canonicalize(&project).unwrap();
    let mut map = VaultMap::default();
    map.vaults.insert(
        "stable".into(),
        VaultRecord {
            vault_id: VAULT.into(),
            ns: "acme".into(),
            name: "payments".into(),
            sealed: false,
            roots: vec![canonical.to_string_lossy().into_owned()],
        },
    );
    map.save(machine.store().data_dir()).unwrap();
    let digest = sha2::Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hash: String = hex::encode(digest)[..16].into();
    // A sample hour: the last complete one.
    let hour = lean_ctx_time::UtcDateTime::now() - lean_ctx_time::Duration::hours(1);
    let at = |minute: i64| {
        let start = hour - lean_ctx_time::Duration::minutes(i64::from(hour.minute()));
        (start + lean_ctx_time::Duration::minutes(minute)).to_rfc3339()
    };
    let data = machine.home.path().join("data");
    std::fs::create_dir_all(data.join("savings")).unwrap();
    let ledger: String = [
        serde_json::json!({"ts": at(5), "tool": "ctx_read", "baseline_tokens": 12000, "actual_tokens": 2400, "saved_tokens": 9600, "repo_hash": hash, "evidence_class": "measured"}),
        serde_json::json!({"ts": at(20), "tool": "ctx_shell", "baseline_tokens": 3000, "actual_tokens": 900, "saved_tokens": 2100, "repo_hash": hash, "confidence": 0.8}),
        serde_json::json!({"ts": at(40), "tool": "ctx_search", "baseline_tokens": 5000, "actual_tokens": 1500, "saved_tokens": 3500, "repo_hash": hash, "evidence_class": "measured"}),
    ]
    .iter()
    .map(|l| l.to_string() + "\n")
    .collect();
    std::fs::write(data.join("savings/ledger.jsonl"), ledger).unwrap();
    let metering: String = [
        ("ctx_read", 12000, 2400, 9600, 5),
        ("ctx_read", 800, 800, 0, 9),
        ("ctx_shell", 3000, 900, 2100, 20),
        ("ctx_search", 5000, 1500, 3500, 40),
        ("ctx_tree", 300, 300, 0, 41),
    ]
    .iter()
    .map(|(tool, input, output, saved, minute)| {
        let ts = lean_ctx_time::OffsetDateTime::parse_from_rfc3339(&at(*minute))
            .unwrap()
            .to_utc()
            .to_rfc3339_opts(lean_ctx_time::SecondsFormat::Secs, true);
        serde_json::json!({"timestamp": ts, "tool_name": tool, "input_tokens": input,
            "output_tokens": output, "savings_tokens": saved, "project": hash})
        .to_string()
            + "\n"
    })
    .collect();
    std::fs::write(data.join("metering.jsonl"), metering).unwrap();
    let preview = |json: bool| {
        let home = machine.home.path();
        let mut args = vec!["cloud", "metrics", "preview"];
        if json {
            args.push("--json");
        }
        Command::new(env!("CARGO_BIN_EXE_lean-ctx"))
            .current_dir(home)
            .env("LEAN_CTX_CLOUD_PREVIEW", "1")
            .env("HOME", home)
            .env("LEAN_CTX_PROJECT_ROOT", home)
            .env("LEAN_CTX_DATA_DIR", home.join("data"))
            .env("LEAN_CTX_CONFIG_DIR", home.join("config"))
            .env("LEAN_CTX_STATE_DIR", home.join("state"))
            .env("LEAN_CTX_CACHE_DIR", home.join("cache"))
            .env("LEAN_CTX_HOOK_CHILD", "1")
            .args(&args)
            .output()
            .unwrap()
    };
    let human = preview(false);
    assert!(human.status.success(), "{human:?}");
    let out = text(&human.stdout);
    eprintln!("PREVIEW-BEGIN\n{out}PREVIEW-END");
    assert!(out.contains(VAULT), "{out}");
    assert!(out.contains("\"saved\": 15200"), "{out}");
    for leaked in [canonical.to_string_lossy().as_ref(), hash.as_str()] {
        assert!(!out.contains(leaked), "{leaked} in the preview: {out}");
    }
    // `--json` is the next batch: nothing while not released on this Cloud
    // and nothing sent either way.
    let json = preview(true);
    assert!(json.status.success(), "{json:?}");
    let body: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(body["schema"], "leanctx.cloud.instance-metrics/v2");
    assert_eq!(
        metrics_requests(&fake),
        after_connect,
        "the preview sends nothing"
    );
}

/// `config set cloud.enabled false` stops local recording at once (the
/// `cloud.` prefix check in the setter, K2 review 3 NEW-2), and `[cloud]` is
/// the section the engine writes.
#[test]
fn config_set_cloud_enabled_false_stops_recording_at_once() {
    let machine = Machine::new();
    let data = machine.home.path().join("data/cloud");
    std::fs::create_dir_all(data.join("metrics-v2")).unwrap();
    std::fs::write(data.join("metrics-v2/secret-hits.on"), b"on\n").unwrap();
    std::fs::write(data.join("receipts.enabled"), b"1").unwrap();

    let out = machine.run_in(
        machine.home.path(),
        &["config", "set", "cloud.enabled", "false", "--yes"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        !data.join("metrics-v2/secret-hits.on").exists(),
        "secret-hit recording stops at once"
    );
    assert!(
        !data.join("receipts.enabled").exists(),
        "receipt recording stops at once"
    );
    // E2E 27.10. E1: a `[cloud]` key set by `config set` is written there.
    let out = machine.run_in(
        machine.home.path(),
        &[
            "config",
            "set",
            "cloud.url",
            "https://cloud.example.com",
            "--yes",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let written = std::fs::read_to_string(machine.home.path().join("config/config.toml")).unwrap();
    assert!(written.contains("[cloud]"), "{written}");
    assert!(written.contains("https://cloud.example.com"), "{written}");
    assert!(!written.contains("atlas"), "{written}");
}
