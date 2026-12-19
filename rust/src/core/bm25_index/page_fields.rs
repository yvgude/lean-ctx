// SPDX-License-Identifier: Apache-2.0
//! The frontmatter `title` and `description` of a markdown page, and the
//! search boost they give it.
//!
//! A knowledge page ("brain") opens with a YAML frontmatter block that names
//! the page (`title`) and says in one line what it holds (`description`).
//! Those two lines say what the page is about better than any passage of its
//! body, but in the index they are a few words of a whole first section. The
//! index keeps them per page ([`PageFields`], taken from the first chunk of a
//! markdown file before its stored content is cut to a snippet), and a search
//! may weigh a match in them on top of the passage score:
//!
//! - BM25: the page's best-ranked chunk gains `weight × field score`, where the
//!   field score is the BM25 term score of the query terms in the title and
//!   description (idf of the ranking's own corpus, term frequency saturated);
//! - dense: the page's best-ranked chunk scores the larger of its own
//!   similarity and `weight × similarity(query, title + description)`.
//!
//! Each weight comes from `LEAN_CTX_SEARCH_TITLE_BOOST_BM25` /
//! `LEAN_CTX_SEARCH_TITLE_BOOST_DENSE` (a number, `on` or `off`) or else
//! `[search] title_boost_bm25` / `title_boost_dense`. A weight of 0 (the
//! default) leaves every ranking exactly as without the boost: nothing is
//! scored, nothing is re-sorted.
//!
//! Parsing is deliberately small and never fails: only top-level
//! `title:`/`description:` keys of a block that opens on the first line with
//! `---` and closes with `---` or `...` are read; plain, single- and
//! double-quoted scalars and `|`/`>` block scalars are understood. Anything
//! else (no block, no closing line, other keys) yields no fields. The result
//! is a pure function of the text (#498).

use serde::{Deserialize, Serialize};

use super::CodeChunk;

/// Env override of `[search] title_boost_bm25`.
pub const TITLE_BOOST_BM25_ENV: &str = "LEAN_CTX_SEARCH_TITLE_BOOST_BM25";
/// Env override of `[search] title_boost_dense`.
pub const TITLE_BOOST_DENSE_ENV: &str = "LEAN_CTX_SEARCH_TITLE_BOOST_DENSE";

/// `[search]` schema rows of the two weights: key, env override, description
/// (`config::schema`). The bm25 row first, then the dense one.
pub const TITLE_BOOST_KEYS: [(&str, &str, &str); 2] = [
    (
        "title_boost_bm25",
        TITLE_BOOST_BM25_ENV,
        "Weight of a query match in a markdown page's frontmatter title and description in ctx_search action=semantic BM25 ranking: the page's best chunk gains weight × the BM25 score of the query terms in those two fields. 0 keeps the ranking without it. The env value (a number, on or off) wins.",
    ),
    (
        "title_boost_dense",
        TITLE_BOOST_DENSE_ENV,
        "Weight of the similarity between the query and a markdown page's frontmatter title and description in ctx_search action=semantic dense ranking: the page's best chunk scores the larger of its own similarity and weight × that one. 0 keeps the ranking without it. The env value (a number, on or off) wins.",
    ),
];

/// Default of `[search] title_boost_bm25`: off. Measured on a 166-query
/// knowledge-page set (German, colloquial and German/English cross-language
/// questions, bm25 + dense merged), every BM25 weight tried (0.5, 2, 4) moved
/// cross-language questions off rank 1, so the lexical ranking stays as it was.
pub const DEFAULT_TITLE_BOOST_BM25: f64 = 0.0;
/// Default of `[search] title_boost_dense`: 1.0, i.e. a page's best chunk
/// scores the larger of its own similarity and the title/description one.
/// On the same set 1.0 gained three rank-1 answers and lost none in any
/// category; 0.9 gained one, while 1.1 and 1.2 already lost answers.
pub const DEFAULT_TITLE_BOOST_DENSE: f64 = 1.0;

/// The weight `on` (env) stands for.
const ON_WEIGHT: f64 = 1.0;
/// Weights are clamped to this; a larger one would only drown the passage score.
const MAX_WEIGHT: f64 = 100.0;
/// A frontmatter block longer than this is not read.
const MAX_FRONTMATTER_LINES: usize = 200;
/// Each field keeps at most this many characters.
const MAX_FIELD_CHARS: usize = 512;

/// The frontmatter `title` and `description` of one markdown page; either
/// may be empty, never both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageFields {
    pub title: String,
    pub description: String,
}

impl PageFields {
    /// The text the fields are scored (and embedded) as: title, then
    /// description, one per line.
    pub fn text(&self) -> String {
        match (self.title.is_empty(), self.description.is_empty()) {
            (false, false) => format!("{}\n{}", self.title, self.description),
            (false, true) => self.title.clone(),
            _ => self.description.clone(),
        }
    }
}

/// The page fields carried by `chunk`: only the first chunk (line 1) of a
/// markdown file, read from its full content.
pub(super) fn from_chunk(chunk: &CodeChunk) -> Option<PageFields> {
    if !opens_file(chunk.start_line) || !super::markdown::is_markdown(&chunk.file_path) {
        return None;
    }
    parse_frontmatter(&chunk.content)
}

/// Whether a chunk starting at `start_line` opens its file. Chunk lines are
/// 1-based (`chunking`); 0 is accepted for chunks built without a line.
pub(super) fn opens_file(start_line: usize) -> bool {
    start_line <= 1
}

/// The `title` and `description` of the frontmatter block `text` opens with,
/// or `None` without a well-formed block or when both are empty.
pub fn parse_frontmatter(text: &str) -> Option<PageFields> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut block: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines.take(MAX_FRONTMATTER_LINES) {
        let end = line.trim_end();
        if end == "---" || end == "..." {
            closed = true;
            break;
        }
        block.push(line);
    }
    if !closed {
        return None;
    }
    let fields = PageFields {
        title: field(&block, "title").unwrap_or_default(),
        description: field(&block, "description").unwrap_or_default(),
    };
    (!fields.title.is_empty() || !fields.description.is_empty()).then_some(fields)
}

/// The value of the first top-level `key:` of `block`, unquoted and folded to
/// one line.
fn field(block: &[&str], key: &str) -> Option<String> {
    for (at, line) in block.iter().enumerate() {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        // `titles:` is another key; `title :` is this one.
        let Some(value) = rest.trim_start_matches([' ', '\t']).strip_prefix(':') else {
            continue;
        };
        let value = value.trim();
        // A trailing comment after a plain scalar is not part of it.
        let value = if value.starts_with(['"', '\'']) {
            value
        } else {
            value.split_once(" #").map_or(value, |(v, _)| v).trim_end()
        };
        let folded = if value.is_empty() || is_block_indicator(value) {
            continuation(&block[at + 1..])
        } else {
            unquote(value)
        };
        let folded = collapse_whitespace(&folded);
        return Some(folded.chars().take(MAX_FIELD_CHARS).collect());
    }
    None
}

/// `|`, `>`, with an optional chomping (`-`, `+`) and indentation digit.
fn is_block_indicator(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some('|' | '>'))
        && chars.all(|c| c == '-' || c == '+' || c.is_ascii_digit())
}

/// The indented lines following a key, joined with spaces.
fn continuation(rest: &[&str]) -> String {
    rest.iter()
        .take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t']))
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    value.to_owned()
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A weight setting: a non-negative number, `on`/`true` ([`ON_WEIGHT`]) or
/// `off`/`false`/empty (0). Anything else is `None` (ignored).
fn parse_weight(value: &str) -> Option<f64> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "off" | "false" | "no" => Some(0.0),
        "on" | "true" | "yes" => Some(ON_WEIGHT),
        number => number.parse::<f64>().ok().map(clamp_weight),
    }
}

fn clamp_weight(weight: f64) -> f64 {
    if weight.is_finite() && weight > 0.0 {
        weight.min(MAX_WEIGHT)
    } else {
        0.0
    }
}

/// The environment value when set and readable, else the configured one.
fn resolve(env: Option<&str>, configured: f64) -> f64 {
    env.and_then(parse_weight)
        .unwrap_or_else(|| clamp_weight(configured))
}

/// The BM25 title/description weight of this search (0: off).
pub fn bm25_weight() -> f64 {
    resolve(
        std::env::var(TITLE_BOOST_BM25_ENV).ok().as_deref(),
        crate::core::config::Config::load_arc()
            .search
            .title_boost_bm25,
    )
}

/// The dense title/description weight of this search (0: off).
pub fn dense_weight() -> f64 {
    resolve(
        std::env::var(TITLE_BOOST_DENSE_ENV).ok().as_deref(),
        crate::core::config::Config::load_arc()
            .search
            .title_boost_dense,
    )
}

/// BM25 score of the query terms `term_idf` (index term, idf; distinct) in
/// the title and description `fields`: Σ idf · tf(k1+1)/(tf+k1). The fields
/// are a few words, so there is no length normalisation.
pub(super) fn field_score(fields: &PageFields, term_idf: &[(String, f64)]) -> f64 {
    let terms: Vec<String> = super::chunking::index_terms(&fields.text())
        .into_iter()
        .map(|term| term.to_lowercase())
        .collect();
    term_idf
        .iter()
        .map(|(term, idf)| {
            let tf = terms.iter().filter(|t| *t == term).count() as f64;
            if tf == 0.0 {
                0.0
            } else {
                idf * tf * (super::BM25_K1 + 1.0) / (tf + super::BM25_K1)
            }
        })
        .sum()
}

impl super::BM25Index {
    /// Adds `weight × field score` (`field_score`) to the
    /// best-ranked chunk of each page whose title or description holds a
    /// query term, then sorts again. Weight 0 changes nothing.
    pub(super) fn boost_page_fields(
        &self,
        results: &mut [super::SearchResult],
        term_idf: &[(String, f64)],
        weight: f64,
    ) {
        if weight <= 0.0 || self.page_fields.is_empty() || term_idf.is_empty() {
            return;
        }
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut boosted = false;
        for result in results.iter_mut() {
            let Some((page, fields)) = self.page_fields.get_key_value(&result.file_path) else {
                continue;
            };
            if !seen.insert(page.as_str()) {
                continue;
            }
            let score = field_score(fields, term_idf);
            if score > 0.0 {
                result.score += weight * score;
                boosted = true;
            }
        }
        if boosted {
            super::sort_ranked(results);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(title: &str, description: &str) -> Option<PageFields> {
        Some(PageFields {
            title: title.into(),
            description: description.into(),
        })
    }

    #[test]
    fn reads_title_and_description() {
        let text = "---\nid: kunde.a\ntitle: Gemeinde Lindenau\nstatus: active\n\
                    description: Gemeindeverwaltung mit Online-Schalter\n---\n\n# Body\n";
        assert_eq!(
            parse_frontmatter(text),
            fields(
                "Gemeinde Lindenau",
                "Gemeindeverwaltung mit Online-Schalter"
            )
        );
    }

    #[test]
    fn one_field_is_enough() {
        assert_eq!(
            parse_frontmatter("---\ntitle: Only\n---\n"),
            fields("Only", "")
        );
        assert_eq!(
            parse_frontmatter("---\ndescription: Just this\n...\nbody"),
            fields("", "Just this")
        );
    }

    #[test]
    fn quoted_block_and_commented_values() {
        let text = "---\ntitle: \"Say \\\"hi\\\"\"\ndescription: >-\n  folded\n  over lines\n\
                    other: x\n---\n";
        assert_eq!(
            parse_frontmatter(text),
            fields("Say \"hi\"", "folded over lines")
        );
        assert_eq!(
            parse_frontmatter("---\ntitle: 'It''s' \ndescription: plain # note\n---\n"),
            fields("It's", "plain")
        );
    }

    #[test]
    fn missing_or_malformed_frontmatter_yields_nothing() {
        // No block at all.
        assert_eq!(parse_frontmatter("# Title\ntitle: not frontmatter\n"), None);
        // Not on the first line.
        assert_eq!(parse_frontmatter("\n---\ntitle: late\n---\n"), None);
        // Never closed.
        assert_eq!(parse_frontmatter("---\ntitle: open\nbody\n"), None);
        // Neither key, or both empty.
        assert_eq!(parse_frontmatter("---\nid: x\n---\n"), None);
        assert_eq!(
            parse_frontmatter("---\ntitle:\ndescription: \"\"\n---\n"),
            None
        );
        // Nested keys and look-alike keys are not the page's.
        assert_eq!(
            parse_frontmatter("---\nmeta:\n  title: nested\ntitles: x\n---\n"),
            None
        );
        assert_eq!(parse_frontmatter(""), None);
    }

    #[test]
    fn long_values_are_capped() {
        let long = "word ".repeat(400);
        let got = parse_frontmatter(&format!("---\ntitle: {long}\n---\n")).unwrap();
        assert_eq!(got.title.chars().count(), MAX_FIELD_CHARS);
    }

    #[test]
    fn only_the_first_chunk_of_a_markdown_file_carries_fields() {
        let chunk = |path: &str, start: usize| CodeChunk {
            file_path: path.into(),
            symbol_name: "s".into(),
            kind: super::super::ChunkKind::Other,
            start_line: start,
            end_line: start + 3,
            content: "---\ntitle: T\n---\n".into(),
            tokens: Vec::new(),
            token_count: 0,
            input_origin: None,
        };
        assert_eq!(from_chunk(&chunk("a/index.md", 0)), fields("T", ""));
        // Chunker lines are 1-based: the first section starts at line 1.
        assert_eq!(from_chunk(&chunk("a/index.md", 1)), fields("T", ""));
        assert_eq!(from_chunk(&chunk("a/index.md", 2)), None);
        assert_eq!(from_chunk(&chunk("a/index.md", 4)), None);
        assert_eq!(from_chunk(&chunk("src/config.rs", 0)), None);
        assert_eq!(from_chunk(&chunk("notes.txt", 0)), None);
        assert_eq!(from_chunk(&chunk("deploy.yaml", 0)), None);
    }

    #[test]
    fn weights_parse_and_clamp() {
        assert_eq!(resolve(None, 0.0), 0.0);
        assert_eq!(resolve(None, 2.5), 2.5);
        assert_eq!(resolve(None, -1.0), 0.0);
        assert_eq!(resolve(None, f64::NAN), 0.0);
        assert_eq!(resolve(Some("off"), 3.0), 0.0);
        assert_eq!(resolve(Some(""), 3.0), 0.0);
        assert_eq!(resolve(Some("on"), 0.0), ON_WEIGHT);
        assert_eq!(resolve(Some(" 0.75 "), 0.0), 0.75);
        assert_eq!(resolve(Some("1e9"), 0.0), MAX_WEIGHT);
        // Unreadable: the configured weight stays.
        assert_eq!(resolve(Some("lots"), 1.5), 1.5);
    }

    #[test]
    fn field_score_counts_matching_terms_once_per_query_term() {
        let page = PageFields {
            title: "Deploy Freeze".into(),
            description: "When nothing ships".into(),
        };
        let idf = vec![("deploy".to_owned(), 2.0), ("absent".to_owned(), 5.0)];
        let score = field_score(&page, &idf);
        // tf 1: idf · (k1+1)/(1+k1) = idf.
        assert!((score - 2.0).abs() < 1e-9, "{score}");
        assert_eq!(field_score(&page, &[]), 0.0);
    }

    /// Two pages: `a` names the topic only in its body, `b` only in its
    /// frontmatter title. Snippet-cut chunks (`add_chunk`) keep the fields.
    fn two_page_index() -> super::super::BM25Index {
        let mut index = super::super::BM25Index::new();
        let page = |path: &str, content: &str| CodeChunk {
            file_path: path.into(),
            symbol_name: path.into(),
            kind: super::super::ChunkKind::Other,
            start_line: 0,
            end_line: content.lines().count(),
            content: content.into(),
            tokens: Vec::new(),
            token_count: 0,
            input_origin: None,
        };
        index.add_chunk(page(
            "a/index.md",
            "---\ntitle: Office hours\ndescription: When the desk is open\n---\n\n\
             # Office hours\n\nOpen daily. Bring your parking permit for the garage.\n\
             Parking permit renewals are handled at the desk.\n\
             A parking permit is checked at the gate.\n",
        ));
        index.add_chunk(page(
            "b/index.md",
            "---\ntitle: Parking permit\ndescription: How residents apply for one\n---\n\n\
             # Apply\n\nFill in the form and pay the fee online.\n",
        ));
        // Unrelated pages give the query terms a realistic (rare) idf.
        for topic in ["Holidays", "Lunch menu", "Printer setup", "Wifi access"] {
            let path = format!("{}/index.md", topic.to_lowercase().replace(' ', "-"));
            index.add_chunk(page(
                &path,
                &format!("---\ntitle: {topic}\n---\n\n# {topic}\n\nAsk the front desk.\n"),
            ));
        }
        index.finalize();
        index
    }

    fn ranked_paths(index: &super::super::BM25Index, weight: f64) -> Vec<(String, String)> {
        index
            .rank_with_title_weight("parking permit", None, weight)
            .into_iter()
            .map(|r| (r.file_path, format!("{:.6}", r.score)))
            .collect()
    }

    #[test]
    fn index_keeps_fields_past_snippet_cut() {
        let index = two_page_index();
        assert_eq!(index.page_fields.len(), 6);
        assert_eq!(index.page_fields["b/index.md"].title, "Parking permit");
    }

    #[test]
    fn weight_zero_is_the_plain_ranking() {
        let index = two_page_index();
        let plain = ranked_paths(&index, 0.0);
        let mut without_fields = two_page_index();
        without_fields.page_fields.clear();
        assert_eq!(plain, ranked_paths(&without_fields, 0.0));
        assert_eq!(plain, ranked_paths(&without_fields, 3.0));
        assert_eq!(plain[0].0, "a/index.md", "{plain:?}");
    }

    #[test]
    fn positive_weight_ranks_title_match_first() {
        let index = two_page_index();
        // `a` repeats the query three times in its body; a weight of 2
        // lifts the page whose title is the query above it.
        let boosted = ranked_paths(&index, 2.0);
        assert_eq!(boosted[0].0, "b/index.md", "{boosted:?}");
        // Deterministic (#498): the same input ranks the same.
        assert_eq!(boosted, ranked_paths(&index, 2.0));
    }
}
