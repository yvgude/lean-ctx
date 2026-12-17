// SPDX-License-Identifier: Apache-2.0
//! Glossary query expansion for vault pages.
//!
//! A vault may hold a glossary page: a slug segment starting with `glossar`
//! (`gts/<instance>/glossar/…`, `…/glossary`, a GTS brain of category
//! `glossar`). Its synonym lines let a query in one word find a passage
//! written in another ("Urlaub" finds "Ferien").
//!
//! Only admitted text expands a query: the glossary passages are the stored
//! chunks of the index the search runs on that carry the wiki origin the
//! store admission recorded (`InputKind::Wiki`; a chunk of unknown origin is
//! not read), and each one passes the index's serve-time gate first (`admits_unserved`: the decision delivers nothing,
//! so the origin ledger stays untouched). The expansion is deterministic
//! (#498: groups sorted, terms in a fixed order) and bounded
//! ([`MAX_ADDED_TERMS`]); its terms never appear in the output.
//!
//! Lines read as synonym groups (markdown list markers, bold and code marks
//! stripped):
//! - `Urlaub = Ferien, Freitage` (also `:`, `→`, `->`, `⇒`, `=>`, `↔`, `<->`, `⇔`);
//! - a table row `| Urlaub | Ferien, Freitage |` (separator and header rows skipped);
//! - `Synonyme: Ferien, Freitage` under a heading `## Urlaub`.
//!
//! A term is at most three words (`MAX_TERM_WORDS`): a definition ("Urlaub: Die
//! bezahlte Abwesenheit vom Arbeitsplatz") is not a synonym and is skipped.
//!
//! A project may also name a local glossary file (`[search] glossary =
//! "<path relative to the project root>"`, or `LEAN_CTX_GLOSSARY`, which
//! wins). It is read like any project file: through the rooted admitted
//! reader (path jail inside the project root, project policy and gateway on
//! the original); a missing, refused or out-of-root file expands nothing.
//! Its groups join the vault glossary's under the same order and cap.

use std::collections::BTreeSet;
use std::path::{Component, Path};

use crate::core::bm25_index::{BM25Index, CodeChunk, tokenize};
use crate::core::context_admission::origin::InputKind;

/// At most this many terms are added to one query.
pub const MAX_ADDED_TERMS: usize = 8;
/// A synonym of more words than this is a definition, not a term.
const MAX_TERM_WORDS: usize = 3;
/// Longer than this (in chars) is a sentence, not a term.
const MAX_TERM_CHARS: usize = 48;
/// At most this many glossary passages are read for one query.
const MAX_GLOSSARY_CHUNKS: usize = 256;
/// A local glossary file larger than this is not read.
const MAX_LOCAL_GLOSSARY_BYTES: usize = 256 * 1024;
/// Overrides `[search] glossary`; set and empty turns the local glossary off.
pub const GLOSSARY_ENV: &str = "LEAN_CTX_GLOSSARY";
/// The tool the local glossary file is read for.
const GLOSSARY_TOOL: &str = "ctx_search";

/// Left sides that introduce synonyms of the section heading.
const SYNONYM_KEYS: &[&str] = &[
    "synonym",
    "synonyme",
    "synonyms",
    "alias",
    "aliase",
    "aliases",
    "auch",
    "also",
    "siehe auch",
    "see also",
    "andere begriffe",
    "other terms",
];

/// Mapping separators, longest first so `<->` is not read as `->`.
const SEPARATORS: &[&str] = &["<->", "->", "=>", "↔", "⇔", "→", "⇒", "=", ":"];

/// The query with the glossary synonyms of its words appended, or `None`
/// when no admitted glossary passage of `index` maps any of its words.
#[must_use]
pub fn expand_query(index: &BM25Index, query: &str) -> Option<String> {
    expand_with(vault_groups(index), query)
}

/// [`expand_query`] with the groups of the project's local glossary file
/// (`[search] glossary`, `LEAN_CTX_GLOSSARY`) added to the vault's.
#[must_use]
pub fn expand_query_with_local(index: &BM25Index, root: &Path, query: &str) -> Option<String> {
    let mut groups = vault_groups(index);
    let configured = crate::core::config::Config::load().search.glossary;
    let setting = local_glossary_setting(std::env::var(GLOSSARY_ENV).ok(), configured);
    if let Some(relative) = setting {
        groups.extend(local_groups(root, &relative));
    }
    expand_with(groups, query)
}

fn expand_with(groups: BTreeSet<Vec<String>>, query: &str) -> Option<String> {
    let groups: Vec<Vec<String>> = groups.into_iter().collect();
    let added = expansion(&groups, query);
    (!added.is_empty()).then(|| format!("{query} {}", added.join(" ")))
}

/// The synonym groups of the admitted glossary passages of `index`.
fn vault_groups(index: &BM25Index) -> BTreeSet<Vec<String>> {
    let mut gate = index.source_gate();
    let mut groups = BTreeSet::new();
    let glossary = index
        .chunks
        .iter()
        .filter(|chunk| is_glossary_chunk(chunk) && admitted_as_wiki(chunk))
        .take(MAX_GLOSSARY_CHUNKS);
    for chunk in glossary {
        let admitted = gate
            .as_mut()
            .is_none_or(|gate| gate.admits_unserved(&chunk.file_path, &chunk.content));
        if admitted {
            groups.extend(synonym_groups(&chunk.content));
        }
    }
    groups
}

/// The local glossary path: the environment value when set (empty turns it
/// off), else the configured one; `None` when neither names a file.
pub(crate) fn local_glossary_setting(
    env: Option<String>,
    configured: Option<String>,
) -> Option<String> {
    let value = env.or(configured)?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The synonym groups of the local glossary file `relative` under `root`.
/// Only a relative path that stays inside the root is read, and only
/// through the rooted admitted reader; anything else gives no groups.
pub(crate) fn local_groups(root: &Path, relative: &str) -> Vec<Vec<String>> {
    let path = Path::new(relative);
    let inside = path
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if !inside || path.as_os_str().is_empty() {
        return Vec::new();
    }
    let root_text = root.to_string_lossy();
    let full = root.join(path);
    let mut remaining = MAX_LOCAL_GLOSSARY_BYTES;
    let read = crate::core::admitted_sources::read(
        &full.to_string_lossy(),
        &root_text,
        GLOSSARY_TOOL,
        &mut remaining,
    );
    read.text().map(synonym_groups).unwrap_or_default()
}

/// Whether `chunk` is a passage of a glossary page: a `vault://` page whose
/// slug has a segment starting with `glossar` (glossar, glossary, glossare).
pub(crate) fn is_glossary_chunk(chunk: &CodeChunk) -> bool {
    let Some(rest) = chunk.file_path.strip_prefix("vault://") else {
        return false;
    };
    let Some((_, slug)) = rest.split_once("/pages/") else {
        return false;
    };
    let slug = slug.split_once('#').map_or(slug, |(slug, _)| slug);
    slug.split('/')
        .any(|segment| segment.to_lowercase().starts_with("glossar"))
}

/// Whether the store admitted `chunk` as wiki input (a vault page passage).
fn admitted_as_wiki(chunk: &CodeChunk) -> bool {
    chunk
        .input_origin
        .as_ref()
        .is_some_and(|origin| origin.kind == InputKind::Wiki)
}

/// The terms to add for `query`: for each query word in order, the other
/// terms of every group that word belongs to, skipping words the query
/// already has, at most [`MAX_ADDED_TERMS`].
pub(crate) fn expansion(groups: &[Vec<String>], query: &str) -> Vec<String> {
    let words: Vec<String> = tokenize(query).iter().map(|t| t.to_lowercase()).collect();
    let present: BTreeSet<&str> = words.iter().map(String::as_str).collect();
    let mut added: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for word in &words {
        for group in groups {
            if !group.iter().any(|term| term_matches(term, &present, word)) {
                continue;
            }
            for term in group {
                for token in tokenize(term) {
                    let token = token.to_lowercase();
                    if present.contains(token.as_str()) || !seen.insert(token.clone()) {
                        continue;
                    }
                    added.push(token);
                    if added.len() == MAX_ADDED_TERMS {
                        return added;
                    }
                }
            }
        }
    }
    added
}

/// A term matches when it contains `word` and all of its words are in the
/// query (a multi-word term needs every word).
fn term_matches(term: &str, present: &BTreeSet<&str>, word: &str) -> bool {
    let tokens: Vec<String> = tokenize(term).iter().map(|t| t.to_lowercase()).collect();
    tokens.iter().any(|t| t == word) && tokens.iter().all(|t| present.contains(t.as_str()))
}

/// The synonym groups of one passage, each sorted and of at least two terms.
pub(crate) fn synonym_groups(text: &str) -> Vec<Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut groups = Vec::new();
    let mut heading: Option<String> = None;
    for (i, raw) in lines.iter().enumerate() {
        let line = raw.trim();
        if let Some(h) = heading_of(line) {
            heading = term(&h);
            continue;
        }
        let terms = if line.starts_with('|') {
            let next_is_separator = lines.get(i + 1).is_some_and(|l| is_table_separator(l));
            if is_table_separator(line) || next_is_separator {
                continue;
            }
            table_row(line)
        } else {
            mapping_line(strip_marks(line).as_str(), heading.as_deref())
        };
        let group: BTreeSet<String> = terms.into_iter().collect();
        if group.len() >= 2 {
            groups.push(group.into_iter().collect());
        }
    }
    groups
}

fn heading_of(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    let rest = line[hashes..].strip_prefix(' ')?;
    ((1..=6).contains(&hashes) && !rest.trim().is_empty()).then(|| rest.trim().to_owned())
}

fn is_table_separator(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('|')
        && line.contains('-')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

/// The terms of every cell of a table row; a cell holding a definition
/// contributes nothing.
fn table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .flat_map(|cell| split_terms(&strip_marks(cell)))
        .collect()
}

/// `left <sep> right[, right…]`; a synonym key on the left maps the right
/// side to the section heading.
fn mapping_line(line: &str, heading: Option<&str>) -> Vec<String> {
    let Some((left, right)) = split_mapping(line) else {
        return Vec::new();
    };
    let rights = split_terms(right);
    if rights.is_empty() {
        return Vec::new();
    }
    let key = left.trim().to_lowercase();
    let head = if SYNONYM_KEYS.contains(&key.as_str()) {
        heading.map(str::to_owned)
    } else {
        term(left)
    };
    let Some(head) = head else {
        return Vec::new();
    };
    std::iter::once(head).chain(rights).collect()
}

/// Splits at the earliest separator (the longest at one position).
fn split_mapping(line: &str) -> Option<(&str, &str)> {
    let (at, sep) = SEPARATORS
        .iter()
        .filter_map(|sep| line.find(sep).map(|at| (at, *sep)))
        .min_by_key(|(at, sep)| (*at, std::cmp::Reverse(sep.len())))?;
    // `https://…` is a link, not a mapping.
    if sep == ":" && line[at..].starts_with("://") {
        return None;
    }
    Some((&line[..at], &line[at + sep.len()..]))
}

fn split_terms(text: &str) -> Vec<String> {
    text.split([',', ';', '/']).filter_map(term).collect()
}

/// One normalised term (lowercase, edge punctuation trimmed), or `None`
/// for an empty one or a definition (too many words or chars).
fn term(text: &str) -> Option<String> {
    let trimmed = text
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    let words = trimmed.split_whitespace().count();
    ((1..=MAX_TERM_WORDS).contains(&words)
        && trimmed.chars().count() <= MAX_TERM_CHARS
        && trimmed.chars().any(char::is_alphabetic))
    .then_some(trimmed)
}

/// The line without a list marker and without bold, italic or code marks.
fn strip_marks(line: &str) -> String {
    let line = line.trim_start();
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))
        .or_else(|| {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0)
                .then(|| line[digits..].strip_prefix(". "))
                .flatten()
        })
        .unwrap_or(line);
    line.replace("**", "").replace('`', "").replace("__", "")
}

#[cfg(test)]
#[path = "glossary_tests.rs"]
mod tests;
