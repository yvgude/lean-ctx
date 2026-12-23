// SPDX-License-Identifier: Apache-2.0
//! Where a line went: the evidence behind an anchor redirect (#812).
//!
//! An anchor is `(line, 16-bit hash)`. When the line no longer carries that
//! hash, another line with the same hash proves nothing: it may be an equal
//! line of another function, or a collision. This module remembers the line
//! fingerprints of a file before and after each edit made through lean-ctx, so
//! the edit side can ask the real question: in a version the caller may have
//! read, which line stood at the anchor, and where is that very line now?
//!
//! The same question decides an anchor whose hash still matches in place: after
//! a shift an equal line (`}`, a blank line) can stand at the old number. So the
//! memory also notes which lines of which version each reader was last shown,
//! and freshly shown anchors always hold.
//!
//! Only fingerprints are kept, never text. The memory is process-local and
//! bounded; without evidence the anchor is stale and the caller gets a conflict
//! with fresh anchors.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use lean_ctx::core::hasher;
use lean_ctx_ext::core::anchor::ANCHOR_HASH_LEN;

/// Versions remembered per file.
const MAX_VERSIONS: usize = 32;
/// Files remembered at once; the least recently edited or served goes first.
const MAX_FILES: usize = 256;
/// Fingerprints kept over all files (8 bytes each).
const MAX_FINGERPRINTS: usize = 2_000_000;

/// The first 16 hex digits of the digest whose first 4 are the anchor hash
/// (`anchor::line_hash`), so one value answers "same line?" and "this anchor?".
type Fingerprint = u64;

/// Lines `lo..hi` (0-based) of the older version became `new_len` lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub(crate) lo: usize,
    pub(crate) hi: usize,
    pub(crate) new_len: usize,
}

/// Lines `lo..=hi` (1-based) whose anchors `reader` was shown.
#[derive(Clone)]
struct Served {
    reader: String,
    lo: usize,
    hi: usize,
}

#[derive(Clone)]
struct Version {
    lines: Arc<[Fingerprint]>,
    /// The step to the next version, in ascending order; empty for the newest.
    next: Vec<Hunk>,
    served: Vec<Served>,
}

impl Version {
    /// Whether the 0-based `line` carries the anchor `hash` here.
    fn holds(&self, (line, hash): (usize, &str)) -> bool {
        self.lines.get(line).is_some_and(|l| carries(*l, hash))
    }

    /// The only line with this exact fingerprint; `None` for zero or 2+.
    fn only(&self, wanted: Fingerprint) -> Option<usize> {
        let mut at = (0..self.lines.len()).filter(|i| self.lines[*i] == wanted);
        let first = at.next()?;
        at.next().is_none().then_some(first)
    }
}

/// The remembered versions of one file, oldest first.
#[derive(Clone, Default)]
pub(crate) struct Trail(Vec<Version>);

static TRAILS: Mutex<Vec<(String, Trail)>> = Mutex::new(Vec::new());

fn fingerprint(line: &str) -> Fingerprint {
    let digest = hasher::hash_hex(line.trim_end().as_bytes());
    digest
        .get(..16)
        .and_then(|head| u64::from_str_radix(head, 16).ok())
        .unwrap_or_default()
}

fn carries(line: Fingerprint, hash: &str) -> bool {
    format!("{:04x}", line >> 48).eq_ignore_ascii_case(hash.trim())
}

pub(crate) fn fingerprints<S: AsRef<str>>(lines: &[S]) -> Vec<Fingerprint> {
    lines.iter().map(|l| fingerprint(l.as_ref())).collect()
}

/// The lines that changed between two versions, or `None` when they are equal.
///
/// Every line outside the hunk is provably the same line in both versions if
/// the change was one contiguous edit. Where equal lines make the position of
/// that edit ambiguous (one of two equal neighbours was deleted), all lines it
/// could have been are inside the hunk.
pub(crate) fn changed_region(old: &[Fingerprint], new: &[Fingerprint]) -> Option<Hunk> {
    if old == new {
        return None;
    }
    let shorter = old.len().min(new.len());
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let head = prefix.min(shorter - suffix);
    let tail = suffix.min(shorter - prefix);
    Some(Hunk {
        lo: head,
        hi: old.len() - tail,
        new_len: new.len() - tail - head,
    })
}

/// The line `index` of the older version in the newer one, or `None` when the
/// step rewrote or removed it.
fn step(index: usize, hunks: &[Hunk]) -> Option<usize> {
    let (mut added, mut removed) = (0, 0);
    for hunk in hunks {
        if index < hunk.lo {
            break;
        }
        if index < hunk.hi {
            return None;
        }
        added += hunk.new_len;
        removed += hunk.hi - hunk.lo;
    }
    (index + added).checked_sub(removed)
}

impl Trail {
    fn push(&mut self, lines: &[Fingerprint], hunks: Option<Vec<Hunk>>) {
        if let Some(last) = self.0.last_mut() {
            if *last.lines == *lines {
                return;
            }
            last.next =
                hunks.unwrap_or_else(|| changed_region(&last.lines, lines).into_iter().collect());
        }
        self.0.push(Version {
            lines: lines.into(),
            next: Vec::new(),
            served: Vec::new(),
        });
    }

    fn trim(&mut self) {
        let excess = self.0.len().saturating_sub(MAX_VERSIONS);
        self.0.drain(..excess);
    }

    /// `reader` was shown the anchors of `ranges` (1-based, inclusive) of the
    /// file as it is now.
    fn serve(&mut self, current: &[Fingerprint], reader: &str, ranges: &[(usize, usize)]) {
        self.push(current, None);
        self.trim();
        let Some(newest) = self.0.last_mut() else {
            return;
        };
        for &(mut lo, mut hi) in ranges {
            newest.served.retain(|s| {
                let joins = s.reader == reader && s.lo <= hi + 1 && lo <= s.hi + 1;
                if joins {
                    lo = lo.min(s.lo);
                    hi = hi.max(s.hi);
                }
                !joins
            });
            newest.served.push(Served {
                reader: reader.to_string(),
                lo,
                hi,
            });
        }
    }

    /// This trail with only what `reader` was shown.
    pub(crate) fn seen_by(mut self, reader: &str) -> Self {
        for version in &mut self.0 {
            version.served.retain(|s| s.reader == reader);
        }
        self
    }

    /// Where line `line` of version `at` is in the newest version. A line inside
    /// a rewritten region still counts as the same one when its text is unique
    /// in both versions; an equal line among several does not.
    fn now(&self, at: usize, line: usize) -> Option<usize> {
        let (newest, earlier) = self.0.split_last()?;
        let version = &self.0[at];
        if version.lines == newest.lines {
            return Some(line);
        }
        earlier[at..]
            .iter()
            .try_fold(line, |line, passed| step(line, &passed.next))
            .or_else(|| {
                let text = *version.lines.get(line)?;
                version.only(text)?;
                newest.only(text)
            })
    }

    /// The anchors of one op (0-based line, hash) that hold in the newest
    /// version only because an equal line stands there now, each with the
    /// present position of the line that was meant (`None`: rewritten, removed).
    ///
    /// What the reader was last shown at that number decides. Without such
    /// evidence every remembered version in which the whole op held may be the
    /// one it was built from, so the line must have kept its place in all.
    /// Expects a trail that ends in the file as it is ([`Self::up_to`]).
    pub(crate) fn displaced(&self, anchors: &[(usize, &str)]) -> Vec<(usize, Option<usize>)> {
        let mut moved: Vec<(usize, Option<usize>)> = Vec::new();
        let mut check = |at: usize, line: usize| {
            let now = self.now(at, line);
            if now != Some(line) && moved.iter().all(|(known, _)| *known != line) {
                moved.push((line, now));
            }
        };
        let mut undecided = Vec::new();
        for &(line, hash) in anchors {
            let shown = self
                .0
                .iter()
                .rposition(|v| v.served.iter().any(|s| (s.lo..=s.hi).contains(&(line + 1))));
            match shown {
                Some(at) if self.0[at].holds((line, hash)) => check(at, line),
                _ => undecided.push(line),
            }
        }
        for (at, version) in self.0.iter().enumerate().rev().skip(1) {
            if anchors.iter().all(|anchor| version.holds(*anchor)) {
                for line in &undecided {
                    check(at, *line);
                }
            }
        }
        moved.sort_unstable();
        moved
    }

    /// `before` became `after` through `hunks` (`None`: derive them).
    pub(crate) fn record(
        &mut self,
        before: &[Fingerprint],
        after: &[Fingerprint],
        hunks: Option<Vec<Hunk>>,
    ) {
        if let [.., previous, last] = self.0.as_slice()
            && *previous.lines == *before
            && *last.lines == *after
        {
            return; // the same edit, reported by a second observer
        }
        self.push(before, None);
        self.push(after, hunks);
        self.trim();
    }

    /// This trail continued to the file as it is now. A change nobody recorded
    /// (an editor, another tool) counts as one contiguous edit.
    pub(crate) fn up_to(mut self, current: &[Fingerprint]) -> Self {
        self.push(current, None);
        self
    }

    /// Where the lines named by `anchors` (0-based line, hash) are now.
    ///
    /// Every remembered version in which all anchors held is a version the
    /// caller may have read. All of them must agree on one position; a version
    /// from which a line has since been rewritten or removed is a stale anchor.
    pub(crate) fn locate<const N: usize>(&self, anchors: [(usize, &str); N]) -> Option<[usize; N]> {
        let (_, earlier) = self.0.split_last()?;
        let mut found = None;
        for (at, version) in earlier.iter().enumerate() {
            if !anchors.iter().all(|anchor| version.holds(*anchor)) {
                continue;
            }
            let mut now = anchors.map(|(line, _)| line);
            for line in &mut now {
                for passed in &earlier[at..] {
                    *line = step(*line, &passed.next)?;
                }
            }
            if found.is_some_and(|earlier_answer| earlier_answer != now) {
                return None;
            }
            found = Some(now);
        }
        found
    }

    fn size(&self) -> usize {
        self.0.iter().map(|v| v.lines.len()).sum()
    }
}

fn key(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_string(),
        |resolved| resolved.to_string_lossy().into_owned(),
    )
}

/// The remembered versions of `path`; empty when nothing was recorded.
pub(crate) fn trail(path: &str) -> Trail {
    let key = key(path);
    let trails = TRAILS.lock().unwrap_or_else(PoisonError::into_inner);
    trails
        .iter()
        .find(|(known, _)| *known == key)
        .map(|(_, trail)| trail.clone())
        .unwrap_or_default()
}

/// Remember one edit of `path`.
pub(crate) fn record(
    path: &str,
    before: &[Fingerprint],
    after: &[Fingerprint],
    hunks: Option<Vec<Hunk>>,
) {
    update(path, |trail| trail.record(before, after, hunks));
}

/// Remember that `reader` was shown the anchors of `ranges` (1-based, inclusive)
/// of `path`, whose lines are `current`.
pub(crate) fn serve(path: &str, current: &[Fingerprint], reader: &str, ranges: &[(usize, usize)]) {
    if !ranges.is_empty() {
        update(path, |trail| trail.serve(current, reader, ranges));
    }
}

/// [`serve`] for a tool result: `rows` are the anchors (1-based line, hash) it
/// carries. Notes nothing unless every one of them holds in the file on disk,
/// since a result may be older than the file.
pub(crate) fn serve_rows(path: &str, reader: &str, rows: &[(usize, &str)]) {
    let cap = lean_ctx::core::limits::max_read_bytes() as u64;
    let editable = std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= cap);
    if rows.is_empty() || !editable {
        return;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let current = fingerprints_of(&bytes);
    let holds = |(line, hash): &(usize, &str)| {
        line.checked_sub(1)
            .and_then(|at| current.get(at))
            .is_some_and(|l| carries(*l, hash))
    };
    if !rows.iter().all(holds) {
        return;
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (line, _) in rows {
        match ranges.last_mut() {
            Some((_, hi)) if *line == *hi + 1 => *hi = *line,
            _ => ranges.push((*line, *line)),
        }
    }
    serve(path, &current, reader, &ranges);
}

/// The anchor `<line>:<hash>` at the start of `row` and the rest behind it.
pub(crate) fn parse_anchor(row: &str) -> Option<(usize, &str, &str)> {
    let (line, rest) = row.split_once(':')?;
    let (hash, rest) = rest.split_at_checked(ANCHOR_HASH_LEN)?;
    let hex = hash.bytes().all(|b| b.is_ascii_hexdigit());
    Some((line.parse().ok().filter(|_| hex)?, hash, rest))
}

fn update(path: &str, change: impl FnOnce(&mut Trail)) {
    let key = key(path);
    let mut trails = TRAILS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut trail = trails
        .iter()
        .position(|(known, _)| *known == key)
        .map(|at| trails.remove(at).1)
        .unwrap_or_default();
    change(&mut trail);
    trails.push((key, trail));
    while trails.len() > MAX_FILES
        || trails.iter().map(|(_, t)| t.size()).sum::<usize>() > MAX_FINGERPRINTS
    {
        trails.remove(0);
    }
}

/// Remember an edit another tool made, from the file bytes around its write.
pub(crate) fn record_bytes(path: &str, before: &[u8], after: &[u8]) {
    if before == after || !Path::new(path).is_file() {
        return;
    }
    record(
        path,
        &fingerprints_of(before),
        &fingerprints_of(after),
        None,
    );
}

fn fingerprints_of(bytes: &[u8]) -> Vec<Fingerprint> {
    let text = String::from_utf8_lossy(bytes);
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    fingerprints(&body.lines().collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lean_ctx_ext::core::anchor::line_hash;

    fn fp(lines: &[&str]) -> Vec<Fingerprint> {
        fingerprints(lines)
    }

    #[test]
    fn a_fingerprint_starts_with_the_anchor_hash() {
        for line in ["", "}", "let x = 1;", "trailing  ", "\u{e9}t\u{e9}"] {
            assert!(carries(fingerprint(line), &line_hash(line)), "{line:?}");
        }
        assert!(!carries(fingerprint("a"), &line_hash("b")));
    }

    #[test]
    fn a_deleted_twin_is_never_mistaken_for_its_neighbour() {
        // Which of the two equal lines was deleted cannot be told.
        let (old, new) = (fp(&["a", "x", "x", "b"]), fp(&["a", "x", "b"]));
        let hunk = changed_region(&old, &new).unwrap();
        assert_eq!(
            hunk,
            Hunk {
                lo: 1,
                hi: 3,
                new_len: 1
            }
        );
        let hunks = [hunk];
        assert_eq!(step(0, &hunks), Some(0));
        assert_eq!(step(1, &hunks), None);
        assert_eq!(step(2, &hunks), None);
        assert_eq!(step(3, &hunks), Some(2));
    }

    #[test]
    fn a_line_is_followed_over_several_edits() {
        let mut trail = Trail::default();
        trail.record(&fp(&["a", "b", "c"]), &fp(&["new", "a", "b", "c"]), None);
        trail.record(&fp(&["new", "a", "b", "c"]), &fp(&["new", "b", "c"]), None);
        let now = trail.up_to(&fp(&["top", "new", "b", "c"]));
        assert_eq!(now.locate([(2, &line_hash("c"))]), Some([3]));
        // "a" is gone; no other line may stand in for it.
        assert_eq!(now.locate([(0, &line_hash("a"))]), None);
    }

    #[test]
    fn versions_that_disagree_give_no_answer() {
        // "x" stood on line 1 in both versions, but as two different lines.
        let mut trail = Trail::default();
        let inserted = Hunk {
            lo: 0,
            hi: 0,
            new_len: 1,
        };
        trail.record(
            &fp(&["x", "b"]),
            &fp(&["x", "x", "b"]),
            Some(vec![inserted]),
        );
        let now = trail.up_to(&fp(&["top", "x", "x", "b"]));
        assert_eq!(now.locate([(0, &line_hash("x"))]), None);
        assert_eq!(now.locate([(2, &line_hash("b"))]), Some([3]));
    }

    #[test]
    fn the_memory_is_bounded_per_file() {
        let mut trail = Trail::default();
        let text: Vec<String> = (0..100).map(|i| i.to_string()).collect();
        for pair in text.windows(2) {
            trail.record(&fp(&[&pair[0]]), &fp(&[&pair[1]]), None);
        }
        assert_eq!(trail.0.len(), MAX_VERSIONS);
    }
}
