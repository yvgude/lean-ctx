// SPDX-License-Identifier: Apache-2.0
use std::time::Instant;

use crate::prose_patterns::{SeenParagraphs, compress_prose_patterns, elide_seen_instructions};
use axum::http::HeaderValue;
use serde_json::Value;

use crate::{
    compress::gate,
    dedup::dedup_tool_outputs,
    determinism_guard,
    live_zone::{compress_live_only, detect_live_zone},
    pre_optimize::classify_task,
};
use lean_ctx::core::{
    adaptive_policy::select_policy,
    config::PipelineConfig,
    tokens::{COUNTING_FAMILY, count_tokens_for},
};
use lean_ctx_ext::core::knowledge_router::ContextAdvice;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageReport {
    pub name: &'static str,
    pub tokens_saved: u64,
    pub duration_us: u64,
    pub skipped: bool,
    ran: bool,
}

#[derive(Debug, Clone)]
pub struct PipelineReport {
    pub stages_run: Vec<StageReport>,
    pub total_tokens_before: u64,
    pub total_tokens_after: u64,
    pub total_savings_pct: f32,
}

impl PipelineReport {
    /// Tokens the in-request tool-output dedup stage saved (0 when reverted).
    pub(crate) fn dedup_tokens_saved(&self) -> usize {
        self.stages_run
            .iter()
            .find(|stage| stage.name == "dedup")
            .map_or(0, |stage| {
                usize::try_from(stage.tokens_saved).unwrap_or(usize::MAX)
            })
    }

    pub(crate) fn apply_response_headers(&self, headers: &mut axum::http::HeaderMap) {
        insert_header(
            headers,
            "x-leanctx-pipeline-stages",
            &self.headline_stage_names(),
        );
        insert_header(
            headers,
            "x-leanctx-total-savings",
            &format!("{:.0}%", self.total_savings_pct),
        );

        if let Some(fastest) = self.fastest_stage() {
            insert_header(
                headers,
                "x-leanctx-fastest-stage",
                &format!("{} ({}us)", fastest.name, fastest.duration_us),
            );
        }
    }

    fn headline_stage_names(&self) -> String {
        ["live_zone", "dedup", "prose"]
            .into_iter()
            .filter(|name| {
                self.stages_run
                    .iter()
                    .any(|stage| stage.name == *name && stage.ran)
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    fn fastest_stage(&self) -> Option<&StageReport> {
        self.stages_run
            .iter()
            .filter(|stage| stage.ran && !stage.skipped)
            .min_by_key(|stage| stage.duration_us)
    }
}

pub struct CompressionPipeline;

impl CompressionPipeline {
    pub fn run(messages: &mut Vec<Value>, config: &PipelineConfig) -> PipelineReport {
        Self::run_with_context_advice(messages, config, None)
    }

    /// Runs the normal pipeline while preserving message content identified by
    /// KnowledgeRouter as source-reference context.
    pub fn run_with_context_advice(
        messages: &mut Vec<Value>,
        config: &PipelineConfig,
        context_advice: Option<&ContextAdvice>,
    ) -> PipelineReport {
        let original_messages = messages.clone();
        let total_tokens_before = messages_tokens(messages);
        let mut stages_run = Vec::with_capacity(7);

        let started = Instant::now();
        let live_zone = detect_live_zone(messages);
        let mut live_messages = messages.split_off(live_zone.boundary_turn);
        stages_run.push(stage_report("live_zone", true, 0, started));

        let task_class = task_class(&live_messages);
        let policy_started = Instant::now();
        let policy = select_policy(task_class);
        stages_run.push(stage_report("adaptive_policy", true, 0, policy_started));

        let tool_started = Instant::now();
        let tool_saved = if config.enable_prose {
            let before = messages_tokens(&live_messages);
            let _ = compress_live_only(&mut live_messages, COUNTING_FAMILY, policy);
            before.saturating_sub(messages_tokens(&live_messages))
        } else {
            0
        };
        stages_run.push(stage_report(
            "tool_results",
            config.enable_prose,
            tool_saved,
            tool_started,
        ));

        // After the stage that may cut any text: a marker names an earlier
        // paragraph, which must leave exactly as it was read here.
        let prose_started = Instant::now();
        let prose_saved = if config.enable_prose {
            let before = messages_tokens(&live_messages);
            compress_live_prose(&mut live_messages, context_advice);
            before.saturating_sub(messages_tokens(&live_messages))
        } else {
            0
        };
        stages_run.push(stage_report(
            "prose",
            config.enable_prose,
            prose_saved,
            prose_started,
        ));

        // Dedup runs after every stage that rewrites tool output: its references
        // and line deltas describe the earlier result exactly as it is sent, so
        // nothing may change that result afterwards (#1980).
        let dedup_started = Instant::now();
        let dedup_saved = if config.enable_dedup {
            let before = messages_tokens(&live_messages);
            let _ = dedup_tool_outputs(&mut live_messages);
            before.saturating_sub(messages_tokens(&live_messages))
        } else {
            0
        };
        stages_run.push(stage_report(
            "dedup",
            config.enable_dedup,
            dedup_saved,
            dedup_started,
        ));

        // No reasoning-budget stage: how hard a model reasons is set by the host
        // or by the operator's constant `proxy.effort`, never derived from the
        // prompt. The retired `pipeline.enable_effort` key is ignored.

        messages.append(&mut live_messages);

        let determinism_started = Instant::now();
        // #1545: this proof used to be bound to `_proof` and dropped — a
        // live-zone disagreement with the forwarder's guard then shipped a
        // mutated body over the wire unchecked (observed as upstream 400s and
        // silent cache busts). Fail closed like the forwarder: an unstable
        // proof reverts every compression stage below.
        let proof = determinism_guard::verify_determinism(&original_messages, messages);
        let determinism_unstable = !proof.is_stable;
        if determinism_unstable {
            tracing::warn!("lean-ctx pipeline determinism violation: reverting compression stages");
        }
        stages_run.push(stage_report(
            "determinism_guard",
            true,
            0,
            determinism_started,
        ));

        // #1789: a stage that emptied a turn must revert, however good its
        // savings look. Checked alongside the determinism proof because neither
        // that proof nor the savings floor below can observe this failure mode.
        let content_destroyed = destroys_content(&original_messages, messages);
        if content_destroyed {
            tracing::warn!(
                "lean-ctx pipeline: compression emptied a message that had content; \
                 reverting compression stages"
            );
        }

        let mut total_tokens_after = messages_tokens(messages);
        let mut total_savings_pct = savings_pct(total_tokens_before, total_tokens_after);
        let should_revert = determinism_unstable
            || content_destroyed
            || (total_tokens_before > 0 && total_savings_pct < config.min_savings_pct);
        if should_revert {
            *messages = original_messages;
            total_tokens_after = total_tokens_before;
            total_savings_pct = 0.0;
            for stage in &mut stages_run {
                if matches!(stage.name, "dedup" | "prose" | "tool_results") {
                    stage.tokens_saved = 0;
                    stage.skipped = true;
                }
            }
        }

        PipelineReport {
            stages_run,
            total_tokens_before,
            total_tokens_after,
            total_savings_pct,
        }
    }
}

fn stage_report(name: &'static str, ran: bool, tokens_saved: u64, started: Instant) -> StageReport {
    StageReport {
        name,
        tokens_saved,
        duration_us: duration_us(started),
        skipped: !ran || tokens_saved == 0,
        ran,
    }
}

fn duration_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn messages_tokens(messages: &[Value]) -> u64 {
    messages
        .iter()
        .filter_map(|message| serde_json::to_string(message).ok())
        .map(|message| count_tokens_for(&message, COUNTING_FAMILY) as u64)
        .sum()
}

fn savings_pct(before: u64, after: u64) -> f32 {
    if before == 0 {
        0.0
    } else {
        (before.saturating_sub(after) as f32 / before as f32) * 100.0
    }
}

fn task_class(messages: &[Value]) -> &'static str {
    let text = messages.iter().rev().find_map(|message| {
        (message.get("role").and_then(Value::as_str) == Some("user"))
            .then(|| message.get("content").and_then(Value::as_str))
            .flatten()
    });
    classify_task(text)
}

fn compress_live_prose(messages: &mut [Value], context_advice: Option<&ContextAdvice>) {
    let mut seen_instructions = SeenParagraphs::default();
    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("tool") {
            continue;
        }

        if context_advice.is_some_and(|advice| {
            serde_json::to_string(message)
                .map(|serialized| advice.protects(&serialized))
                .unwrap_or(false)
        }) {
            continue;
        }

        let Some(content) = message.get_mut("content") else {
            continue;
        };

        // Both steps replace a paragraph by a marker that names an identical
        // earlier one: they are one change of the block and pass the shared
        // gate once. Under protection the block changes only with a recovery
        // copy bound to its lineage; a turn the host wrote has none and stays
        // whole.
        match content {
            Value::String(text) => gate::rewrite(text, |text| elide_repeats(text, None)),
            Value::Array(blocks) => {
                for block in blocks {
                    let Some(block) = block.as_object_mut() else {
                        continue;
                    };
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(Value::String(text)) = block.get_mut("text") {
                            gate::rewrite(text, |text| {
                                elide_repeats(text, Some(&mut seen_instructions));
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Replace repeated paragraphs of one conversation turn by markers, if that
/// saves tokens.
///
/// This is the only squeeze a turn receives in the prose stage. The section
/// filter of `prose_compress` is not used here: it drops sections and
/// normalizes whitespace without a marker, and a turn is often a single
/// section, so it could even empty the message (#1789).
fn elide_repeats(text: &mut String, seen_instructions: Option<&mut SeenParagraphs>) {
    let across_turns = seen_instructions.map(|seen| elide_seen_instructions(text, seen));
    let (current, mut removed) = across_turns.as_ref().map_or((text.as_str(), 0), |result| {
        (result.compressed.as_str(), result.units_removed)
    });
    let result = compress_prose_patterns(current);
    removed += result.units_removed;
    if removed > 0
        && count_tokens_for(&result.compressed, COUNTING_FAMILY)
            < count_tokens_for(text, COUNTING_FAMILY)
    {
        *text = result.compressed;
    }
}

/// All text a message carries, across both wire shapes: a plain string
/// (`content: "…"`, OpenAI) and a block array (`content: [{type:"text",…}]`,
/// Anthropic).
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// True when compression emptied a message that arrived with text (#1789).
///
/// This is a *content* invariant, deliberately separate from the determinism
/// guard's *cache-prefix* invariant: emptying every live turn leaves the frozen
/// prefix byte-identical, so the determinism proof stays stable while the
/// request loses everything the model was supposed to read. Savings-based
/// reverting cannot catch it either — deleting all content scores as a perfect
/// ~100% saving and sails past `min_savings_pct`.
fn destroys_content(before: &[Value], after: &[Value]) -> bool {
    before.len() == after.len()
        && before.iter().zip(after).any(|(before, after)| {
            !message_text(before).trim().is_empty() && message_text(after).trim().is_empty()
        })
}

fn insert_header(headers: &mut axum::http::HeaderMap, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        axum::http::header::HeaderName::try_from(name),
        HeaderValue::from_str(value),
    ) {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{CompressionPipeline, PipelineConfig, compress_live_prose};

    fn verbose_text() -> String {
        (0..200)
            .map(|index| {
                format!(
                    "This repeated operational detail is not needed for the current task {index}."
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn pipeline_runs_all_stages_in_order() {
        let mut messages = vec![json!({"role": "user", "content": verbose_text()})];

        // The prompt is never scored for a reasoning budget.
        let config = PipelineConfig::default();
        let report = CompressionPipeline::run(&mut messages, &config);

        assert_eq!(
            report
                .stages_run
                .iter()
                .map(|stage| stage.name)
                .collect::<Vec<_>>(),
            // `dedup` must follow `tool_results` (#1980): a delta against a
            // result that is compressed afterwards no longer reconstructs it.
            // `prose` follows it too: its markers name text as it is sent.
            vec![
                "live_zone",
                "adaptive_policy",
                "tool_results",
                "prose",
                "dedup",
                "determinism_guard",
            ]
        );
    }

    #[test]
    fn disabled_stage_is_skipped() {
        let mut messages = vec![json!({"role": "user", "content": verbose_text()})];
        let config = PipelineConfig {
            enable_dedup: false,
            min_savings_pct: 0.0,
            ..PipelineConfig::default()
        };

        let report = CompressionPipeline::run(&mut messages, &config);

        let dedup = report
            .stages_run
            .iter()
            .find(|stage| stage.name == "dedup")
            .expect("dedup stage report");
        assert!(dedup.skipped);
        assert!(!dedup.ran);
    }

    // #1545: the determinism proof is enforcement now, not telemetry — a
    // stage that rewrites content inside the client's cache_control'd prefix
    // is reverted, so the wire body keeps the prefix byte-identical.
    #[test]
    fn cache_controlled_prefix_survives_pipeline_byte_identical() {
        let repeated = verbose_text();
        let mut messages = vec![
            json!({"role": "user", "cache_control": {"type": "ephemeral"}, "content": &repeated}),
            json!({"role": "assistant", "content": &repeated}),
            json!({"role": "user", "content": "Try again"}),
        ];
        let before_prefix = messages[0].to_string();
        let config = PipelineConfig {
            min_savings_pct: 0.0,
            ..PipelineConfig::default()
        };

        let _ = CompressionPipeline::run(&mut messages, &config);

        assert_eq!(
            messages[0].to_string(),
            before_prefix,
            "cache_control'd prefix must never ship mutated"
        );
    }

    #[test]
    fn report_accumulates_savings() {
        let repeated = verbose_text();
        let mut messages = vec![
            json!({"role": "user", "content": "Fix the bug"}),
            json!({"role": "assistant", "content": &repeated}),
            json!({"role": "user", "content": "Try again"}),
            json!({"role": "assistant", "content": &repeated}),
        ];
        let config = PipelineConfig {
            enable_prose: false,
            min_savings_pct: 0.0,
            ..PipelineConfig::default()
        };

        let report = CompressionPipeline::run(&mut messages, &config);

        assert!(
            report.total_savings_pct >= 0.0,
            "pipeline should not produce negative savings: {:.1}%",
            report.total_savings_pct
        );
        let stage_total: u64 = report
            .stages_run
            .iter()
            .map(|stage| stage.tokens_saved)
            .sum();
        assert_eq!(
            report.total_tokens_before - report.total_tokens_after,
            stage_total
        );
    }

    #[test]
    fn empty_messages_are_safe() {
        let mut messages = Vec::new();

        let report = CompressionPipeline::run(&mut messages, &PipelineConfig::default());

        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(report.total_tokens_before, 0);
        assert_eq!(report.total_tokens_after, 0);
    }

    /// #1789: the proxy emptied every non-system turn on provider routes.
    ///
    /// The prose stage ran `ProseCompressor` with a task hint, which selects
    /// `CompressionStrategy::Aggressive`. That strategy drops any paragraph
    /// without a hardcoded English technical keyword — and a chat turn *is* a
    /// single paragraph, so dropping it deletes the whole message. The system
    /// turn survived only because it sits in the frozen prefix.
    #[test]
    fn conversation_turns_never_lose_their_content() {
        let mut messages = vec![
            json!({"role": "system",    "content": "Tu es un assistant francais."}),
            json!({"role": "user",      "content": "Bonjour, quelle est la capitale de la France ?"}),
            json!({"role": "assistant", "content": "La capitale de la France est Paris."}),
            json!({"role": "user",      "content": "Et combien d habitants environ ?"}),
        ];

        CompressionPipeline::run(&mut messages, &PipelineConfig::default());

        for message in &messages {
            let role = message["role"].as_str().unwrap_or_default();
            let content = message["content"].as_str().unwrap_or_default();
            assert!(
                !content.trim().is_empty(),
                "#1789: `{role}` turn was emptied by the compression pipeline; \
                 upstream would receive a conversation the model cannot see"
            );
        }
    }

    fn write_config(text: &str) {
        let config = lean_ctx::core::paths::config_dir_read_only().expect("config directory");
        std::fs::create_dir_all(&config).expect("config directory");
        std::fs::write(config.join("config.toml"), text).expect("gateway config");
    }

    /// The prose stage replaces an exactly repeated paragraph by a visible
    /// marker and keeps every other byte of a user or assistant turn, in both
    /// wire shapes.
    #[test]
    fn prose_stage_keeps_every_byte_outside_a_marked_repetition() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let _community = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
        let repeated = "The worker reads config.toml v1.2.3 from https://a.com/x?y=1 and \
             writes src/main.rs.  Voilà, p. ex. at 10.30 a.m.! "
            .repeat(4);
        let error = "Error: write failed at src/io.rs:42. The worker attempted every available \
             fallback and recorded extensive retry diagnostics for each failed filesystem \
             operation. Port 80 was busy. Port 81 was busy.";
        let head = format!("{repeated}\n\n{error}\n# A\n- x\n\n\n---\n<!-- keep. me -->\n\n");
        let source = format!("{head}{repeated}\n\n  tail.  \n");
        let mut messages = vec![
            json!({"role": "user", "content": source}),
            json!({"role": "assistant", "content": [{"type": "text", "text": source}]}),
        ];

        compress_live_prose(&mut messages, None);

        for sent in [
            messages[0]["content"].as_str().expect("text"),
            messages[1]["content"][0]["text"].as_str().expect("text"),
        ] {
            let rest = sent.strip_prefix(head.as_str()).expect("head is untouched");
            let marker = rest
                .strip_suffix("\n\n  tail.  \n")
                .expect("tail is untouched");
            assert!(
                marker.starts_with(concat!("[lean-ctx: ", "omitted ")),
                "{marker}"
            );
            assert!(marker.contains("The worker reads config.toml v1.2.3"));
            assert!(!marker.contains('\n'));
        }
    }

    /// [real registers and store] The prose stage (default on) replaces
    /// instruction paragraphs an earlier turn carried. Under protection
    /// a turn changes only with a recovery copy bound to its lineage: text
    /// the Engine delivered leaves shorter, with a stub that resolves to the
    /// exact original; a turn the host wrote stays whole. Developer mode
    /// replaces the repeated paragraph by its marker alone.
    #[test]
    fn prose_stage_changes_a_turn_under_protection_only_with_a_recovery_copy() {
        use crate::compress::{Reader, observing, resolve_recovery};
        use crate::request_project::in_project;
        use lean_ctx::core::archive::delivered;
        use lean_ctx::core::archive::presented::{PresentedBinding, record_presentation};

        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let _community = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
        let directory = tempfile::tempdir().expect("project");
        let root = directory.path().canonicalize().expect("canonical root");
        write_config(&format!(
            "[context_gateway]\nmode = \"governed\"\n\n[proxy]\nproject_root = '{}'\n",
            root.display()
        ));
        let rules = (0..12).fold(String::new(), |mut rules, index| {
            use std::fmt::Write as _;
            let _ = writeln!(
                rules,
                "Always run check number {index} before merging into the main branch."
            );
            rules
        });
        let delivered_text = format!("{rules}\nKeep the failure output.\n");
        in_project(&root, || {
            let binding = PresentedBinding::admitted_now(
                &root,
                "object://caller/rules",
                "source-one",
                "sha256:7d1a54127b222502f5b79b5fb0803061152a44f92b37e23c6527baf665d4da9a",
            )
            .expect("the policy identity of the project resolves");
            assert!(record_presentation(&binding));
            assert!(delivered::record_lineage(
                &delivered::digest(&delivered_text),
                &delivered::Lineage::of_presented(vec![binding])
            ));
        });
        let turns = || {
            vec![
                json!({"role": "user", "content": [{"type": "text", "text": rules}]}),
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": delivered_text}
                ]}),
            ]
        };
        let text_of = |messages: &[serde_json::Value], index: usize| {
            messages[index]["content"][0]["text"]
                .as_str()
                .expect("text block")
                .to_owned()
        };

        let mut messages = turns();
        let ((), kept) = observing(Reader::Model, || {
            compress_live_prose(&mut messages, None);
        });
        assert_eq!(text_of(&messages, 0), rules, "the host's turn stays whole");
        let sent = text_of(&messages, 1);
        assert!(sent.len() < delivered_text.len());
        assert!(
            sent.starts_with(concat!("[lean-ctx: ", "omitted ")),
            "{sent}"
        );
        assert!(!sent.contains("Always run check number 1 "), "{sent}");
        assert!(sent.contains("Keep the failure output."), "{sent}");
        let stub = sent.rsplit('\n').next().unwrap_or_default();
        assert!(stub.starts_with("[lean-ctx recovery: "), "{sent}");
        let id = stub
            .split("ctx_expand(id=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("an id");
        assert_eq!(resolve_recovery(id), Some(Ok(delivered_text.clone())));
        assert!(
            kept.counts()
                .keys()
                .all(|code| *code == "recovery.unknown_lineage"),
            "nothing but the host's own turn can be counted: {:?}",
            kept.counts()
        );

        write_config("");
        let mut messages = turns();
        let ((), kept) = observing(Reader::Model, || {
            compress_live_prose(&mut messages, None);
        });
        let sent = text_of(&messages, 1);
        assert!(
            sent.starts_with(concat!("[lean-ctx: ", "omitted ")),
            "{sent}"
        );
        assert!(!sent.contains("Always run check number 1 "), "{sent}");
        assert!(sent.contains("Keep the failure output."), "{sent}");
        assert!(!sent.contains("[lean-ctx recovery: "));
        assert!(kept.is_empty());
    }
}
