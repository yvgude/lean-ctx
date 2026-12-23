// SPDX-License-Identifier: Apache-2.0
//! Pure line-model engine for anchored edits (epic #1008): split → validate
//! anchors against a single preimage → reject overlaps → splice bottom-up.
//!
//! Everything here is a pure function of `(content, ops)` so it is exhaustively
//! unit-testable without touching the filesystem; the I/O wrapper in
//! [`super`] handles the read/guard/atomic-write around it.

use lean_ctx_ext::core::anchor;

use super::anchors::{AnchorMiss, AnchorOp, Twin};
use super::versions::{Hunk, Trail, changed_region, fingerprints};

/// Outcome of validating the ops against the preimage lines.
pub(crate) enum ResolveError {
    /// One or more anchors did not match the current file (staleness/drift).
    Conflict(Vec<AnchorMiss>),
    /// A structurally invalid op (out-of-range line, overlap, empty insert, …).
    Invalid(String),
}

/// A validated edit, normalized to a 0-based splice over the line vector.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedEdit {
    /// 0-based index where existing lines are replaced / new lines inserted.
    start_idx: usize,
    /// Number of existing lines removed (0 for a pure insert).
    pub(crate) remove_count: usize,
    /// Replacement lines (logical, no separators); empty = deletion.
    pub(crate) new_lines: Vec<String>,
    /// 1-based inclusive span the op depends on, for overlap detection.
    lo: usize,
    hi: usize,
}

impl ResolvedEdit {
    /// Lines this edit really adds and removes against the preimage `lines`
    /// (unchanged lines it rewrites in place are not counted).
    pub(crate) fn net_change(&self, lines: &[String]) -> (u64, u64) {
        let end = (self.start_idx + self.remove_count).min(lines.len());
        let start = self.start_idx.min(end);
        crate::tools::ctx_edit::net_line_change(&lines[start..end], &self.new_lines)
    }

    /// The 1-based inclusive lines the edit really lands on.
    pub(crate) fn span(&self) -> (usize, usize) {
        (self.lo, self.hi)
    }

    /// What this edit changes, for [`super::versions`].
    fn hunk(&self, lines: &[String]) -> Option<Hunk> {
        let old = fingerprints(&lines[self.start_idx..self.start_idx + self.remove_count]);
        let hunk = changed_region(&old, &fingerprints(&self.new_lines))?;
        Some(Hunk {
            lo: hunk.lo + self.start_idx,
            hi: hunk.hi + self.start_idx,
            new_len: hunk.new_len,
        })
    }

    /// The terminator of each new line. A line the edit keeps has its own, a
    /// rewritten one that of the line it replaces, an added one its neighbour's.
    fn new_ends(&self, lines: &[String], ends: &[&'static str]) -> Vec<&'static str> {
        let old = &lines[self.start_idx..self.start_idx + self.remove_count];
        let (old_len, new_len) = (old.len(), self.new_lines.len());
        let shorter = old_len.min(new_len);
        let kept_head = (0..shorter)
            .take_while(|i| old[*i] == self.new_lines[*i])
            .count();
        let kept_tail = (0..shorter - kept_head)
            .take_while(|i| old[old_len - 1 - i] == self.new_lines[new_len - 1 - i])
            .count();
        let rewritten = old_len - kept_head - kept_tail;
        (0..new_len)
            .map(|i| {
                let source = if i >= new_len - kept_tail {
                    self.start_idx + i + old_len - new_len
                } else if i < kept_head || rewritten > 0 {
                    self.start_idx + i.min(kept_head + rewritten - 1)
                } else {
                    (self.start_idx + kept_head).saturating_sub(1)
                };
                ends.get(source).copied().unwrap_or("\n")
            })
            .collect()
    }
}

/// Split `content` into logical lines and the terminator of each (`"\n"`,
/// `"\r\n"`, or `""` for an unterminated last line). Mirrors [`str::lines`] so
/// line numbers match `ctx_read(mode="anchored")`; a lone `\r` is content.
pub(crate) fn split_lines(content: &str) -> (Vec<String>, Vec<&'static str>) {
    content
        .split_inclusive('\n')
        .map(|raw| {
            if let Some(line) = raw.strip_suffix("\r\n") {
                (line.to_string(), "\r\n")
            } else if let Some(line) = raw.strip_suffix('\n') {
                (line.to_string(), "\n")
            } else {
                (raw.to_string(), "")
            }
        })
        .unzip()
}

/// Rebuild file content from logical `lines` and the terminator of each.
pub(crate) fn join_lines(lines: &[String], ends: &[&'static str]) -> String {
    lines
        .iter()
        .zip(ends)
        .flat_map(|(line, end)| [line.as_str(), end])
        .collect()
}

/// Split a `new_text` payload into logical replacement lines.
///
/// One trailing line separator is stripped (a habitual `"foo\n"` means the
/// single line `foo`, not `foo` + a blank). `""` → no lines (delete); `"\n"` →
/// one blank line.
fn split_new_text(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let trimmed = s
        .strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s);
    trimmed
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
}

/// #812: the line an anchor named may have been shifted by an earlier edit,
/// often a prior *separate* `ctx_patch` call of the same session. The edit
/// follows it only when both hold: the hash is on exactly one line of the file,
/// and `trail` shows that this is the very line that stood at the anchor in an
/// earlier version. A matching hash alone is no evidence: after a retried edit
/// it is an equal line elsewhere, or a 16-bit collision. Anything else falls
/// through to a stale-anchor conflict.
fn find_shifted_line(lines: &[String], trail: &Trail, line: usize, hash: &str) -> Option<usize> {
    let [now] = trail.locate([(line - 1, hash)])?;
    (find_unique_shifted_line(lines, hash)? == now).then_some(now)
}

/// The two-endpoint sibling of [`find_shifted_line`] for `replace_lines`/
/// `delete`: both endpoints must have moved together.
fn find_shifted_span(
    lines: &[String],
    trail: &Trail,
    (start_line, start_hash): (usize, &str),
    (end_line, end_hash): (usize, &str),
) -> Option<usize> {
    let span_len = end_line - start_line;
    let [start, end] = trail.locate([(start_line - 1, start_hash), (end_line - 1, end_hash)])?;
    (end == start + span_len
        && find_unique_shifted_span(lines, start_hash, end_hash, span_len)? == start)
        .then_some(start)
}

/// The only line carrying `hash`; `None` for zero or 2+ matches.
fn find_unique_shifted_line(lines: &[String], hash: &str) -> Option<usize> {
    let mut matches = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| anchor::hash_matches(l, hash))
        .map(|(i, _)| i);
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

/// The only position where BOTH endpoint anchors match at the original span
/// length; `None` for zero or 2+ matches. Only the two endpoints are checked
/// (not every line in between), like the anchor check itself.
fn find_unique_shifted_span(
    lines: &[String],
    start_hash: &str,
    end_hash: &str,
    span_len: usize,
) -> Option<usize> {
    let mut matches = (0..lines.len()).filter(|&i| {
        anchor::hash_matches(&lines[i], start_hash)
            && lines
                .get(i + span_len)
                .is_some_and(|l| anchor::hash_matches(l, end_hash))
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

/// The anchors of one op whose hash matches in place, but on an equal line that
/// an edit moved there; the text is no evidence then, only `trail` is. Empty
/// when an anchor does not match in place (the redirect rules decide) or when
/// the op asks for no check (empty hash, line 0).
fn twin_misses(lines: &[String], trail: &Trail, anchors: &[(usize, &str)]) -> Vec<AnchorMiss> {
    let checked: Vec<(usize, &str)> = anchors
        .iter()
        .filter(|(line, hash)| *line > 0 && !hash.is_empty())
        .map(|(line, hash)| (line - 1, *hash))
        .collect();
    let in_place = |(line, hash): &(usize, &str)| {
        lines
            .get(*line)
            .is_some_and(|cur| anchor::hash_matches(cur, hash))
    };
    if !checked.iter().all(in_place) {
        return Vec::new();
    }
    trail
        .displaced(&checked)
        .into_iter()
        .map(|(line, meant)| {
            let hash = anchor::line_hash(&lines[line]);
            AnchorMiss {
                line: line + 1,
                expected: hash.clone(),
                actual: hash,
                twin: Some(Twin {
                    meant: meant.map(|now| now + 1),
                }),
            }
        })
        .collect()
}

/// Validate every op's anchors against `lines` (the single preimage) and
/// normalize them to splices. Collects *all* stale anchors before failing so the
/// model gets the complete picture in one round-trip. The edits come back in the
/// order of `ops`. `trail` is the evidence for lines that moved (#812).
pub(crate) fn resolve_ops(
    lines: &[String],
    trail: &Trail,
    ops: &[AnchorOp],
) -> Result<Vec<ResolvedEdit>, ResolveError> {
    let len = lines.len();
    let mut misses: Vec<AnchorMiss> = Vec::new();
    let mut edits: Vec<ResolvedEdit> = Vec::new();

    let check = |line: usize, hash: &str, misses: &mut Vec<AnchorMiss>| {
        // 1-based; line is guaranteed ≥1 by the caller for anchored ops.
        match lines.get(line - 1) {
            Some(cur) if anchor::hash_matches(cur, hash) => {}
            Some(cur) => misses.push(AnchorMiss {
                line,
                expected: hash.to_string(),
                actual: anchor::line_hash(cur),
                twin: None,
            }),
            None => misses.push(AnchorMiss {
                line,
                expected: hash.to_string(),
                actual: "<eof>".to_string(),
                twin: None,
            }),
        }
    };

    for op in ops {
        match op {
            AnchorOp::SetLine {
                line,
                hash,
                new_text,
            } => {
                let twins = twin_misses(lines, trail, &[(*line, hash)]);
                if !twins.is_empty() {
                    misses.extend(twins);
                    continue;
                }
                let resolved = if lines
                    .get(*line - 1)
                    .is_some_and(|cur| anchor::hash_matches(cur, hash))
                {
                    Some(*line - 1)
                } else {
                    find_shifted_line(lines, trail, *line, hash)
                };
                // The file may have shrunk above the anchored line, so only a
                // line the trail cannot follow is out of range.
                if resolved.is_none() && *line > len {
                    return Err(ResolveError::Invalid(format!(
                        "line {line} is past end of file ({len} lines)"
                    )));
                }
                match resolved {
                    Some(idx) => edits.push(ResolvedEdit {
                        start_idx: idx,
                        remove_count: 1,
                        new_lines: split_new_text(new_text),
                        lo: idx + 1,
                        hi: idx + 1,
                    }),
                    None => misses.push(AnchorMiss {
                        line: *line,
                        expected: hash.clone(),
                        actual: lines
                            .get(*line - 1)
                            .map_or_else(|| "<eof>".to_string(), |cur| anchor::line_hash(cur)),
                        twin: None,
                    }),
                }
            }
            AnchorOp::ReplaceLines {
                start_line,
                start_hash,
                end_line,
                end_hash,
                new_text,
            } => {
                check_span(
                    lines,
                    trail,
                    (*start_line, start_hash),
                    (*end_line, end_hash),
                )?;
                let twins = twin_misses(
                    lines,
                    trail,
                    &[(*start_line, start_hash), (*end_line, end_hash)],
                );
                if !twins.is_empty() {
                    misses.extend(twins);
                    continue;
                }
                let span_len = end_line - start_line;
                // #1114: empty hash = "no conflict check requested". This
                // makes replace_lines usable without mode=anchored output.
                let start_ok = start_hash.is_empty()
                    || lines
                        .get(*start_line - 1)
                        .is_some_and(|cur| anchor::hash_matches(cur, start_hash));
                let end_ok = end_hash.is_empty()
                    || lines
                        .get(*end_line - 1)
                        .is_some_and(|cur| anchor::hash_matches(cur, end_hash));
                if start_ok && end_ok {
                    edits.push(ResolvedEdit {
                        start_idx: start_line - 1,
                        remove_count: span_len + 1,
                        new_lines: split_new_text(new_text),
                        lo: *start_line,
                        hi: *end_line,
                    });
                } else if let Some(idx) = find_shifted_span(
                    lines,
                    trail,
                    (*start_line, start_hash),
                    (*end_line, end_hash),
                ) {
                    edits.push(ResolvedEdit {
                        start_idx: idx,
                        remove_count: span_len + 1,
                        new_lines: split_new_text(new_text),
                        lo: idx + 1,
                        hi: idx + 1 + span_len,
                    });
                } else {
                    check(*start_line, start_hash, &mut misses);
                    check(*end_line, end_hash, &mut misses);
                }
            }
            AnchorOp::Delete {
                start_line,
                start_hash,
                end_line,
                end_hash,
            } => {
                check_span(
                    lines,
                    trail,
                    (*start_line, start_hash),
                    (*end_line, end_hash),
                )?;
                let twins = twin_misses(
                    lines,
                    trail,
                    &[(*start_line, start_hash), (*end_line, end_hash)],
                );
                if !twins.is_empty() {
                    misses.extend(twins);
                    continue;
                }
                let span_len = end_line - start_line;
                let start_ok = lines
                    .get(*start_line - 1)
                    .is_some_and(|cur| anchor::hash_matches(cur, start_hash));
                let end_ok = lines
                    .get(*end_line - 1)
                    .is_some_and(|cur| anchor::hash_matches(cur, end_hash));
                if start_ok && end_ok {
                    edits.push(ResolvedEdit {
                        start_idx: start_line - 1,
                        remove_count: span_len + 1,
                        new_lines: Vec::new(),
                        lo: *start_line,
                        hi: *end_line,
                    });
                } else if let Some(idx) = find_shifted_span(
                    lines,
                    trail,
                    (*start_line, start_hash),
                    (*end_line, end_hash),
                ) {
                    edits.push(ResolvedEdit {
                        start_idx: idx,
                        remove_count: span_len + 1,
                        new_lines: Vec::new(),
                        lo: idx + 1,
                        hi: idx + 1 + span_len,
                    });
                } else {
                    check(*start_line, start_hash, &mut misses);
                    check(*end_line, end_hash, &mut misses);
                }
            }
            // Handled by `run_io` before the preimage read; reaching the line
            // model with a Create means it was mixed into a batch.
            AnchorOp::Create { .. } => {
                return Err(ResolveError::Invalid(
                    "create cannot be combined with anchored ops (new files have no preimage)"
                        .to_string(),
                ));
            }
            AnchorOp::InsertAfter {
                line,
                hash,
                new_text,
            } => {
                if *line > len
                    && hash
                        .as_deref()
                        .and_then(|h| find_shifted_line(lines, trail, *line, h))
                        .is_none()
                {
                    return Err(ResolveError::Invalid(format!(
                        "insert_after line {line} is past end of file ({len} lines); \
                         use line={len} to append"
                    )));
                }
                let new_lines = split_new_text(new_text);
                if new_lines.is_empty() {
                    return Err(ResolveError::Invalid(
                        "insert_after needs non-empty new_text (use delete to remove lines)"
                            .to_string(),
                    ));
                }
                let twins = twin_misses(
                    lines,
                    trail,
                    &[(*line, hash.as_deref().unwrap_or_default())],
                );
                if !twins.is_empty() {
                    misses.extend(twins);
                    continue;
                }
                let resolved_line = match hash {
                    None => Some(*line),
                    Some(_) if *line == 0 => Some(*line),
                    Some(h)
                        if lines
                            .get(*line - 1)
                            .is_some_and(|cur| anchor::hash_matches(cur, h)) =>
                    {
                        Some(*line)
                    }
                    Some(h) => find_shifted_line(lines, trail, *line, h).map(|idx| idx + 1),
                };
                match resolved_line {
                    Some(l) => edits.push(ResolvedEdit {
                        start_idx: l,
                        remove_count: 0,
                        new_lines,
                        lo: l,
                        hi: l,
                    }),
                    None => misses.push(AnchorMiss {
                        line: *line,
                        expected: hash.clone().unwrap_or_default(),
                        actual: lines
                            .get(*line - 1)
                            .map_or_else(|| "<eof>".to_string(), |cur| anchor::line_hash(cur)),
                        twin: None,
                    }),
                }
            }
        }
    }

    if !misses.is_empty() {
        return Err(ResolveError::Conflict(misses));
    }
    if let Some(overlap) = first_overlap(&edits) {
        return Err(ResolveError::Invalid(overlap));
    }
    Ok(edits)
}

/// [`check_range`] for an anchored span: a span past the end of the file is
/// still valid when the file shrank above it and `trail` shows where it is now.
fn check_span(
    lines: &[String],
    trail: &Trail,
    start: (usize, &str),
    end: (usize, &str),
) -> Result<(), ResolveError> {
    match check_range(start.0, end.0, lines.len()) {
        Err(_) if start.0 <= end.0 && find_shifted_span(lines, trail, start, end).is_some() => {
            Ok(())
        }
        checked => checked.map_err(ResolveError::Invalid),
    }
}

fn check_range(start: usize, end: usize, len: usize) -> Result<(), String> {
    if start > end {
        return Err(format!("start_line {start} is after end_line {end}"));
    }
    if end > len {
        return Err(format!("end_line {end} is past end of file ({len} lines)"));
    }
    Ok(())
}

/// Reject a batch where two edits touch overlapping line spans — their combined
/// result would be order-dependent. The model should split them or merge into a
/// single `replace_lines`. Returns a human-readable message for the first clash.
fn first_overlap(edits: &[ResolvedEdit]) -> Option<String> {
    for (i, a) in edits.iter().enumerate() {
        for b in &edits[i + 1..] {
            if a.lo <= b.hi && b.lo <= a.hi {
                return Some(format!(
                    "overlapping edits: lines {}-{} and {}-{} touch the same region — \
                     split into separate calls or merge into one replace_lines",
                    a.lo, a.hi, b.lo, b.hi
                ));
            }
        }
    }
    None
}

/// Bottom-up order. An insert after line N and an edit of line N+1 start at the
/// same index: the edit goes first, or it would hit the inserted lines.
fn bottom_up(edits: &mut [ResolvedEdit]) {
    edits.sort_by_key(|e| std::cmp::Reverse((e.start_idx, e.remove_count)));
}

/// Apply validated `edits` to `lines`, bottom-up so earlier indices stay valid.
/// Non-overlap is guaranteed by [`resolve_ops`], so descending order is exact.
#[must_use]
pub(crate) fn apply_edits(mut lines: Vec<String>, mut edits: Vec<ResolvedEdit>) -> Vec<String> {
    bottom_up(&mut edits);
    for e in edits {
        let end = e.start_idx + e.remove_count;
        lines.splice(e.start_idx..end, e.new_lines);
    }
    lines
}

/// The line terminators after `edits`, parallel to [`apply_edits`]: untouched
/// lines keep theirs, and the file keeps its trailing-newline state.
#[must_use]
pub(crate) fn apply_ends(
    lines: &[String],
    ends: &[&'static str],
    edits: &[ResolvedEdit],
) -> Vec<&'static str> {
    let unterminated = ends.last().is_none_or(|end| end.is_empty());
    let mut source = ends.to_vec();
    if unterminated && let Some((last, before)) = source.split_last_mut() {
        // In case the last line does not stay last.
        *last = before.last().copied().unwrap_or("\n");
    }
    let mut out = source.clone();
    let mut edits = edits.to_vec();
    bottom_up(&mut edits);
    for e in &edits {
        out.splice(
            e.start_idx..e.start_idx + e.remove_count,
            e.new_ends(lines, &source),
        );
    }
    if unterminated && let Some(last) = out.last_mut() {
        *last = "";
    }
    out
}

/// The exact step `edits` make from `lines`, in ascending order.
pub(crate) fn hunks(lines: &[String], edits: &[ResolvedEdit]) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = edits.iter().filter_map(|e| e.hunk(lines)).collect();
    hunks.sort_by_key(|h| (h.lo, h.hi));
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anc(_line: usize, content: &str) -> String {
        // The (line, hash) a model would have been shown for `content`; `_line`
        // is kept at call sites only to read like a real anchor reference.
        anchor::line_hash(content)
    }

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    /// The evidence that `before` was once the file and `now` is it today.
    fn moved(before: &[&str], now: &[String]) -> Trail {
        let mut trail = Trail::default();
        trail.record(&fingerprints(before), &fingerprints(now), None);
        trail
    }

    /// Resolve and apply `ops` to `content`, terminators included.
    fn patch(content: &str, ops: &[AnchorOp]) -> String {
        let (lines, ends) = split_lines(content);
        let edits = resolve_ops(&lines, &Trail::default(), ops).ok().unwrap();
        let ends = apply_ends(&lines, &ends, &edits);
        join_lines(&apply_edits(lines, edits), &ends)
    }

    fn set(line: usize, content: &str, new_text: &str) -> AnchorOp {
        AnchorOp::SetLine {
            line,
            hash: anc(line, content),
            new_text: new_text.into(),
        }
    }

    fn insert(line: usize, new_text: &str) -> AnchorOp {
        AnchorOp::InsertAfter {
            line,
            hash: None,
            new_text: new_text.into(),
        }
    }

    #[test]
    fn split_and_join_round_trip_any_endings() {
        for content in [
            "",
            "\n",
            "a\nb\nc\n",
            "a\nb",
            "a\r\nb\r\n",
            "a\r\nb\nc\r\n\r\nd",
            "a\rb\nc\r",
            "a\r\r\nb\n",
        ] {
            let (lines, ends) = split_lines(content);
            assert_eq!(join_lines(&lines, &ends), content, "{content:?}");
            assert_eq!(lines, content.lines().collect::<Vec<_>>(), "{content:?}");
        }
    }

    #[test]
    fn mixed_endings_survive_an_edit_of_another_line() {
        assert_eq!(
            patch("a\nb\r\nc\nd\n", &[set(3, "c", "C")]),
            "a\nb\r\nC\nd\n"
        );
        assert_eq!(
            patch("a\nb\r\nc\nd\n", &[set(2, "b", "B")]),
            "a\nB\r\nc\nd\n"
        );
    }

    #[test]
    fn inserted_lines_take_the_ending_of_their_neighbour() {
        let mixed = "a\nb\r\nc\n";
        assert_eq!(patch(mixed, &[insert(1, "x")]), "a\nx\nb\r\nc\n");
        assert_eq!(patch(mixed, &[insert(2, "x\ny")]), "a\nb\r\nx\r\ny\r\nc\n");
        assert_eq!(patch("a\r\nb\n", &[insert(0, "x")]), "x\r\na\r\nb\n");
        assert_eq!(patch("a\r\nb\r\n", &[insert(2, "x")]), "a\r\nb\r\nx\r\n");
    }

    #[test]
    fn a_line_quoted_back_in_a_replacement_keeps_its_own_ending() {
        let op = AnchorOp::ReplaceLines {
            start_line: 1,
            start_hash: anc(1, "a"),
            end_line: 3,
            end_hash: anc(3, "c"),
            new_text: "a\nnew\nb\nc".into(),
        };
        assert_eq!(patch("a\nb\r\nc\nd\n", &[op]), "a\nnew\nb\r\nc\nd\n");
    }

    #[test]
    fn the_trailing_newline_state_is_preserved() {
        assert_eq!(patch("a\r\nb", &[set(2, "b", "B\n")]), "a\r\nB");
        assert_eq!(patch("a\r\nb", &[insert(2, "c")]), "a\r\nb\r\nc");
        assert_eq!(patch("a", &[insert(1, "b")]), "a\nb");
        assert_eq!(patch("a\nb", &[set(2, "b", "")]), "a");
        assert_eq!(patch("a\nb\n", &[set(2, "b", "")]), "a\n");
    }

    #[test]
    fn a_lone_cr_is_content_not_an_ending() {
        assert_eq!(patch("a\rb\nc\n", &[set(2, "c", "C")]), "a\rb\nC\n");
    }

    #[test]
    fn an_insert_and_an_edit_of_the_next_line_do_not_collide() {
        // Both start at index 2; in either order the edit must hit "c", not
        // the line inserted in front of it.
        for ops in [
            [insert(2, "x"), set(3, "c", "C")],
            [set(3, "c", "C"), insert(2, "x")],
        ] {
            assert_eq!(patch("a\nb\nc\n", &ops), "a\nb\nx\nC\n");
        }
    }

    #[test]
    fn split_new_text_strips_one_trailing_newline() {
        assert_eq!(split_new_text("foo"), vec!["foo"]);
        assert_eq!(split_new_text("foo\n"), vec!["foo"]);
        assert_eq!(split_new_text("foo\nbar"), vec!["foo", "bar"]);
        assert_eq!(split_new_text("foo\nbar\n"), vec!["foo", "bar"]);
        assert_eq!(split_new_text(""), Vec::<String>::new());
        assert_eq!(split_new_text("\n"), vec![""]);
    }

    #[test]
    fn set_line_replaces_in_place() {
        let lines = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 2,
            hash: anc(2, "b"),
            new_text: "B".to_string(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        let out = apply_edits(lines, edits);
        assert_eq!(out, vec!["a", "B", "c"]);
    }

    #[test]
    fn set_line_empty_text_deletes() {
        let lines = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 2,
            hash: anc(2, "b"),
            new_text: String::new(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["a", "c"]);
    }

    #[test]
    fn set_line_expands_to_multiple_lines() {
        let lines = vec!["a".to_string(), "b".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 1,
            hash: anc(1, "a"),
            new_text: "x\ny\nz".to_string(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["x", "y", "z", "b"]);
    }

    #[test]
    fn replace_lines_collapses_range() {
        let lines = vec![
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ];
        let ops = vec![AnchorOp::ReplaceLines {
            start_line: 2,
            start_hash: anc(2, "b"),
            end_line: 3,
            end_hash: anc(3, "c"),
            new_text: "X".to_string(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["a", "X", "d"]);
    }

    #[test]
    fn insert_after_line_zero_prepends() {
        let lines = vec!["a".to_string(), "b".to_string()];
        let ops = vec![AnchorOp::InsertAfter {
            line: 0,
            hash: None,
            new_text: "// top".to_string(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["// top", "a", "b"]);
    }

    #[test]
    fn insert_after_last_line_appends() {
        let lines = vec!["a".to_string(), "b".to_string()];
        let ops = vec![AnchorOp::InsertAfter {
            line: 2,
            hash: Some(anc(2, "b")),
            new_text: "c".to_string(),
        }];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["a", "b", "c"]);
    }

    #[test]
    fn stale_anchor_is_reported_as_conflict() {
        let lines = vec!["a".to_string(), "b".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 2,
            hash: "ffff".to_string(), // wrong hash
            new_text: "B".to_string(),
        }];
        match resolve_ops(&lines, &Trail::default(), &ops) {
            Err(ResolveError::Conflict(misses)) => {
                assert_eq!(misses.len(), 1);
                assert_eq!(misses[0].line, 2);
                assert_eq!(misses[0].actual, anchor::line_hash("b"));
            }
            _ => panic!("expected a Conflict for the stale anchor"),
        }
    }

    #[test]
    fn all_stale_anchors_collected() {
        let lines = vec!["a".to_string(), "b".to_string()];
        let ops = vec![
            AnchorOp::SetLine {
                line: 1,
                hash: "0000".into(),
                new_text: "A".into(),
            },
            AnchorOp::SetLine {
                line: 2,
                hash: "1111".into(),
                new_text: "B".into(),
            },
        ];
        match resolve_ops(&lines, &Trail::default(), &ops) {
            Err(ResolveError::Conflict(misses)) => assert_eq!(misses.len(), 2),
            _ => panic!("expected both misses collected"),
        }
    }

    #[test]
    fn overlapping_edits_rejected() {
        let lines = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let ops = vec![
            AnchorOp::SetLine {
                line: 2,
                hash: anc(2, "b"),
                new_text: "B".into(),
            },
            AnchorOp::ReplaceLines {
                start_line: 1,
                start_hash: anc(1, "a"),
                end_line: 2,
                end_hash: anc(2, "b"),
                new_text: "X".into(),
            },
        ];
        match resolve_ops(&lines, &Trail::default(), &ops) {
            Err(ResolveError::Invalid(msg)) => assert!(msg.contains("overlapping")),
            _ => panic!("expected overlap rejection"),
        }
    }

    #[test]
    fn out_of_range_line_rejected() {
        let lines = vec!["a".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 5,
            hash: "aa".into(),
            new_text: "x".into(),
        }];
        assert!(matches!(
            resolve_ops(&lines, &Trail::default(), &ops),
            Err(ResolveError::Invalid(_))
        ));
    }

    #[test]
    fn op_input_order_does_not_change_result() {
        // Determinism (#498): a batch validated against one preimage must be a
        // pure function of the *set* of ops — input order is irrelevant because
        // application is sorted bottom-up. Guards against accidental
        // order-sensitivity creeping into resolve/apply.
        let lines: Vec<String> = ["1", "2", "3", "4", "5"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let a = AnchorOp::SetLine {
            line: 1,
            hash: anc(1, "1"),
            new_text: "A\nA2".into(),
        };
        let b = AnchorOp::ReplaceLines {
            start_line: 3,
            start_hash: anc(3, "3"),
            end_line: 4,
            end_hash: anc(4, "4"),
            new_text: "B".into(),
        };
        let c = AnchorOp::InsertAfter {
            line: 5,
            hash: Some(anc(5, "5")),
            new_text: "C".into(),
        };

        let forward = apply_edits(
            lines.clone(),
            resolve_ops(
                &lines,
                &Trail::default(),
                &[a.clone(), b.clone(), c.clone()],
            )
            .ok()
            .unwrap(),
        );
        let reversed = apply_edits(
            lines.clone(),
            resolve_ops(&lines, &Trail::default(), &[c, b, a])
                .ok()
                .unwrap(),
        );
        assert_eq!(forward, reversed);
        assert_eq!(forward, vec!["A", "A2", "2", "B", "5", "C"]);
    }

    #[test]
    fn batch_bottom_up_keeps_line_numbers_valid() {
        // Two independent edits; applying top-down would shift the 2nd. Bottom-up
        // (handled by apply_edits) keeps both correct.
        let lines = vec![
            "1".to_string(),
            "2".to_string(),
            "3".to_string(),
            "4".to_string(),
            "5".to_string(),
        ];
        let ops = vec![
            AnchorOp::ReplaceLines {
                start_line: 1,
                start_hash: anc(1, "1"),
                end_line: 2,
                end_hash: anc(2, "2"),
                new_text: "A".into(), // 2 lines → 1 line (shifts later indices)
            },
            AnchorOp::SetLine {
                line: 5,
                hash: anc(5, "5"),
                new_text: "E".into(),
            },
        ];
        let edits = resolve_ops(&lines, &Trail::default(), &ops).ok().unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["A", "3", "4", "E"]);
    }

    #[test]
    fn set_line_recovers_when_content_shifted_to_a_different_unique_line() {
        // #812: the anchor for "target" was captured when it was line 2 (e.g.
        // from an earlier, separate ctx_patch call that has since inserted a
        // line above it). It now lives at line 3 unchanged — the edit should
        // land there instead of hard-failing.
        let lines = vec![
            "intro".to_string(),
            "filler".to_string(),
            "target".to_string(),
            "tail".to_string(),
        ];
        let ops = vec![AnchorOp::SetLine {
            line: 2, // stale: this used to be "target"'s line
            hash: anc(2, "target"),
            new_text: "TARGET".into(),
        }];
        let edits = resolve_ops(&lines, &moved(&["intro", "target", "tail"], &lines), &ops)
            .ok()
            .unwrap();
        assert_eq!(
            apply_edits(lines, edits),
            vec!["intro", "filler", "TARGET", "tail"]
        );
    }

    #[test]
    fn set_line_recovery_declines_on_ambiguous_duplicate_content() {
        // Two lines share the anchored content — redirecting would be a guess,
        // so this must still report a stale-anchor conflict rather than pick
        // one silently.
        let lines = vec!["same".to_string(), "filler".to_string(), "same".to_string()];
        let ops = vec![AnchorOp::SetLine {
            line: 2, // stale: the second "same" used to be line 2
            hash: anc(2, "same"),
            new_text: "X".into(),
        }];
        match resolve_ops(&lines, &moved(&["same", "same"], &lines), &ops) {
            Err(ResolveError::Conflict(misses)) => assert_eq!(misses.len(), 1),
            _ => panic!("expected a conflict"),
        }
    }

    #[test]
    fn insert_after_recovers_when_anchor_line_shifted() {
        let lines = vec![
            "intro".to_string(),
            "filler".to_string(),
            "anchor".to_string(),
            "tail".to_string(),
        ];
        let ops = vec![AnchorOp::InsertAfter {
            line: 1, // stale: "anchor" used to be line 1
            hash: Some(anc(1, "anchor")),
            new_text: "new".into(),
        }];
        let edits = resolve_ops(&lines, &moved(&["anchor", "tail"], &lines), &ops)
            .ok()
            .unwrap();
        assert_eq!(
            apply_edits(lines, edits),
            vec!["intro", "filler", "anchor", "new", "tail"]
        );
    }

    #[test]
    fn replace_lines_recovers_when_span_shifted_to_a_different_unique_position() {
        // Extends #812 to two-endpoint spans: "start"/"end" were originally
        // lines 1-2 (from an earlier, separate ctx_patch call that has since
        // inserted a line above them). They now live at lines 3-4 unchanged —
        // the edit should land there instead of hard-failing.
        let lines = vec![
            "intro".to_string(),
            "filler".to_string(),
            "start".to_string(),
            "end".to_string(),
            "tail".to_string(),
        ];
        let ops = vec![AnchorOp::ReplaceLines {
            start_line: 1, // stale: "start"/"end" used to be lines 1-2
            start_hash: anc(1, "start"),
            end_line: 2,
            end_hash: anc(2, "end"),
            new_text: "X".into(),
        }];
        let edits = resolve_ops(&lines, &moved(&["start", "end", "tail"], &lines), &ops)
            .ok()
            .unwrap();
        assert_eq!(
            apply_edits(lines, edits),
            vec!["intro", "filler", "X", "tail"]
        );
    }

    #[test]
    fn delete_span_recovers_when_shifted_to_a_different_unique_position() {
        let lines = vec![
            "intro".to_string(),
            "filler".to_string(),
            "start".to_string(),
            "end".to_string(),
            "tail".to_string(),
        ];
        let ops = vec![AnchorOp::Delete {
            start_line: 1, // stale: "start"/"end" used to be lines 1-2
            start_hash: anc(1, "start"),
            end_line: 2,
            end_hash: anc(2, "end"),
        }];
        let edits = resolve_ops(&lines, &moved(&["start", "end", "tail"], &lines), &ops)
            .ok()
            .unwrap();
        assert_eq!(apply_edits(lines, edits), vec!["intro", "filler", "tail"]);
    }

    #[test]
    fn replace_lines_recovery_declines_on_ambiguous_duplicate_span() {
        // The "start"/"end" pair appears twice — redirecting would be a guess,
        // so this must still report a stale-anchor conflict rather than pick
        // one silently.
        let lines = vec![
            "start".to_string(),
            "end".to_string(),
            "filler".to_string(),
            "start".to_string(),
            "end".to_string(),
        ];
        let ops = vec![AnchorOp::ReplaceLines {
            start_line: 3, // stale: the second pair used to be lines 3-4
            start_hash: anc(3, "start"),
            end_line: 4,
            end_hash: anc(4, "end"),
            new_text: "X".into(),
        }];
        let before = ["start", "end", "start", "end"];
        match resolve_ops(&lines, &moved(&before, &lines), &ops) {
            Err(ResolveError::Conflict(misses)) => assert_eq!(misses.len(), 2),
            _ => panic!("expected a conflict"),
        }
    }

    #[test]
    fn replace_lines_recovery_requires_both_endpoints_to_shift_together() {
        // The start hash exists uniquely elsewhere, but not immediately followed
        // by a line matching the end hash at the original span length — this is
        // NOT a "the whole span moved" case, so it must still hard-fail rather
        // than silently redirecting just the start.
        let lines = vec![
            "intro".to_string(),
            "start".to_string(),
            "unrelated".to_string(),
            "end".to_string(),
        ];
        let ops = vec![AnchorOp::ReplaceLines {
            start_line: 1, // stale
            start_hash: anc(1, "start"),
            end_line: 2, // stale
            end_hash: anc(2, "end"),
            new_text: "X".into(),
        }];
        assert!(matches!(
            resolve_ops(&lines, &moved(&["start", "end"], &lines), &ops),
            Err(ResolveError::Conflict(_))
        ));
    }

    /// Lines deleted above the anchored ones leave their old numbers past the
    /// end of the file; they are followed like any other shift.
    #[test]
    fn anchors_past_the_new_end_of_file_are_followed() {
        let before = ["a", "b", "c", "start", "end"];
        let lines = v(&["start", "end"]);
        let trail = moved(&before, &lines);
        let apply = |op: AnchorOp| {
            let edits = resolve_ops(&lines, &trail, &[op]).ok().unwrap();
            apply_edits(lines.clone(), edits)
        };
        assert_eq!(apply(set(5, "end", "END")), ["start", "END"]);
        assert_eq!(
            apply(AnchorOp::InsertAfter {
                line: 4,
                hash: Some(anc(4, "start")),
                new_text: "mid".into(),
            }),
            ["start", "mid", "end"]
        );
        assert_eq!(
            apply(AnchorOp::ReplaceLines {
                start_line: 4,
                start_hash: anc(4, "start"),
                end_line: 5,
                end_hash: anc(5, "end"),
                new_text: "X".into(),
            }),
            ["X"]
        );
        // Without evidence the number is simply out of range.
        assert!(matches!(
            resolve_ops(&lines, &Trail::default(), &[set(5, "end", "END")]),
            Err(ResolveError::Invalid(_))
        ));
    }

    fn assert_conflict(lines: &[String], trail: &Trail, op: AnchorOp) {
        assert!(matches!(
            resolve_ops(lines, trail, &[op]),
            Err(ResolveError::Conflict(_))
        ));
    }

    #[test]
    fn a_hash_that_merely_exists_elsewhere_is_no_reason_to_move() {
        // "target" is unique, but nothing shows it ever stood on line 1.
        let lines = v(&["intro", "filler", "target", "end", "tail"]);
        let none = Trail::default();
        assert_conflict(&lines, &none, set(1, "target", "X"));
        assert_conflict(
            &lines,
            &none,
            AnchorOp::InsertAfter {
                line: 1,
                hash: Some(anc(1, "target")),
                new_text: "X".into(),
            },
        );
        assert_conflict(
            &lines,
            &none,
            AnchorOp::ReplaceLines {
                start_line: 1,
                start_hash: anc(1, "target"),
                end_line: 2,
                end_hash: anc(2, "end"),
                new_text: "X".into(),
            },
        );
        assert_conflict(
            &lines,
            &none,
            AnchorOp::Delete {
                start_line: 1,
                start_hash: anc(1, "target"),
                end_line: 2,
                end_hash: anc(2, "end"),
            },
        );
    }

    #[test]
    fn a_rewritten_line_never_moves_to_its_equal_twin() {
        let before = ["fn a", "same", "}", "fn b", "same", "}"];
        // Line 2 was rewritten, alone or with an insert above it; the only
        // "same" left belongs to fn b.
        for now in [
            v(&["fn a", "new", "}", "fn b", "same", "}"]),
            v(&["use x", "fn a", "new", "}", "fn b", "same", "}"]),
        ] {
            assert_conflict(&now, &moved(&before, &now), set(2, "same", "X"));
        }
    }

    #[test]
    fn a_hash_collision_is_not_followed() {
        // Two different lines with the same 16-bit hash, found by search.
        let mut seen = std::collections::HashMap::new();
        let (one, other) = (0..)
            .map(|i| format!("let v{i} = {i};"))
            .find_map(|line| {
                seen.insert(anchor::line_hash(&line), line.clone())
                    .map(|earlier| (earlier, line))
            })
            .unwrap();
        assert_ne!(one, other);
        let before = ["top", one.as_str(), "mid", other.as_str(), "end"];
        let now = v(&["top", "changed", "mid", &other, "end"]);
        assert_conflict(&now, &moved(&before, &now), set(2, &one, "X"));
    }
}
