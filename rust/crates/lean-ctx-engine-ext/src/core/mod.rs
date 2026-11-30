// SPDX-License-Identifier: Apache-2.0
//! The Engine's `core` modules (re-exported) and the moved modules above them.

pub use lean_ctx::core::*;

pub mod agent_runtime_env;
pub mod aggressiveness;
pub mod anchor;
pub mod app_presence;
pub mod artifact_index;
pub mod autonomy;
pub mod benchmark;
pub mod binary_identity;
pub mod bypass_hint;
pub mod ccp_session_bundle;
pub mod claim_extractor;
pub mod cli_cache;
pub mod cloud_models;
pub mod command_cwd;
pub mod command_vars;
pub mod community;
pub mod compact_directive;
pub mod compress_preview;
pub mod compression_safety;
pub mod context_bundle;
pub mod context_deficit;
pub mod context_gc;
pub mod context_handles;
pub mod context_lint;
pub mod context_packing;
pub mod context_policies;
pub mod context_prefetch;
pub mod context_proof_v2;
pub mod context_radar;
pub mod context_snapshot;
pub mod contextops;
pub mod crash_log;
pub mod crypto_provider;
#[cfg(feature = "tree-sitter")]
pub(crate) mod cyclomatic;
pub mod datadog_push;
pub mod decision_history;
pub mod decision_loop_runtime;
#[cfg(test)]
mod decision_loop_runtime_tests;
pub mod decisions;
pub mod dense_backend;
pub mod editor_signal;
pub mod efficacy;
pub mod git_cache;
pub mod git_signals;
pub mod git_util;
pub mod graph_analysis;
pub mod graph_coordinator;
pub mod graph_parity;
pub mod hotspots;
#[allow(unused_imports)]
pub mod ib;
pub mod ide_permissions;
pub mod import;
pub mod instruction_compiler;
/// Simulated end-to-end self-test of the decision loop; a test, not product evidence.
#[cfg(test)]
pub(crate) mod integration_proof;
pub mod knowledge_bootstrap;
pub mod knowledge_bridge;
pub mod knowledge_router;
pub mod llm_feedback;
pub mod logging;
pub mod loop_detection;
pub mod metering;
pub mod output_echo;
pub mod output_shapers;
pub mod pagerank;
pub mod path_locks;
#[cfg(feature = "pgvector")]
pub(crate) mod pgvector_store;
pub mod pop_pruning;
pub mod pre_edit;
pub mod preservation;
pub mod profile_suggest;
pub mod project_link;
pub mod prospective_memory;
/// Supervised execution channel for protected sessions (macOS refuses nested
/// Seatbelt profiles, so command children are started by the launcher's
/// wrapper, outside the MCP sandbox).
#[cfg(unix)]
pub mod protected_execution;
pub mod provenance;
pub mod provider_cache;
pub mod proxy_cache_attribution;
#[cfg(feature = "qdrant")]
pub(crate) mod qdrant_store;
pub mod quality;
pub mod relevance_gate;
pub mod repomap;
pub mod route_extractor;
pub mod rule_discovery;
pub mod sandbox;
#[cfg(target_os = "linux")]
pub(crate) mod sandbox_landlock;
pub(crate) mod sandbox_seatbelt;
pub mod scorecard;
pub mod security_posture;
pub mod semantic_cache;
pub mod session_diff;
pub mod session_readset;
pub mod setup_report;
pub mod shadow;
pub mod share;
pub mod shell_history;
pub mod skillify;
pub mod smells;
pub mod solution_auto_capture;
/// Backward-compatible re-export of the Solution Intelligence types that live in
/// `core::knowledge`. Kept on purpose for library users (#1923).
pub mod solution_types;
pub mod splade_retrieval;
pub mod storage_maintenance;
pub mod subagent_contract;
pub mod symbol_map;
pub mod system_info;
pub mod task_briefing;
pub mod task_receipt_migration;
pub mod trust;
pub mod unit_claims;
pub mod verification_observability;
pub mod workspace_args;
pub mod workspace_config;
