// SPDX-License-Identifier: Apache-2.0
//! End-to-end tests for `ctx_patch` through the real read→guard→atomic-write
//! path (epic #1008). The pure line-model is tested in `apply.rs`; here we
//! verify on-disk behaviour, staleness rejection and batch atomicity.

use super::*;
use lean_ctx_ext::core::anchor::line_hash;
use std::io::Write;
use tempfile::NamedTempFile;

fn make_temp(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new().unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f
}

#[cfg(feature = "tree-sitter")]
/// A temp file with a real `.rs` suffix so the tree-sitter syntax gate engages
/// (the plain `make_temp` files have no recognized extension → gate skipped).
fn make_temp_rs(content: &str) -> NamedTempFile {
    let mut f = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f
}

fn params(path: &std::path::Path, ops: Vec<AnchorOp>) -> PatchParams {
    PatchParams {
        path: path.to_string_lossy().to_string(),
        ops,
        expected_blake3: None,
        backup: false,
        backup_path: None,
        evidence: false,
        diff_artifact: false,
        diff_max_lines: 200,
        allow_lossy_utf8: false,
        validate_syntax: true,
        reader: "agent-a".to_string(),
    }
}

#[test]
fn set_line_applies_and_invalidates() {
    let f = make_temp("fn main() {\n    let x = 1;\n}\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 2,
                hash: line_hash("    let x = 1;"),
                new_text: "    let x = 2;".to_string(),
            }],
        ),
        "",
    );
    // The default receipt is exactly one line; digests and the diff are opt-in.
    let name = f.path().file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(text, format!("patched {name}: 3 lines (+1 -1)"));
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "fn main() {\n    let x = 2;\n}\n"
    );
}

/// Owner 2026-10-29: the Claude Code mod draws the diff, the model does not
/// read it. With `diff_artifact` the receipt gains one short trailer naming a
/// content-addressed archive that holds the diff.
#[test]
fn diff_artifact_is_archived_and_named_by_a_short_trailer() {
    let _data = lean_ctx::core::data_dir::isolated_data_dir();
    let _community = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
    let f = make_temp("fn main() {\n    let x = 1;\n}\n");
    let mut p = params(
        f.path(),
        vec![AnchorOp::SetLine {
            line: 2,
            hash: line_hash("    let x = 1;"),
            new_text: "    let x = 2;".to_string(),
        }],
    );
    p.diff_artifact = true;
    let (text, _) = run_io(&p, "");
    let (summary, trailer) = text.split_once('\n').expect("summary and trailer");
    assert!(summary.starts_with("patched "), "{text}");
    let id = trailer
        .strip_prefix("[diff:")
        .and_then(|rest| rest.strip_suffix(']'))
        .expect("trailer shape");
    // The fixed shape bounds what the model reads: `[diff:` + 16 hex + `]`.
    assert!(
        id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit()),
        "{trailer}"
    );
    let diff = lean_ctx::core::archive::retrieve(id).expect("archived diff");
    assert!(diff.contains("+    let x = 2;"), "{diff}");
}

// BOM parity (GH #683 follow-up): `ctx_read` strips the UTF-8 BOM, so the
// anchor hash the model holds for line 1 of a BOM file is over the BOM-less
// text. The edit side must validate against the same view — and preserve the
// BOM on disk — or every line-1 edit of a BOM file conflicts forever.
#[test]
fn bom_file_line_one_edit_matches_read_side_hash_and_keeps_bom() {
    let f = make_temp("\u{feff}hello\nworld\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 1,
                // The hash the model was shown: over "hello", not "\u{feff}hello".
                hash: line_hash("hello"),
                new_text: "HELLO".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "expected success: {text}");
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "\u{feff}HELLO\nworld\n",
        "BOM must survive the edit"
    );
}

#[test]
fn stale_anchor_rejects_without_writing() {
    let original = "alpha\nbeta\ngamma\n";
    let f = make_temp(original);
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 2,
                hash: "dead".to_string(), // wrong
                new_text: "BETA".to_string(),
            }],
        ),
        "",
    );
    assert!(text.starts_with("CONFLICT:"), "expected conflict: {text}");
    assert!(text.contains("fresh anchors:"));
    assert!(
        text.contains(&format!("2:{}|beta", line_hash("beta"))),
        "fresh anchor for the drifted line must be returned: {text}"
    );
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        original,
        "a stale anchor must never write"
    );
}

#[test]
fn delete_line_via_empty_new_text() {
    let f = make_temp("keep1\ndrop\nkeep2\n");
    let (text, _) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 2,
                hash: line_hash("drop"),
                new_text: String::new(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "keep1\nkeep2\n");
}

#[test]
fn insert_after_top_prepends() {
    let f = make_temp("first\nsecond\n");
    let (text, _) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::InsertAfter {
                line: 0,
                hash: None,
                new_text: "// header".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "// header\nfirst\nsecond\n"
    );
}

#[test]
fn replace_lines_range() {
    let f = make_temp("a\nb\nc\nd\n");
    let (text, _) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::ReplaceLines {
                start_line: 2,
                start_hash: line_hash("b"),
                end_line: 3,
                end_hash: line_hash("c"),
                new_text: "X\nY".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "a\nX\nY\nd\n");
}

#[test]
fn batch_atomic_all_or_nothing_on_one_stale_anchor() {
    // Two edits: the first is valid, the second is stale. The whole batch must
    // abort with NO partial write (premium correctness over single-op tools).
    let original = "one\ntwo\nthree\n";
    let f = make_temp(original);
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![
                AnchorOp::SetLine {
                    line: 1,
                    hash: line_hash("one"),
                    new_text: "ONE".to_string(),
                },
                AnchorOp::SetLine {
                    line: 3,
                    hash: "badd".to_string(), // stale
                    new_text: "THREE".to_string(),
                },
            ],
        ),
        "",
    );
    assert!(text.starts_with("CONFLICT:"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        original,
        "a single stale anchor must abort the entire batch"
    );
}

#[test]
fn batch_atomic_applies_all_valid_edits_bottom_up() {
    let f = make_temp("1\n2\n3\n4\n5\n");
    let (text, _) = run_io(
        &params(
            f.path(),
            vec![
                AnchorOp::ReplaceLines {
                    start_line: 1,
                    start_hash: line_hash("1"),
                    end_line: 2,
                    end_hash: line_hash("2"),
                    new_text: "A".to_string(),
                },
                AnchorOp::SetLine {
                    line: 5,
                    hash: line_hash("5"),
                    new_text: "E".to_string(),
                },
            ],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert!(text.contains("2 edits"), "{text}");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "A\n3\n4\nE\n");
}

/// #1767: a batch receipt stated only a total, so a caller could not tell
/// which ops landed where without reading the evidence diff — and the diff is
/// the first thing the turn budget (4096 tokens by default) removes. The
/// ledger names every op, in the caller's order, ahead of the diff.
#[test]
fn batch_receipt_accounts_for_every_op_ahead_of_the_evidence() {
    let content = (1..=10)
        .map(|i| format!("b{i} original\n"))
        .collect::<Vec<_>>()
        .concat();
    let f = make_temp(&content);

    let ops: Vec<AnchorOp> = (1..=10)
        .map(|i| AnchorOp::SetLine {
            line: i,
            hash: line_hash(&format!("b{i} original")),
            new_text: format!("b{i} rewritten"),
        })
        .collect();

    let mut p = params(f.path(), ops);
    p.evidence = true;
    let (text, _) = run_io(&p, "");

    assert!(text.contains("10 edits"), "{text}");
    assert!(
        text.contains("ops: 10/10 applied"),
        "the count must be stated: {text}"
    );
    for i in 1..=10 {
        assert!(
            text.contains(&format!("{i}. set_line {i} → 1 line")),
            "op {i} must have its own line: {text}"
        );
    }

    // The ordering is the point: the ledger has to survive a cut that drops
    // the diff, so it must come first.
    let ledger_at = text.find("ops: 10/10").expect("ledger present");
    let evidence_at = text.find("evidence (diff").expect("evidence present");
    assert!(
        ledger_at < evidence_at,
        "the ledger must precede the droppable evidence diff:\n{text}"
    );

    // A prefix-truncated receipt still answers "what happened".
    let prefix: String = text.chars().take(evidence_at).collect();
    assert!(prefix.contains("ops: 10/10 applied"));
    assert!(prefix.contains("10. set_line 10 → 1 line"));
}

/// The ledger reports each op kind with the span it touched, and an empty
/// `new_text` (the delete convention) contributes zero lines — not one.
#[test]
fn op_ledger_reports_kind_span_and_produced_lines() {
    let f = make_temp("1\n2\n3\n4\n5\n6\n");
    let mut p = params(
        f.path(),
        vec![
            AnchorOp::ReplaceLines {
                start_line: 1,
                start_hash: line_hash("1"),
                end_line: 2,
                end_hash: line_hash("2"),
                new_text: "A\nB".to_string(),
            },
            AnchorOp::Delete {
                start_line: 4,
                start_hash: line_hash("4"),
                end_line: 5,
                end_hash: line_hash("5"),
            },
            AnchorOp::InsertAfter {
                line: 6,
                hash: Some(line_hash("6")),
                new_text: "tail".to_string(),
            },
        ],
    );
    // The ledger is part of the evidence receipt; the default is one line.
    p.evidence = true;
    let (text, _) = run_io(&p, "");

    assert!(text.contains("ops: 3/3 applied"), "{text}");
    assert!(text.contains("1. replace_lines 1-2 → 2 lines"), "{text}");
    assert!(text.contains("2. delete 4-5 → 0 lines"), "{text}");
    assert!(text.contains("3. insert_after 6 → 1 line"), "{text}");
}

#[test]
fn batch_application_is_byte_deterministic() {
    // Determinism (#498): the same batch on byte-identical inputs must produce a
    // byte-identical result on disk — the core guarantee that makes anchored
    // edits independently verifiable and replayable.
    let original = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n";
    let make_ops = || {
        vec![
            AnchorOp::SetLine {
                line: 1,
                hash: line_hash("fn a() {}"),
                new_text: "fn a() { /* x */ }".to_string(),
            },
            AnchorOp::ReplaceLines {
                start_line: 3,
                start_hash: line_hash("fn c() {}"),
                end_line: 4,
                end_hash: line_hash("fn d() {}"),
                new_text: "fn cd() {}".to_string(),
            },
        ]
    };

    let f1 = make_temp(original);
    let f2 = make_temp(original);
    let (t1, _) = run_io(&params(f1.path(), make_ops()), "");
    let (t2, _) = run_io(&params(f2.path(), make_ops()), "");
    assert!(t1.contains("patched ") && t2.contains("patched "));
    let out1 = std::fs::read(f1.path()).unwrap();
    let out2 = std::fs::read(f2.path()).unwrap();
    assert_eq!(out1, out2, "identical batch must yield identical bytes");
    assert_eq!(
        String::from_utf8(out1).unwrap(),
        "fn a() { /* x */ }\nfn b() {}\nfn cd() {}\n"
    );
}

#[test]
fn overlapping_batch_is_rejected() {
    let f = make_temp("a\nb\nc\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![
                AnchorOp::SetLine {
                    line: 2,
                    hash: line_hash("b"),
                    new_text: "B".to_string(),
                },
                AnchorOp::ReplaceLines {
                    start_line: 1,
                    start_hash: line_hash("a"),
                    end_line: 2,
                    end_hash: line_hash("b"),
                    new_text: "X".to_string(),
                },
            ],
        ),
        "",
    );
    assert!(text.contains("overlapping"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "a\nb\nc\n");
}

#[test]
fn expected_blake3_guard_blocks_mismatch() {
    let f = make_temp("aaa\n");
    let mut p = params(
        f.path(),
        vec![AnchorOp::SetLine {
            line: 1,
            hash: line_hash("aaa"),
            new_text: "bbb".to_string(),
        }],
    );
    p.expected_blake3 = Some("deadbeef".to_string());
    let (text, effect) = run_io(&p, "");
    assert!(text.contains("preimage mismatch"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "aaa\n");
}

#[test]
fn crlf_file_keeps_crlf() {
    let f = make_temp("a\r\nb\r\nc\r\n");
    let (text, _) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 2,
                hash: line_hash("b"),
                new_text: "B".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "a\r\nB\r\nc\r\n",
        "CRLF endings must be preserved"
    );
}

#[test]
fn no_change_edit_is_rejected() {
    let f = make_temp("same\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 1,
                hash: line_hash("same"),
                new_text: "same".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("no change"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
}

#[test]
fn backup_is_written_when_enabled() {
    let f = make_temp("orig\n");
    let mut p = params(
        f.path(),
        vec![AnchorOp::SetLine {
            line: 1,
            hash: line_hash("orig"),
            new_text: "new".to_string(),
        }],
    );
    p.backup = true;
    let (text, _) = run_io(&p, "");
    let bp = text
        .lines()
        .find_map(|l| l.strip_prefix("backup: "))
        .expect("backup line");
    assert_eq!(std::fs::read_to_string(bp).unwrap(), "orig\n");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "new\n");
}

#[test]
fn evidence_diff_emitted_when_enabled() {
    let f = make_temp("line1\nline2\n");
    let mut p = params(
        f.path(),
        vec![AnchorOp::SetLine {
            line: 2,
            hash: line_hash("line2"),
            new_text: "changed2".to_string(),
        }],
    );
    p.evidence = true;
    let (text, _) = run_io(&p, "");
    assert!(text.contains("```diff"), "{text}");
    assert!(text.contains("postimage:"), "{text}");
}

#[test]
fn handle_applies_cache_effect() {
    let f = make_temp("v1\n");
    let mut cache = SessionCache::new();
    cache.store(&f.path().to_string_lossy(), "v1\n");
    let out = handle(
        &mut cache,
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 1,
                hash: line_hash("v1"),
                new_text: "v2".to_string(),
            }],
        ),
    );
    assert!(out.contains("patched "), "{out}");
    assert!(
        cache.get(&f.path().to_string_lossy()).is_none(),
        "a successful patch must invalidate the cache entry"
    );
}

#[test]
fn missing_file_reports_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.rs");
    let (text, effect) = run_io(
        &params(
            &missing,
            vec![AnchorOp::SetLine {
                line: 1,
                hash: "aa".to_string(),
                new_text: "x".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("ERROR"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
}

#[cfg(feature = "tree-sitter")]
#[test]
fn syntax_gate_rejects_edit_that_breaks_a_clean_file() {
    // Deleting the closing brace turns valid Rust into a parse error; the gate
    // must reject and leave the file untouched.
    let original = "fn main() {\n    let x = 1;\n}\n";
    let f = make_temp_rs(original);
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 3,
                hash: line_hash("}"),
                new_text: String::new(),
            }],
        ),
        "",
    );
    assert!(text.contains("syntax error"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        original,
        "a syntax-breaking edit must not write"
    );
}

#[cfg(feature = "tree-sitter")]
#[test]
fn validate_syntax_false_overrides_the_gate() {
    let original = "fn main() {\n    let x = 1;\n}\n";
    let f = make_temp_rs(original);
    let mut p = params(
        f.path(),
        vec![AnchorOp::SetLine {
            line: 3,
            hash: line_hash("}"),
            new_text: String::new(),
        }],
    );
    p.validate_syntax = false;
    let (text, effect) = run_io(&p, "");
    assert!(
        text.contains("patched "),
        "override must allow the write: {text}"
    );
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "fn main() {\n    let x = 1;\n"
    );
}

#[cfg(feature = "tree-sitter")]
#[test]
fn syntax_gate_allows_valid_edit() {
    let f = make_temp_rs("fn main() {\n    let x = 1;\n}\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::SetLine {
                line: 2,
                hash: line_hash("    let x = 1;"),
                new_text: "    let x = 2;".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("patched "), "{text}");
    assert!(matches!(effect, CacheEffect::Invalidate));
}

#[test]
fn create_writes_new_file_and_parent_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("nested/sub/new_file.rs");
    let (text, effect) = run_io(
        &params(
            &target,
            vec![AnchorOp::Create {
                new_text: "fn hello() {}\n".to_string(),
            }],
        ),
        "",
    );
    assert_eq!(text, "created new_file.rs: 1 lines");
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "fn hello() {}\n");
}

#[test]
fn create_rejects_existing_file() {
    // Strict by design: unlike `ctx_edit create=true` (which overwrites), a
    // ctx_patch create on an existing file is an error — modification must go
    // through anchors so the preimage is always verified.
    let f = make_temp("already here\n");
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::Create {
                new_text: "overwrite attempt".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("already exists"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "already here\n",
        "create must never overwrite"
    );
}

#[test]
fn create_fills_existing_empty_file() {
    // #2223: an existing 0-byte file has no lines to anchor and no text for
    // replace_unique, so create is the op that fills it.
    let f = make_temp("");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let (text, effect) = run_io(
        &params(
            f.path(),
            vec![AnchorOp::Create {
                new_text: "filled\n".to_string(),
            }],
        ),
        "",
    );
    assert!(text.starts_with("created "), "{text}");
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "filled\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(f.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "create keeps the empty file's permissions");
    }
}

#[cfg(unix)]
#[test]
fn create_rejects_symlink_to_empty_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("empty.txt");
    std::fs::write(&target, "").unwrap();
    let link = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (text, effect) = run_io(
        &params(
            &link,
            vec![AnchorOp::Create {
                new_text: "through the link".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("already exists"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn create_cannot_be_batched_with_anchored_ops() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mixed.rs");
    let (text, effect) = run_io(
        &params(
            &target,
            vec![
                AnchorOp::Create {
                    new_text: "content".to_string(),
                },
                AnchorOp::SetLine {
                    line: 1,
                    hash: "aaaa".to_string(),
                    new_text: "x".to_string(),
                },
            ],
        ),
        "",
    );
    assert!(text.contains("cannot be batched"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert!(!target.exists(), "no partial write on a rejected batch");
}

#[test]
fn create_empty_content_makes_empty_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("empty.txt");
    let (text, effect) = run_io(
        &params(
            &target,
            vec![AnchorOp::Create {
                new_text: String::new(),
            }],
        ),
        "",
    );
    assert!(text.starts_with("created "), "{text}");
    assert!(matches!(effect, CacheEffect::Invalidate));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
}

// Symlink rejection is inherited from the shared edit_io boundary.
#[cfg(unix)]
#[test]
fn editing_through_symlink_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.rs");
    std::fs::write(&real, "fn old() {}\n").unwrap();
    let link = dir.path().join("link.rs");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let (text, effect) = run_io(
        &params(
            &link,
            vec![AnchorOp::SetLine {
                line: 1,
                hash: line_hash("fn old() {}"),
                new_text: "fn new() {}".to_string(),
            }],
        ),
        "",
    );
    assert!(text.contains("symlink"), "{text}");
    assert!(matches!(effect, CacheEffect::None));
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "fn old() {}\n");
}

/// One `set_line` on `path` with the anchor of `content` at `line`.
fn set(path: &std::path::Path, line: usize, content: &str, new_text: &str) -> (String, bool) {
    let op = AnchorOp::SetLine {
        line,
        hash: line_hash(content),
        new_text: new_text.to_string(),
    };
    let (text, effect) = run_io(&params(path, vec![op]), "");
    (text, matches!(effect, CacheEffect::Invalidate))
}

/// A retried `set_line`: line 2 is already changed, and the one line that still
/// carries the anchored text belongs to another function.
#[test]
fn retried_set_line_conflicts_instead_of_editing_the_twin() {
    let f = make_temp("fn a\n  x = 1\nend\nfn b\n  x = 1\nend\n");
    let (text, written) = set(f.path(), 2, "  x = 1", "  x = 2");
    assert!(written, "{text}");
    let after_first = std::fs::read_to_string(f.path()).unwrap();

    let (text, written) = set(f.path(), 2, "  x = 1", "  x = 2");
    assert!(!written && text.starts_with("CONFLICT:"), "{text}");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), after_first);
}

/// The same when somebody else changed the line: no edit was recorded, so
/// nothing explains why the text is now on line 5 only.
#[test]
fn a_duplicate_line_changed_by_an_editor_conflicts() {
    let now = "fn a\n  x = 9\nend\nfn b\n  x = 1\nend\n";
    let f = make_temp(now);
    let (text, written) = set(f.path(), 2, "  x = 1", "  x = 2");
    assert!(!written && text.starts_with("CONFLICT:"), "{text}");
    assert_eq!(std::fs::read_to_string(f.path()).unwrap(), now);
}

/// #812: separate calls against the anchors of one read. Every redirect is
/// stated with the real line, in the receipt and in the ledger.
#[test]
fn anchors_shifted_by_earlier_calls_are_followed_and_reported() {
    let f = make_temp("one\ntwo\nthree\nfour\nfive\n");
    let insert = AnchorOp::InsertAfter {
        line: 1,
        hash: Some(line_hash("one")),
        new_text: "new a\nnew b".to_string(),
    };
    let (text, _) = run_io(&params(f.path(), vec![insert]), "");
    assert!(!text.contains("redirected"), "{text}");

    let (text, written) = set(f.path(), 3, "three", "THREE");
    assert!(written, "{text}");
    assert!(
        text.ends_with("\nredirected (shifted by an earlier edit): set_line 3 → 5"),
        "{text}"
    );

    let mut batch = params(
        f.path(),
        vec![
            AnchorOp::Delete {
                start_line: 4,
                start_hash: line_hash("four"),
                end_line: 5,
                end_hash: line_hash("five"),
            },
            AnchorOp::SetLine {
                line: 1,
                hash: line_hash("one"),
                new_text: "ONE".to_string(),
            },
        ],
    );
    batch.evidence = true;
    let (text, _) = run_io(&batch, "");
    assert!(text.contains("delete 4-5 → 6-7"), "{text}");
    assert!(
        text.contains("1. delete 6-7 (redirected from 4-5) → 0 lines"),
        "{text}"
    );
    assert!(text.contains("2. set_line 1 → 1 line"), "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "ONE\nnew a\nnew b\ntwo\nTHREE\n"
    );
}

/// An edit by another lean-ctx tool, then one by an editor, both above the
/// anchored line: it is still followed.
#[test]
fn anchors_follow_edits_of_other_tools() {
    let f = make_temp("a\nb\nc\ntarget\nd\n");
    let second = "a\nnew\nb\nc\ntarget\nd\n";
    versions::record_bytes(
        &f.path().to_string_lossy(),
        b"a\nb\nc\ntarget\nd\n",
        second.as_bytes(),
    );
    std::fs::write(f.path(), format!("top\n{second}")).unwrap();
    let (text, written) = set(f.path(), 4, "target", "hit");
    assert!(written && text.contains("set_line 4 → 6"), "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "top\na\nnew\nb\nc\nhit\nd\n"
    );
}

/// One CRLF line in an LF file must not turn the whole file into CRLF.
#[test]
fn mixed_line_endings_stay_byte_identical_outside_the_edit() {
    let f = make_temp("a\nb\r\nc\rc\nd\ne");
    let (text, written) = set(f.path(), 4, "d", "D1\nD2");
    assert!(written, "{text}");
    assert_eq!(
        std::fs::read_to_string(f.path()).unwrap(),
        "a\nb\r\nc\rc\nD1\nD2\ne"
    );
}

/// Equal lines two apart, and an edit by another tool two lines above them: a
/// twin now stands at the number of every old anchor and carries its hash. No
/// op may edit it, and the anchors of the conflict must work at once, but only
/// for the reader who was shown them.
#[test]
fn a_stale_anchor_on_an_equal_line_conflicts_until_it_is_fresh() {
    let read = "fn a\n}\nfn b\n}\nfn c\n}\nfn d\n}\n";
    let now = format!("use x\nuse y\n{read}");
    let brace = || line_hash("}");
    let cases: [(AnchorOp, &str); 4] = [
        (
            AnchorOp::SetLine {
                line: 4,
                hash: brace(),
                new_text: "end".into(),
            },
            "use x\nuse y\nfn a\nend\nfn b\n}\nfn c\n}\nfn d\n}\n",
        ),
        (
            AnchorOp::InsertAfter {
                line: 4,
                hash: Some(brace()),
                new_text: "end".into(),
            },
            "use x\nuse y\nfn a\n}\nend\nfn b\n}\nfn c\n}\nfn d\n}\n",
        ),
        (
            AnchorOp::ReplaceLines {
                start_line: 4,
                start_hash: brace(),
                end_line: 6,
                end_hash: brace(),
                new_text: "end".into(),
            },
            "use x\nuse y\nfn a\nend\nfn c\n}\nfn d\n}\n",
        ),
        (
            AnchorOp::Delete {
                start_line: 4,
                start_hash: brace(),
                end_line: 6,
                end_hash: brace(),
            },
            "use x\nuse y\nfn a\nfn c\n}\nfn d\n}\n",
        ),
    ];
    for (op, edited) in cases {
        let f = make_temp(read);
        let path = f.path().to_string_lossy().to_string();
        let rows: Vec<(usize, String)> = (1..).zip(read.lines().map(line_hash)).collect();
        let rows: Vec<(usize, &str)> = rows.iter().map(|(n, h)| (*n, h.as_str())).collect();
        versions::serve_rows(&path, "agent-a", &rows);
        std::fs::write(f.path(), &now).unwrap();
        versions::record_bytes(&path, read.as_bytes(), now.as_bytes());

        let mut other = params(f.path(), vec![op.clone()]);
        other.reader = "agent-b".to_string();
        let mine = params(f.path(), vec![op]);
        for stale in [&other, &mine] {
            let (text, _) = run_io(stale, "");
            assert!(text.starts_with("CONFLICT:"), "{text}");
            assert!(
                text.contains("line that stood here is now line 6"),
                "{text}"
            );
            assert!(text.contains(&format!("\n4:{}|}}", brace())), "{text}");
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), now);
        }

        let (text, effect) = run_io(&mine, "");
        assert!(matches!(effect, CacheEffect::Invalidate), "{text}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), edited);
    }
}
