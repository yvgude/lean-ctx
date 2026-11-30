// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

use lean_ctx::core::context_package::PackageLayer;
use lean_ctx::core::context_package::content::CheckpointPackageContentV1;
use sha2::{Digest, Sha256};

const MAX_CHECKPOINT_INPUT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CHECKPOINT_PACKAGE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn cmd_pack_checkpoint_seal(args: &[String]) {
    let input = flag(args, "--checkpoint");
    let session = flag(args, "--session");
    let output = flag(args, "--output");
    let name = flag(args, "--name");
    let version = flag(args, "--version").unwrap_or_else(|| "1.0.0".into());
    let unsigned = args.iter().any(|arg| arg == "--unsigned");
    let (Some(output), Some(name)) = (output, name) else {
        fail(
            "Usage: lean-ctx pack checkpoint-seal (--checkpoint=<payload.json> | --session=<id>) --output=<file.ctxpkg> --name=<name> [--version=<v>] [--unsigned]",
        );
    };

    let (checkpoint, output) = match (input, session) {
        (Some(input), None) => {
            require_bounded_regular_file(
                Path::new(&input),
                MAX_CHECKPOINT_INPUT_BYTES,
                "checkpoint payload",
            );
            let raw = std::fs::read_to_string(&input)
                .unwrap_or_else(|error| fail(&format!("read checkpoint payload: {error}")));
            let checkpoint = serde_json::from_str(&raw)
                .unwrap_or_else(|error| fail(&format!("parse checkpoint payload: {error}")));
            (checkpoint, PathBuf::from(output))
        }
        (None, Some(id)) => checkpoint_from_session(&id, Path::new(&output)),
        _ => fail("exactly one of --checkpoint or --session is required"),
    };
    let (manifest, content) = lean_ctx::core::context_package::PackageBuilder::new(&name, &version)
        .description("Portable context checkpoint")
        .checkpoint(checkpoint)
        .build()
        .unwrap_or_else(|error| fail(&format!("build checkpoint package: {error}")));

    let signing_key = if unsigned {
        None
    } else {
        Some(
            lean_ctx::core::context_package::keys::load_or_create()
                .unwrap_or_else(|error| fail(&format!("signing key: {error}")))
                .0,
        )
    };
    let manifest = lean_ctx::core::context_package::registry::write_checkpoint_bundle(
        manifest,
        content,
        &output,
        signing_key.as_ref(),
    )
    .unwrap_or_else(|error| fail(&format!("seal checkpoint package: {error}")));
    print_document(
        serde_json::to_string(&serde_json::json!({
            "schema_version": "leanctx.ctxpkg-checkpoint-seal/v1",
            "path": output,
            "name": manifest.name,
            "version": manifest.version,
            "package_digest": format!("sha256:{}", manifest.integrity.sha256),
            "content_hash": format!("sha256:{}", manifest.integrity.content_hash),
            "signature_state": if manifest.signature.is_some() { "signed_valid" } else { "unsigned" },
        }))
        .expect("seal result serializes"),
    );
}

fn checkpoint_from_session(id: &str, output: &Path) -> (CheckpointPackageContentV1, PathBuf) {
    // Like full session export: no implicit redaction or runtime role escalation.
    if lean_ctx::core::roles::active_role_name() != "admin" {
        fail("canonical session checkpoint export requires role 'admin'");
    }
    let (checkpoint, root) =
        lean_ctx::core::session::SessionState::canonical_checkpoint_for_export(id)
            .unwrap_or_else(|error| fail(&error));
    let root = Path::new(&root);
    let candidate = if output.is_absolute() {
        output.to_path_buf()
    } else {
        root.join(output)
    };
    // The destination binding belongs to this unredacted export, not to the
    // general tool jail: a `no-jail` build or `path_jail = false` must not let
    // the package land outside the session's project root.
    let (output, _) = lean_ctx::core::io_boundary::jail_and_check_export_path(
        "pack.checkpoint-seal",
        &candidate,
        root,
    )
    .unwrap_or_else(|error| fail(&error));
    // The jail also admits lean-ctx's own data/state dirs and configured allow
    // paths; a session export belongs inside the session's project only.
    // Both sides go through the same canonicalizer, so Windows verbatim,
    // case and short-name spellings compare equal component by component.
    let canonical_root = lean_ctx::core::pathutil::canonicalize_secure(root)
        .unwrap_or_else(|_| fail("session project root is unavailable"));
    let inside = output
        .parent()
        .and_then(|parent| lean_ctx::core::pathutil::canonicalize_secure(parent).ok())
        .is_some_and(|parent| parent.starts_with(&canonical_root));
    if !inside {
        fail("canonical session checkpoint export must stay inside the session project root");
    }
    lean_ctx::core::pathjail::enforce_writable(&output).unwrap_or_else(|error| fail(&error));
    let (schema_version, checkpoint) = if let Some(checkpoint) = checkpoint.as_v2() {
        (
            lean_ctx::core::context_package::content::CHECKPOINT_PACKAGE_SCHEMA_V3,
            serde_json::to_value(checkpoint),
        )
    } else if let Some(checkpoint) = checkpoint.as_v3() {
        (
            lean_ctx::core::context_package::content::CHECKPOINT_PACKAGE_SCHEMA_V4,
            serde_json::to_value(checkpoint),
        )
    } else {
        fail("unsupported canonical checkpoint version")
    };
    (
        CheckpointPackageContentV1 {
            schema_version: schema_version.into(),
            checkpoint: checkpoint
                .unwrap_or_else(|error| fail(&format!("encode checkpoint: {error}"))),
            migration_provenance: None,
            non_portable_fields: Vec::new(),
        },
        output,
    )
}

pub(super) fn cmd_pack_checkpoint_inspect(args: &[String]) {
    let file = args
        .iter()
        .find(|arg| !arg.starts_with("--") && arg.as_str() != "checkpoint-inspect")
        .unwrap_or_else(|| fail("Usage: lean-ctx pack checkpoint-inspect <file.ctxpkg>"));
    require_bounded_regular_file(
        Path::new(file),
        MAX_CHECKPOINT_PACKAGE_BYTES,
        "checkpoint package",
    );
    let (manifest, checkpoint) =
        lean_ctx::core::context_package::registry::read_checkpoint_bundle(Path::new(file))
            .unwrap_or_else(|error| fail(&format!("inspect checkpoint package: {error}")));
    // `read_checkpoint_bundle` has verified the signature with this key.
    let signer = manifest
        .signature
        .as_ref()
        .map(|signature| signature.public_key.clone());
    let signature_state = if manifest.signature.is_some() {
        "signed_valid"
    } else {
        "unsigned"
    };
    print_released_document(
        serde_json::to_string(&serde_json::json!({
            "schema_version": "leanctx.ctxpkg-checkpoint-inspect/v1",
            "package": {
                "schema_version": manifest.schema_version,
                "kind": manifest.kind.as_str(),
                "layers": manifest.layers.iter().map(PackageLayer::as_str).collect::<Vec<_>>(),
                "name": manifest.name,
                "version": manifest.version,
                "package_digest": format!("sha256:{}", manifest.integrity.sha256),
                "content_hash": format!("sha256:{}", manifest.integrity.content_hash),
                "signature_state": signature_state,
                "signer_public_key": manifest.signature.as_ref().map(|signature| &signature.public_key),
            },
            "checkpoint": checkpoint,
        }))
        .expect("inspect result serializes"),
        signer.as_deref(),
    );
}

fn require_bounded_regular_file(path: &Path, max_bytes: u64, label: &str) {
    let metadata = std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| fail(&format!("stat {label}: {error}")));
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        fail(&format!(
            "{label} must be a bounded regular non-symlink file"
        ));
    }
}

pub(super) fn cmd_pack_snapshot_v1_inspect(args: &[String]) {
    use lean_ctx_ext::core::context_snapshot::types::{
        MAX_SNAPSHOT_LEDGER_ITEMS, MAX_SNAPSHOT_LINEAGE_ITEMS, MAX_SNAPSHOT_SESSION_LIST,
    };

    let file = args
        .iter()
        .find(|arg| !arg.starts_with("--") && arg.as_str() != "snapshot-v1-inspect")
        .unwrap_or_else(|| fail("Usage: lean-ctx pack snapshot-v1-inspect <file.json>"));
    let path = Path::new(file);
    let metadata = std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| fail(&format!("stat SnapshotV1: {error}")));
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 8 * 1024 * 1024
    {
        fail("SnapshotV1 must be a bounded regular non-symlink file");
    }
    let raw =
        std::fs::read(path).unwrap_or_else(|error| fail(&format!("read SnapshotV1: {error}")));
    let snapshot: lean_ctx_ext::core::context_snapshot::ContextSnapshotV1 =
        serde_json::from_slice(&raw)
            .unwrap_or_else(|error| fail(&format!("parse SnapshotV1: {error}")));
    if snapshot.schema_version != lean_ctx::core::contracts::CONTEXT_SNAPSHOT_V1_SCHEMA_VERSION
        || snapshot.lineage.items.len() > MAX_SNAPSHOT_LINEAGE_ITEMS
        || snapshot.ledger.items.len() > MAX_SNAPSHOT_LEDGER_ITEMS
        || snapshot.session.as_ref().is_some_and(|session| {
            session.decisions.len() > MAX_SNAPSHOT_SESSION_LIST
                || session.files_touched.len() > MAX_SNAPSHOT_SESSION_LIST
        })
    {
        fail("SnapshotV1 schema or bounds are invalid");
    }
    if !lean_ctx_ext::core::context_snapshot::verify_snapshot(&snapshot)
        .unwrap_or_else(|error| fail(&format!("verify SnapshotV1: {error}")))
    {
        fail("SnapshotV1 signature or canonical identity is invalid");
    }
    if snapshot.git.commit.as_ref().is_some_and(|commit| {
        !(7..=64).contains(&commit.len()) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) || snapshot.git.branch.as_ref().is_some_and(|branch| {
        branch.is_empty()
            || branch.len() > 255
            || branch.contains("..")
            || branch.starts_with('/')
            || branch.ends_with('/')
            || branch.chars().any(char::is_control)
    }) {
        fail("SnapshotV1 git anchor is invalid");
    }
    let mut hasher = Sha256::new();
    hasher.update(&raw);
    let artifact_digest = lean_ctx::core::agent_identity::hex_encode(&hasher.finalize());
    print_document(
        serde_json::to_string(&serde_json::json!({
            "schema_version": "leanctx.snapshot-v1-inspect/v1",
            "snapshot_id": snapshot.snapshot_id,
            "artifact_digest": format!("sha256:{artifact_digest}"),
            "signature_state": "signed_valid",
            "signer_public_key": snapshot.signature.as_ref().map(|signature| &signature.public_key),
        }))
        .expect("SnapshotV1 inspect result serializes"),
    );
}

/// Print a result document of this command. Seal results are identifiers,
/// digests and the output path; inspect results carry the checkpoint or
/// snapshot content of a package. All of them are released as documents —
/// valid JSON with a masked value in place and the notice on stderr, or
/// nothing on stdout when the document is withheld.
fn print_document(document: String) {
    print_released_document(document, None);
}

/// `signer`: the public key the package signature was verified with, when
/// the document names it (`CliToolRun::verified_signer_key`).
fn print_released_document(document: String, signer: Option<&str>) {
    let root = crate::cli::common::detect_project_root(&[]);
    match crate::cli::common::CliToolRun::new("ctx_pack", &root, None)
        .verified_signer_key(signer)
        .deliver_json(|| document)
    {
        Ok(document) => crate::cli::common::print_released(&document),
        Err(reason) => crate::cli::common::exit_withheld(&reason),
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    args.iter()
        .find_map(|arg| arg.strip_prefix(&prefix).map(str::to_string))
}

fn fail(message: &str) -> ! {
    eprintln!("ERROR: {message}");
    std::process::exit(1)
}
