// SPDX-License-Identifier: Apache-2.0
use rmcp::ErrorData;
use rmcp::model::Tool;
use serde_json::{Map, Value, json};

use crate::server::tool_trait::{
    McpTool, ToolContext, ToolOutput, UpstreamFailure, get_int, get_str, upstream_error,
};
use lean_ctx::core::context_admission::origin::{InputKind, InputOrigin};
use lean_ctx::core::protocol::append_savings;
use lean_ctx::core::tokens::count_tokens;
use lean_ctx::core::web::{self, ReadMode, ReadOptions};
use lean_ctx::tool_defs::tool_def;

/// `ctx_url_read` — fetch a web page, PDF, or YouTube video and return
/// compressed, citation-backed context (HTML/PDF→text, transcript flattening,
/// extractive research-compression modes).
pub struct CtxUrlReadTool;

impl McpTool for CtxUrlReadTool {
    fn name(&self) -> &'static str {
        "ctx_url_read"
    }

    fn tool_def(&self) -> Tool {
        tool_def(
            "ctx_url_read",
            "Fetch URL: pages→Markdown; PDF→text; YouTube→transcript; mode=auto best per type.\n\
             mode=facts|quotes for research (claims+confidence). query='topic' focuses extraction.\n\
             GitHub blob/raw URLs auto-resolve to raw file. SSRF-guarded (no private IPs).\n\
             max_tokens=6000; timeout_secs=20 (max 60).\n",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "http(s) URL (page, PDF, YouTube)" },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "markdown", "text", "links", "facts", "quotes", "transcript"],
                        "description": "auto|markdown|text|links|facts|quotes|transcript"
                    },
                    "query": { "type": "string", "description": "Focus query (boosts facts/quotes)" },
                    "max_tokens": { "type": "integer", "description": "Token budget" },
                    "max_items": { "type": "integer", "description": "Max items for facts/quotes" },
                    "timeout_secs": { "type": "integer", "description": "Timeout seconds" }
                },
                "required": ["url"]
            }),
        )
    }

    fn handle(
        &self,
        args: &Map<String, Value>,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ErrorData> {
        let url = get_str(args, "url")
            .ok_or_else(|| ErrorData::invalid_params("url is required", None))?;

        let mode = match get_str(args, "mode") {
            Some(m) => ReadMode::parse(&m).ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("invalid mode '{m}' (use: auto, markdown, text, links, facts, quotes, transcript)"),
                    None,
                )
            })?,
            None => ReadMode::Auto,
        };

        let query = get_str(args, "query");
        let max_tokens = get_int(args, "max_tokens")
            .map_or(web::DEFAULT_MAX_TOKENS, |n| n.clamp(200, 50_000) as usize);
        let max_items =
            get_int(args, "max_items").map_or(web::DEFAULT_MAX_ITEMS, |n| n.clamp(1, 100) as usize);
        let timeout_secs = get_int(args, "timeout_secs")
            .map_or(web::fetch::DEFAULT_TIMEOUT_SECS, |n| n.clamp(1, 60) as u64);

        let opts = ReadOptions {
            url: &url,
            mode,
            query: query.as_deref(),
            max_tokens,
            max_items,
            timeout_secs,
        };

        // Admission runs twice, on purpose: on the extracted source text
        // BEFORE any mode distils it (`read_url_admitted`), and on the text
        // that is finally delivered, footer included (`admitted`).
        // An agent that retries a dead URL in a loop gets the answer without
        // another fetch once the same URL failed `breaker::THRESHOLD` times.
        if let Some(refusal) = breaker::open_for(&url, std::time::Instant::now()) {
            // Held back because the remote end kept failing: not a LeanCTX
            // fault and not a bad request, so telemetry counts it as network.
            return Err(upstream_error(
                format!("ctx_url_read failed: {refusal}"),
                UpstreamFailure::Network,
            ));
        }
        let result = tokio::task::block_in_place(|| read_noted(&opts));
        match &result {
            Ok(_) => breaker::record_success(&url),
            Err(error) => breaker::record_failure(&url, error, std::time::Instant::now()),
        }

        result.map_err(|e| fetch_error(format!("ctx_url_read failed: {e}"), &e))
    }
}

/// The protocol error for a failed read. A fetch failure (an error status
/// from the remote server, a dropped connection, a timeout) carries its
/// upstream category for telemetry; Ops saw one install file 13055 remote
/// `HTTP 4xx/5xx` answers in a day as `validation`. Every other refusal
/// (policy, admission, unsupported content) stays a plain `INVALID_PARAMS`.
/// The agent gets the same text either way.
fn fetch_error(message: String, error: &str) -> ErrorData {
    match breaker::upstream_failure(error) {
        Some(failure) => upstream_error(message, failure),
        None => ErrorData::invalid_params(message, None),
    }
}

/// Per-process failure breaker for `ctx_url_read` (one stdio server serves
/// one session). Ops saw one install send 3913 failing reads in a day: an
/// agent retrying a URL that answered 404. After [`THRESHOLD`] fetch
/// failures of the same URL within a window, the next calls in that window
/// are answered without a network request.
///
/// A client error (4xx other than 408 and 429) is taken as permanent and
/// holds for [`PERMANENT_WINDOW`]; a server error, 408, 429, a timeout or a
/// connection failure may clear soon and holds only for
/// [`TRANSIENT_WINDOW`]. Refusals that are not fetch failures (policy,
/// admission, an address the fetcher will not visit) are not counted. The
/// refusal text is a function of the URL's last error only (#498).
///
/// The window counts from the first failure, not the last: an agent that
/// keeps retrying gets at most [`THRESHOLD`] real fetches per window, by
/// design. In daemon or HTTP mode several sessions share the process, and
/// with it the breaker; a URL that fails for one session is down for the
/// others too, so that is wanted.
mod breaker {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use crate::server::tool_trait::UpstreamFailure;

    pub(super) const THRESHOLD: u32 = 3;
    pub(super) const PERMANENT_WINDOW: Duration = Duration::from_mins(10);
    pub(super) const TRANSIENT_WINDOW: Duration = Duration::from_secs(60);
    /// URLs remembered at once; the oldest entry goes when full.
    const CAPACITY: usize = 256;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Failure {
        Permanent,
        Transient,
    }

    impl Failure {
        fn window(self) -> Duration {
            match self {
                Self::Permanent => PERMANENT_WINDOW,
                Self::Transient => TRANSIENT_WINDOW,
            }
        }
    }

    struct Entry {
        failures: u32,
        first: Instant,
        last: Instant,
        kind: Failure,
        /// What the last failure was, without the URL: `HTTP 404`, `timeout`.
        reason: String,
    }

    #[derive(Default)]
    pub(super) struct Breaker {
        entries: HashMap<String, Entry>,
    }

    static BREAKER: LazyLock<Mutex<Breaker>> = LazyLock::new(Mutex::default);

    fn with<T>(f: impl FnOnce(&mut Breaker) -> T) -> T {
        f(&mut BREAKER.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) fn open_for(url: &str, now: Instant) -> Option<String> {
        with(|b| b.open_for(url, now))
    }

    pub(super) fn record_failure(url: &str, error: &str, now: Instant) {
        with(|b| b.record_failure(url, error, now));
    }

    pub(super) fn record_success(url: &str) {
        with(|b| b.record_success(url));
    }

    /// The reason [`classify`] gives a fetch that timed out.
    const TIMEOUT_REASON: &str = "timeout";

    /// The upstream telemetry category of a fetch failure, or `None` for an
    /// error that is not one: a timeout is `Timeout`, an error status or a
    /// failed connection is `Network`.
    pub(super) fn upstream_failure(error: &str) -> Option<UpstreamFailure> {
        let (_, reason) = classify(error)?;
        Some(if reason == TIMEOUT_REASON {
            UpstreamFailure::Timeout
        } else {
            UpstreamFailure::Network
        })
    }

    /// A fetch failure and its reason, or `None` for an error that is not
    /// one (policy, admission, unsupported content).
    pub(super) fn classify(error: &str) -> Option<(Failure, String)> {
        if let Some(rest) = error.strip_prefix("HTTP ") {
            let code: u16 = rest.get(..3)?.parse().ok()?;
            let kind = match code {
                408 | 429 | 500..=599 => Failure::Transient,
                400..=499 => Failure::Permanent,
                _ => return None,
            };
            return Some((kind, format!("HTTP {code}")));
        }
        if let Some(rest) = error.strip_prefix("request failed: ") {
            let lower = rest.to_ascii_lowercase();
            let reason = if lower.contains("timed out") || lower.contains("timeout") {
                TIMEOUT_REASON
            } else {
                "connection failed"
            };
            return Some((Failure::Transient, reason.to_owned()));
        }
        None
    }

    impl Breaker {
        /// A fetch that worked: the URL starts over from no failures.
        pub(super) fn record_success(&mut self, url: &str) {
            self.entries.remove(url);
        }

        pub(super) fn open_for(&mut self, url: &str, now: Instant) -> Option<String> {
            let entry = self.entries.get(url)?;
            if now.duration_since(entry.first) > entry.kind.window() {
                self.entries.remove(url);
                return None;
            }
            if entry.failures < THRESHOLD {
                return None;
            }
            Some(match entry.kind {
                Failure::Permanent => format!(
                    "this URL failed {THRESHOLD} times ({}); not fetched again. Do not retry it: \
                     use another source.",
                    entry.reason
                ),
                Failure::Transient => format!(
                    "this URL failed {THRESHOLD} times ({}); not fetched again for now. Try \
                     another source, or this URL again later.",
                    entry.reason
                ),
            })
        }

        pub(super) fn record_failure(&mut self, url: &str, error: &str, now: Instant) {
            let Some((kind, reason)) = classify(error) else {
                return;
            };
            if let Some(entry) = self.entries.get_mut(url) {
                if now.duration_since(entry.first) <= entry.kind.window() {
                    entry.failures += 1;
                    entry.last = now;
                    // A permanent answer outranks a transient one.
                    if kind == Failure::Permanent || entry.kind == Failure::Transient {
                        entry.kind = kind;
                        entry.reason = reason;
                    }
                    return;
                }
            }
            if self.entries.len() >= CAPACITY && !self.entries.contains_key(url) {
                let oldest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.last)
                    .map(|(k, _)| k.clone());
                if let Some(oldest) = oldest {
                    self.entries.remove(&oldest);
                }
            }
            self.entries.insert(
                url.to_owned(),
                Entry {
                    failures: 1,
                    first: now,
                    last: now,
                    kind,
                    reason,
                },
            );
        }

        #[cfg(test)]
        pub(super) fn len(&self) -> usize {
            self.entries.len()
        }
    }
}

/// Fetch and admit `opts.url`. The page's origin is noted on the call before
/// anything is fetched (review 22480 finding 5): a fetch error names the URL
/// and text the server sent (a content type, a status line), and the release
/// point fences an error only for a call whose ledger is not empty.
fn read_noted(opts: &ReadOptions<'_>) -> Result<ToolOutput, String> {
    let origin = web_origin(opts.url);
    lean_ctx::core::context_admission::capture::note_origin(
        &lean_ctx::core::context_admission::origin::SourceClass::External(origin.clone()),
    );
    web::read_url_admitted(opts, &|text: &str| admit_extracted_as(text, &origin)).and_then(admitted)
}

/// Admission of the extracted source text (page Markdown, PDF text,
/// transcript, rendered link list, title), applied by `core::web` before it
/// renders, ranks or summarizes anything (G01). A fetched body is a source
/// that is not a file: project policy on the text, then the gateway.
#[cfg(test)]
fn admit_extracted(text: &str) -> Result<String, String> {
    crate::tools::admitted_sources::admit_remote_text(text, "ctx_url_read")
        .map(|admission| admission.text)
}

/// The origin of a fetched page (pz21 §1.1, `web`): its URL without query
/// and fragment, content-free.
fn web_origin(url: &str) -> InputOrigin {
    InputOrigin::new(InputKind::Web, source_reference(url))
}

/// [`admit_extracted`] for a page of known origin: untrusted, fenced.
fn admit_extracted_as(text: &str, origin: &InputOrigin) -> Result<String, String> {
    crate::tools::admitted_sources::admit_remote_text_as(text, "ctx_url_read", origin)
        .map(|admission| admission.text)
}

/// What a receipt trace names as the source of a fetched text: scheme, host
/// and path. Query, fragment and user information can carry a credential no
/// detector knows, so they are never part of the reference.
fn source_reference(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let plain = &url[..end];
    let Some((scheme, rest)) = plain.split_once("://") else {
        return plain.to_owned();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let host = rest[..authority_end]
        .rsplit_once('@')
        .map_or(&rest[..authority_end], |(_, host)| host);
    format!("{scheme}://{host}{}", &rest[authority_end..])
}

/// The last check before a fetched text becomes a tool result: the text this
/// call delivers, citation footer included, is admitted once more, and only
/// the admitted text is counted, footed and returned. A text that is withheld
/// yields the content-free reason as the tool's error; it never becomes an
/// empty or partial success. A body `core::web` cannot extract as text (an
/// unsupported content type) is refused there, in every mode.
fn admitted(read: web::ReadResult) -> Result<ToolOutput, String> {
    let content = crate::tools::admitted_sources::admit_remote_text_as(
        &read.content,
        "ctx_url_read",
        &web_origin(&read.final_url),
    )?
    .text;
    lean_ctx::core::context_admission::capture::note_source_id(&source_reference(&read.final_url));
    let sent = count_tokens(&content);
    let saved = read.original_tokens.saturating_sub(sent);
    let text = append_savings(&content, read.original_tokens, sent);
    Ok(ToolOutput {
        text,
        original_tokens: read.original_tokens,
        saved_tokens: saved,
        mode: Some(read.mode.label().to_string()),
        path: Some(read.final_url),
        changed: false,
        shell_outcome: None,
        content_blocks: None,
    })
}

#[cfg(test)]
mod breaker_tests {
    use super::breaker::{
        Breaker, Failure, PERMANENT_WINDOW, THRESHOLD, TRANSIENT_WINDOW, classify, upstream_failure,
    };
    use crate::server::tool_trait::UpstreamFailure;
    use std::time::{Duration, Instant};

    const URL: &str = "https://example.com/missing";
    const NOT_FOUND: &str = "HTTP 404 from https://example.com/missing";

    #[test]
    fn classifies_fetch_failures_only() {
        assert_eq!(
            classify(NOT_FOUND),
            Some((Failure::Permanent, "HTTP 404".into()))
        );
        assert_eq!(
            classify("HTTP 410 from x"),
            Some((Failure::Permanent, "HTTP 410".into()))
        );
        assert_eq!(
            classify("HTTP 429 from x"),
            Some((Failure::Transient, "HTTP 429".into()))
        );
        assert_eq!(
            classify("HTTP 408 from x"),
            Some((Failure::Transient, "HTTP 408".into()))
        );
        assert_eq!(
            classify("HTTP 503 from x"),
            Some((Failure::Transient, "HTTP 503".into()))
        );
        assert_eq!(
            classify("request failed: io: timed out reading response"),
            Some((Failure::Transient, "timeout".into()))
        );
        assert_eq!(
            classify("request failed: dns failed"),
            Some((Failure::Transient, "connection failed".into()))
        );
        assert_eq!(classify("withheld by project policy"), None);
        assert_eq!(classify("unsupported content type image/png"), None);
    }

    /// Ops 10.12.: one install filed 13055 remote `HTTP 4xx` answers in a
    /// day as `validation`. A fetch failure is upstream; a refusal is not.
    #[test]
    fn fetch_failures_are_upstream_for_telemetry() {
        assert_eq!(upstream_failure(NOT_FOUND), Some(UpstreamFailure::Network));
        assert_eq!(
            upstream_failure("HTTP 503 from x"),
            Some(UpstreamFailure::Network)
        );
        assert_eq!(
            upstream_failure("request failed: io: Connection reset by peer"),
            Some(UpstreamFailure::Network)
        );
        assert_eq!(
            upstream_failure("request failed: timeout: global"),
            Some(UpstreamFailure::Timeout)
        );
        assert_eq!(upstream_failure("withheld by project policy"), None);
        assert_eq!(upstream_failure("unsupported content type image/png"), None);
    }

    #[test]
    fn opens_after_the_threshold_with_a_deterministic_text() {
        let mut breaker = Breaker::default();
        let t0 = Instant::now();
        for i in 0..THRESHOLD {
            assert_eq!(breaker.open_for(URL, t0), None, "open before failure {i}");
            breaker.record_failure(URL, NOT_FOUND, t0 + Duration::from_secs(u64::from(i)));
        }
        let first = breaker
            .open_for(URL, t0 + Duration::from_secs(5))
            .expect("open");
        let later = breaker
            .open_for(URL, t0 + Duration::from_secs(60))
            .expect("open");
        assert_eq!(first, later, "no counter or time in the text");
        assert!(
            first.contains("HTTP 404") && first.contains("Do not retry"),
            "{first}"
        );
        assert!(
            !first.contains("example.com"),
            "the URL is the caller's, not repeated: {first}"
        );
        // Another URL is not affected.
        assert_eq!(breaker.open_for("https://example.com/other", t0), None);
    }

    #[test]
    fn a_permanent_failure_holds_longer_than_a_transient_one() {
        let mut breaker = Breaker::default();
        let t0 = Instant::now();
        for _ in 0..THRESHOLD {
            breaker.record_failure(URL, NOT_FOUND, t0);
            breaker.record_failure("https://busy.example/", "HTTP 503 from x", t0);
        }
        let after_transient = t0 + TRANSIENT_WINDOW + Duration::from_secs(1);
        assert_eq!(
            breaker.open_for("https://busy.example/", after_transient),
            None
        );
        assert!(breaker.open_for(URL, after_transient).is_some());
        assert_eq!(
            breaker.open_for(URL, t0 + PERMANENT_WINDOW + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn failures_outside_the_window_start_over_and_others_do_not_count() {
        let mut breaker = Breaker::default();
        let t0 = Instant::now();
        breaker.record_failure(URL, "HTTP 500 from x", t0);
        breaker.record_failure(URL, "HTTP 500 from x", t0);
        let fresh = t0 + TRANSIENT_WINDOW + Duration::from_secs(1);
        breaker.record_failure(URL, "HTTP 500 from x", fresh);
        assert_eq!(
            breaker.open_for(URL, fresh),
            None,
            "only one failure in the new window"
        );
        for _ in 0..10 {
            breaker.record_failure("https://policy.example/", "withheld by project policy", t0);
        }
        assert_eq!(breaker.open_for("https://policy.example/", t0), None);
    }

    #[test]
    fn a_success_clears_the_failures() {
        let mut breaker = Breaker::default();
        let t0 = Instant::now();
        breaker.record_failure(URL, NOT_FOUND, t0);
        breaker.record_failure(URL, NOT_FOUND, t0);
        breaker.record_success(URL);
        for i in 0..THRESHOLD {
            assert_eq!(
                breaker.open_for(URL, t0),
                None,
                "open after {i} new failures"
            );
            breaker.record_failure(URL, NOT_FOUND, t0);
        }
        assert!(
            breaker.open_for(URL, t0).is_some(),
            "{THRESHOLD} new failures open it"
        );
        breaker.record_success(URL);
        assert_eq!(
            breaker.open_for(URL, t0),
            None,
            "a success closes an open breaker"
        );
    }

    #[test]
    fn memory_stays_bounded() {
        let mut breaker = Breaker::default();
        let t0 = Instant::now();
        for i in 0..1000u64 {
            breaker.record_failure(
                &format!("https://e.example/{i}"),
                NOT_FOUND,
                t0 + Duration::from_millis(i),
            );
        }
        assert!(breaker.len() <= 256);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review 22480 finding 5: the origin was noted only after extraction
    /// succeeded, so a fetch error was released raw.
    #[test]
    fn a_failed_fetch_is_noted_as_outside_input() {
        use lean_ctx::core::context_admission::capture::{ADMISSIONS, AdmissionCapture};
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let capture = AdmissionCapture::new();
        let opts = ReadOptions {
            url: "http://127.0.0.1:9/refused?token=secret",
            mode: ReadMode::Text,
            query: None,
            max_tokens: web::DEFAULT_MAX_TOKENS,
            max_items: web::DEFAULT_MAX_ITEMS,
            timeout_secs: 1,
        };
        let result = ADMISSIONS.sync_scope(Some(capture.clone()), || read_noted(&opts));
        assert!(result.is_err(), "a private address is refused");
        let ledger = capture.origin_ledger();
        assert!(!ledger.is_empty(), "the failed fetch left no origin");
        assert!(
            ledger
                .refs
                .iter()
                .all(|input| !format!("{input:?}").contains("secret")),
            "{:?}",
            ledger.refs
        );
    }

    const AWS_KEY: &str = concat!("AK", "IAIOSFODNN7EXAMPLE");

    fn fetched(content: &str) -> web::ReadResult {
        web::ReadResult {
            content: content.to_string(),
            mode: ReadMode::Markdown,
            original_tokens: 400,
            final_url: "https://docs.example/page".to_string(),
        }
    }

    /// G01: the old handler returned the fetched text as it came — a key on
    /// a page reached the model unless the release point caught it, and a
    /// page the project policy blocks was delivered. A clean page keeps its
    /// bytes.
    #[test]
    fn a_fetched_body_is_admitted_before_it_is_returned() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        {
            let _community = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
            let clean = "# Guide\n\nInstall the widget, then run it.\n\n[source](https://docs.example/page)";
            let Ok(output) = admitted(fetched(clean)) else {
                panic!("a clean page is delivered");
            };
            let sent = count_tokens(clean);
            assert_eq!(output.text, append_savings(clean, 400, sent));
            assert_eq!(output.path.as_deref(), Some("https://docs.example/page"));

            let keyed = format!("# Setup\n\nexport AWS_ACCESS_KEY_ID={AWS_KEY}\n");
            let Ok(output) = admitted(fetched(&keyed)) else {
                panic!("a page with a maskable value is delivered masked");
            };
            assert!(!output.text.contains(AWS_KEY), "{}", output.text);
            assert!(output.text.contains("# Setup"), "{}", output.text);
        }
        let policy = lean_ctx::core::policy::load(
            "name = \"ctx-url-read-test\"\nversion = \"1.0.0\"\ndescription = \"test\"\n\
             [filters]\nclassification = \"block\"\nblocked_labels = [\"CONFIDENTIAL\"]\n",
        )
        .unwrap();
        let _policy = lean_ctx::core::policy::runtime::TestPolicyOverride::set(Some(policy));
        let Err(reason) = admitted(fetched("CONFIDENTIAL\nroadmap-marker for the launch\n")) else {
            panic!("a blocked page must not be delivered");
        };
        assert!(reason.contains("withheld"), "{reason}");
        assert!(!reason.contains("roadmap-marker"), "{reason}");
        // The same decision is taken on the extracted text, before any mode
        // distils it (the hook `core::web::read_url_admitted` applies).
        let reason = admit_extracted("CONFIDENTIAL\nroadmap-marker for the launch\n")
            .expect_err("blocked before distillation");
        assert!(!reason.contains("roadmap-marker"), "{reason}");
        assert_eq!(
            admit_extracted("plain extracted text\n").as_deref(),
            Ok("plain extracted text\n")
        );
    }
}
