// SPDX-License-Identifier: Apache-2.0
//! Deterministic elision of repeated paragraphs in prose.
//!
//! The only change made here: a paragraph that is byte-identical to an earlier
//! one is replaced, in its place, by a marker that names the earlier one.
//! Everything else keeps every byte: other paragraphs, headings, blank lines,
//! whitespace and fenced code. A paragraph that is merely similar is a
//! different statement (another port, version or path) and is never removed.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

/// How much of a paragraph the marker quotes to name it.
const OPENING_CHARS: usize = 60;

/// Result of the repeated-paragraph pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternCompression {
    pub compressed: String,
    /// Paragraphs replaced by a marker. `0`: `compressed` is the input.
    pub units_removed: usize,
}

/// The paragraphs read so far, by the opening a marker would quote. `None`:
/// different paragraphs share that opening, so a marker could not name one.
#[derive(Debug, Default)]
pub struct SeenParagraphs(HashMap<String, Option<String>>);

impl SeenParagraphs {
    /// Record `paragraph`; true if exactly this text was recorded before and
    /// its opening names it alone.
    fn repeats(&mut self, paragraph: &str) -> bool {
        match self.0.entry(opening(paragraph)) {
            Entry::Vacant(entry) => {
                entry.insert(Some(paragraph.to_owned()));
                false
            }
            Entry::Occupied(mut entry) => {
                let same = entry.get().as_deref() == Some(paragraph);
                if !same {
                    entry.insert(None);
                }
                same
            }
        }
    }
}

/// Replace paragraphs repeated within `content` by a marker.
pub fn compress_prose_patterns(content: &str) -> PatternCompression {
    elide_repeats(content, &mut SeenParagraphs::default(), |_| true)
}

/// Replace instruction paragraphs that an earlier conversation turn already
/// carried by a marker.
///
/// The caller owns `seen`, so the scope is an individual request pipeline and
/// cannot leak state between requests. Only paragraphs made of imperative
/// lines alone are replaced; ordinary repeated prose stays.
pub fn elide_seen_instructions(content: &str, seen: &mut SeenParagraphs) -> PatternCompression {
    elide_repeats(content, seen, |paragraph| {
        paragraph.lines().all(is_instruction_line)
    })
}

fn elide_repeats(
    content: &str,
    seen: &mut SeenParagraphs,
    eligible: impl Fn(&str) -> bool,
) -> PatternCompression {
    let mut compressed = String::with_capacity(content.len());
    let mut units_removed = 0usize;
    let mut paragraph = String::new();
    let mut open_fence = None;

    let mut flush = |paragraph: &mut String, compressed: &mut String| {
        let body = paragraph.trim_end_matches(['\r', '\n']);
        if !body.is_empty() && seen.repeats(body) && eligible(body) {
            let marker = marker(body);
            // A marker is not worth its place for a short paragraph.
            if marker.len() * 2 <= body.len() {
                compressed.push_str(&marker);
                compressed.push_str(&paragraph[body.len()..]);
                units_removed += 1;
                paragraph.clear();
                return;
            }
        }
        compressed.push_str(paragraph);
        paragraph.clear();
    };

    for line in content.split_inclusive('\n') {
        if let Some(fence) = open_fence {
            compressed.push_str(line);
            if closes_fence(line, fence) {
                open_fence = None;
            }
            continue;
        }
        open_fence = opens_fence(line);
        if open_fence.is_some() || line.trim().is_empty() || is_heading(line) {
            flush(&mut paragraph, &mut compressed);
            compressed.push_str(line);
        } else {
            paragraph.push_str(line);
        }
    }
    flush(&mut paragraph, &mut compressed);

    PatternCompression {
        compressed,
        units_removed,
    }
}

/// A pure function of the paragraph it stands for (#498).
fn marker(paragraph: &str) -> String {
    format!(
        "[lean-ctx: omitted {} characters, identical to the earlier paragraph starting \"{}…\"]",
        paragraph.chars().count(),
        opening(paragraph)
    )
}

fn opening(paragraph: &str) -> String {
    paragraph
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(OPENING_CHARS)
        .collect()
}

/// The fence character and length if `line` opens a code fence.
fn opens_fence(line: &str) -> Option<(char, usize)> {
    let (fence, info) = fence_run(line)?;
    // "```x```" on one line is inline code, not an open fence.
    (fence.0 != '`' || !info.contains('`')).then_some(fence)
}

fn closes_fence(line: &str, open: (char, usize)) -> bool {
    fence_run(line).is_some_and(|((character, length), rest)| {
        character == open.0 && length >= open.1 && rest.trim().is_empty()
    })
}

fn fence_run(line: &str) -> Option<((char, usize), &str)> {
    let trimmed = line.trim_start();
    let character = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = trimmed.trim_start_matches(character);
    let length = trimmed.len() - rest.len();
    (length >= 3).then_some(((character, length), rest))
}

fn is_heading(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ')
}

fn is_instruction_line(line: &str) -> bool {
    let words = line
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    [
        "please ",
        "always ",
        "never ",
        "must ",
        "do not ",
        "remember to ",
        "make sure ",
        "follow ",
    ]
    .iter()
    .any(|prefix| words.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::{SeenParagraphs, compress_prose_patterns, elide_seen_instructions, marker};

    const LONG: &str = "The cache in src/cache.rs v1.2.3 stores normalized keys before lookup, \
        e.g. https://example.com/a?b=c.  Two spaces stay.\nA second line explains why the key \
        format must stay stable between releases, and what happens to old entries when it changes.\n\
        A third line names the owner of the format, who approves every change to it before a release.";

    fn assert_unchanged(source: &str) {
        let result = compress_prose_patterns(source);
        assert_eq!(result.compressed, source);
        assert_eq!(result.units_removed, 0);
    }

    #[test]
    fn text_without_a_repeated_paragraph_is_byte_identical() {
        for source in [
            "See src/main.rs v1.2.3. Done now.",
            "Open https://a.com/x?y=1.2!  Then, e.g. at 10.30 a.m., run it.\r\n\r\n\tTabbed. \n",
            "Voir le fichier config.toml. C'est-à-dire, p. ex. v2.0 ! D'accord ?\n",
            "请看 src/main.rs。然后运行 v1.2.3！好吗？\n\n\n結果は 3.14 です。",
            "- one. two\n- one. two\n\n---\n<!-- note. kept -->\n  indented.  \n",
            "# Dev\nport 80\n\n# Prod\nport 80\n# Dev\nAlways test.\nAlways test.\n",
        ] {
            assert_unchanged(source);
        }
    }

    #[test]
    fn error_detail_and_similar_sentences_are_kept() {
        assert_unchanged(
            "Error: cache write failed. The worker attempted every available fallback and \
             recorded extensive retry diagnostics for each failed filesystem operation. Retry \
             after freeing disk space.",
        );
        assert_unchanged(
            "The staging server listens for incoming connections on port 80. The staging \
             server listens for incoming connections on port 81.",
        );
    }

    #[test]
    fn a_repeated_paragraph_becomes_a_marker_and_the_rest_keeps_its_bytes() {
        let source = format!("Intro v1.2.  \n\n{LONG}\n\n## Again\n{LONG}\r\n\r\nEnd a.b.");
        let result = compress_prose_patterns(&source);
        assert_eq!(
            result.compressed,
            format!(
                "Intro v1.2.  \n\n{LONG}\n\n## Again\n{}\r\n\r\nEnd a.b.",
                marker(LONG)
            )
        );
        assert_eq!(result.units_removed, 1);
        assert_eq!(result, compress_prose_patterns(&source), "deterministic");
    }

    #[test]
    fn paragraphs_that_differ_in_one_character_are_both_kept() {
        assert_unchanged(&format!("{LONG}\n\n{}\n", LONG.replace("1.2.3", "1.2.4")));
        // Same opening, other text: a marker could not say which one it means.
        let other = LONG.replace("old entries", "new entries");
        assert_unchanged(&format!("{LONG}\n\n{other}\n\n{LONG}\n\n{other}\n"));
    }

    #[test]
    fn code_fences_are_byte_preserved() {
        assert_unchanged(&format!(
            "````md\n```\n{LONG}\n```\n\n{LONG}\n````\n~~~\n{LONG}\n\n{LONG}\n"
        ));
    }

    #[test]
    fn instructions_seen_in_an_earlier_turn_become_a_marker() {
        let rules = "Always run the whole test suite before merging into the main branch.\n\
            Never push generated files, and do not edit src/lib.rs v1.2 by hand.\n\
            Please keep the failure output of every run in the final report.\n\
            Make sure that every change of the public schema is reviewed by its owner before a release.\n\
            Do not retry a failed pipeline for the same commit more than once without a stated reason.";
        let mut seen = SeenParagraphs::default();
        let first = format!("{rules}\n\n{LONG}\n");
        let kept = elide_seen_instructions(&first, &mut seen);
        assert_eq!((kept.compressed, kept.units_removed), (first, 0));

        let second = format!("{rules}\n\n{LONG}\n");
        let result = elide_seen_instructions(&second, &mut seen);
        assert_eq!(
            result.compressed,
            format!("{}\n\n{LONG}\n", marker(rules)),
            "ordinary prose stays"
        );
        assert_eq!(result.units_removed, 1);

        // Another case, sign or number is another instruction.
        let changed = rules.replace("v1.2", "v1-2");
        let result = elide_seen_instructions(&changed, &mut seen);
        assert_eq!((result.compressed, result.units_removed), (changed, 0));
    }
}
