// SPDX-License-Identifier: Apache-2.0
//! #1316: `ctx_read` with `raw: true` (or `mode: "raw"`) is the file's bytes
//! and nothing else. A consumer that compares it with the disk (the app's
//! code viewer) must not find a tip, a nudge, a footer or a warning in it.

use std::sync::atomic::Ordering;

use rmcp::model::CallToolResult;
use serde_json::{Value, json};

fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The flag the guarded path computes from the registered tool.
fn machine_readable(server: &crate::tools::LeanCtxServer, tool: &str, args: &Value) -> bool {
    server
        .registry
        .as_ref()
        .and_then(|registry| registry.get_arc(tool))
        .is_some_and(|tool| tool.produces_machine_readable(args.as_object()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_read_is_the_file_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let root = lean_ctx::core::pathutil::safe_canonicalize(dir.path()).unwrap();
    let path = root.join("README.md");
    let body = "# Title\n\nOne line of text.\n";
    std::fs::write(&path, body).unwrap();
    let root = root.to_string_lossy().into_owned();
    let path = path.to_string_lossy().into_owned();

    for args in [
        json!({"path": path, "raw": true}),
        json!({"path": path, "mode": "raw"}),
    ] {
        let server = crate::tools::LeanCtxServer::new_with_project_root(Some(&root));
        let byte_exact = machine_readable(&server, "ctx_read", &args);
        assert!(byte_exact, "{args}: a raw read is byte-exact");
        let result = super::dispatch_and_post_process(
            &server,
            "ctx_read",
            args.as_object(),
            false,
            lean_ctx::core::config::Config::load_arc(),
            byte_exact,
            None,
            // A warning the pipeline would otherwise append.
            Some("[THROTTLE] slow down".to_string()),
            "raw-read".to_string(),
            None,
        )
        .await
        .expect("a raw read is a tool result");
        assert_eq!(
            text(&result),
            body,
            "{args}: the bytes on disk, nothing else"
        );
        // The once-per-session rules tip stays for a later, decorated answer.
        assert!(!server.rules_stale_checked.load(Ordering::Relaxed));
        assert!(!server.rules_tip_shown.load(Ordering::Relaxed));
    }

    // A normal read keeps its decorations.
    let server = crate::tools::LeanCtxServer::new_with_project_root(Some(&root));
    assert!(!machine_readable(
        &server,
        "ctx_read",
        &json!({"path": path, "mode": "full"})
    ));
}

/// `mode=both` answers with one JSON object. Kernel context, a warning or a
/// hint behind it broke the client's parser.
#[tokio::test(flavor = "multi_thread")]
async fn a_both_rankings_answer_is_json_and_nothing_else() {
    let _data = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), "memory_profile = \"low\"\n").unwrap();
    });
    let _policy = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
    let dir = tempfile::tempdir().unwrap();
    let root = lean_ctx::core::pathutil::safe_canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("auth.rs"), "pub fn validate_token() {}\n").unwrap();
    let root = root.to_string_lossy().into_owned();
    let server = crate::tools::LeanCtxServer::new_with_project_root(Some(&root));
    let args = json!({"action": "semantic", "query": "validate_token", "mode": "both"});
    let result = super::dispatch_and_post_process(
        &server,
        "ctx_search",
        args.as_object(),
        false,
        lean_ctx::core::config::Config::load_arc(),
        machine_readable(&server, "ctx_search", &args),
        None,
        Some("[THROTTLE] slow down".to_string()),
        "both-rankings".to_string(),
        None,
    )
    .await
    .expect("both rankings are a tool result");
    let answer = text(&result);
    let doc: Value = serde_json::from_str(&answer).unwrap_or_else(|e| panic!("{e}: {answer}"));
    assert_eq!(doc["bm25"]["results"][0]["file"], "auth.rs");
}

/// rc7-13: a caller that never named itself (the app over `/v1/tools/call`)
/// parses the answer. The "run lean-ctx setup" tip is for agent hosts only;
/// in a `ctx_tree` listing it showed as a file in the Code tab.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_without_a_client_name_never_gets_the_setup_tip() {
    let _data = lean_ctx::core::data_dir::isolated_data_dir();
    let dir = tempfile::tempdir().unwrap();
    let root = lean_ctx::core::pathutil::safe_canonicalize(dir.path()).unwrap();
    let root = root.to_string_lossy().into_owned();
    let server = crate::tools::LeanCtxServer::new_with_project_root(Some(&root));
    assert!(server.client_name.read().await.is_empty());
    let args = json!({"path": root, "depth": 1});
    let result = super::dispatch_and_post_process(
        &server,
        "ctx_tree",
        args.as_object(),
        false,
        lean_ctx::core::config::Config::load_arc(),
        false,
        None,
        None,
        "tree-no-client".to_string(),
        None,
    )
    .await
    .expect("a tree listing is a tool result");
    assert!(
        !text(&result).contains("--- tip:"),
        "no setup tip for an unnamed caller: {}",
        text(&result)
    );
    // Both slots stay for an agent host that names itself later.
    assert!(!server.rules_stale_checked.load(Ordering::Relaxed));
    assert!(!server.rules_tip_shown.load(Ordering::Relaxed));
}
