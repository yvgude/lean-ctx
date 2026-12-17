// SPDX-License-Identifier: Apache-2.0
//! Section cuts of local prose files for the BM25 index.
//!
//! A markdown file is cut at its headings, like a vault page
//! (`providers::vault_pages::passages`): a section runs from one ATX heading
//! (`#` … `######`, outside a code fence) to the next, and a section longer
//! than [`MAX_SECTION_LINES`] lines or [`MAX_SECTION_BYTES`] bytes is split
//! there, always at a line end. A continued section keeps its heading.
//!
//! Prose never runs the code-symbol detection of the fallback chunker: a
//! sentence starting with "class " or "function " is text, not a block.
//!
//! The cut is a deterministic function of the content (#498): the same text
//! gives the same line ranges and names.

/// A section is split after this many lines (the vault page passage size).
pub(super) const MAX_SECTION_LINES: usize = 40;
/// A section is split before it grows past this many bytes, so a page of
/// very long lines still yields chunks of a useful size.
pub(super) const MAX_SECTION_BYTES: usize = 4096;

/// Markdown files: cut at headings.
pub(super) fn is_markdown(path: &str) -> bool {
    has_extension(path, &["md", "markdown", "mdx"])
}

/// Prose files: no code-symbol detection.
pub(super) fn is_prose(path: &str) -> bool {
    is_markdown(path)
        || has_extension(
            path,
            &["txt", "text", "rst", "org", "adoc", "asciidoc", "tex"],
        )
}

fn has_extension(path: &str, extensions: &[&str]) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

/// One section: 0-based inclusive line range, and the heading it falls under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Section {
    pub start: usize,
    pub end: usize,
    pub heading: Option<String>,
}

/// The text of an ATX heading line, or `None` for any other line.
fn heading_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let text = trimmed[hashes..].strip_prefix([' ', '\t'])?.trim();
    let text = text.trim_end_matches('#').trim_end();
    (!text.is_empty()).then_some(text)
}

fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// The sections of `lines`, in order, blank edge lines trimmed, at most
/// `max_sections` (adjacent sections merged in equal runs past that).
pub(super) fn sections(lines: &[&str], max_sections: usize) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    let mut heading: Option<String> = None;
    let mut start = 0usize;
    let mut bytes = 0usize;
    let mut in_fence = false;
    let close = |out: &mut Vec<Section>, start: usize, end: usize, heading: &Option<String>| {
        let mut a = start;
        let mut b = end;
        while a < b && lines[a].trim().is_empty() {
            a += 1;
        }
        while b > a && lines[b - 1].trim().is_empty() {
            b -= 1;
        }
        if a < b {
            out.push(Section {
                start: a,
                end: b - 1,
                heading: heading.clone(),
            });
        }
    };
    for (i, line) in lines.iter().enumerate() {
        let new_heading = if in_fence { None } else { heading_text(line) };
        let line_bytes = line.len() + 1;
        if let Some(text) = new_heading {
            close(&mut out, start, i, &heading);
            heading = Some(text.to_owned());
            start = i;
            bytes = 0;
        } else if i > start
            && (i - start >= MAX_SECTION_LINES || bytes + line_bytes > MAX_SECTION_BYTES)
        {
            close(&mut out, start, i, &heading);
            start = i;
            bytes = 0;
        }
        bytes += line_bytes;
        if is_fence(line) {
            in_fence = !in_fence;
        }
    }
    close(&mut out, start, lines.len(), &heading);
    merge_to(out, max_sections.max(1))
}

/// Merges adjacent sections in runs of equal length so at most `max` remain;
/// a run keeps the heading of its first section.
fn merge_to(sections: Vec<Section>, max: usize) -> Vec<Section> {
    if sections.len() <= max {
        return sections;
    }
    let per = sections.len().div_ceil(max);
    sections
        .chunks(per)
        .map(|run| Section {
            start: run[0].start,
            end: run[run.len() - 1].end,
            heading: run[0].heading.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(text: &str) -> Vec<Section> {
        let lines: Vec<&str> = text.lines().collect();
        sections(&lines, 1024)
    }

    #[test]
    fn splits_at_headings_and_keeps_the_title_section() {
        let got = cut("# Title\nintro\n\n## A\none\n\n## B\ntwo\n");
        assert_eq!(
            got,
            vec![
                Section {
                    start: 0,
                    end: 1,
                    heading: Some("Title".into())
                },
                Section {
                    start: 3,
                    end: 4,
                    heading: Some("A".into())
                },
                Section {
                    start: 6,
                    end: 7,
                    heading: Some("B".into())
                },
            ]
        );
    }

    #[test]
    fn heading_inside_a_fence_does_not_split() {
        let got = cut("## Code\n```sh\n# comment\n```\nafter\n~~~\n# x\n~~~\n");
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].start, got[0].end), (0, 7));
    }

    #[test]
    fn long_section_splits_every_forty_lines_and_keeps_its_heading() {
        let mut text = String::from("## Long\n");
        for i in 0..100 {
            text.push_str(&format!("line {i}\n"));
        }
        let got = cut(&text);
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].start, got[0].end), (0, 39));
        assert_eq!((got[1].start, got[1].end), (40, 79));
        assert_eq!((got[2].start, got[2].end), (80, 100));
        assert!(got.iter().all(|s| s.heading.as_deref() == Some("Long")));
    }

    #[test]
    fn long_lines_split_by_bytes() {
        let line = "word ".repeat(200);
        let text = format!("{line}\n{line}\n{line}\n{line}\n{line}\n");
        let got = cut(&text);
        assert!(got.len() >= 2, "{got:?}");
        for s in &got {
            let bytes: usize = text.lines().collect::<Vec<_>>()[s.start..=s.end]
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            assert!(bytes <= MAX_SECTION_BYTES || s.start == s.end);
        }
    }

    #[test]
    fn not_a_heading() {
        assert_eq!(heading_text("#hashtag"), None);
        assert_eq!(heading_text("####### seven"), None);
        assert_eq!(heading_text("#   "), None);
        assert_eq!(heading_text("## Closed ##"), Some("Closed"));
    }

    #[test]
    fn merges_past_the_cap_in_equal_runs() {
        let text = (0..10)
            .map(|i| format!("# H{i}\nbody\n"))
            .collect::<Vec<_>>()
            .concat();
        let lines: Vec<&str> = text.lines().collect();
        let got = sections(&lines, 4);
        assert_eq!(got.len(), 4);
        assert_eq!(
            got[0],
            Section {
                start: 0,
                end: 5,
                heading: Some("H0".into())
            }
        );
        assert_eq!(got[3].end, 19);
    }

    #[test]
    fn prose_and_markdown_extensions() {
        assert!(is_markdown("docs/a.MD"));
        assert!(is_prose("notes.txt"));
        assert!(!is_prose("src/main.rs"));
        assert!(!is_markdown("notes.txt"));
    }
}
