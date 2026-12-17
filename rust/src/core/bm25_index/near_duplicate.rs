// SPDX-License-Identifier: Apache-2.0
//! Near-duplicate passages do not bury a distinct answer.
//!
//! Generated or templated pages repeat the same sentences with small
//! changes — "Der Tarif für Beratung wurde in der Offerte vom 3. März
//! bestätigt." on 150 customer pages. Every copy matches a query as well as
//! the first one, lexically and by meaning, so the copies fill every top slot
//! and the one page that answers the question ("Unser Tarif für Beratung
//! beträgt CHF 185") falls below the cut.
//!
//! A ranking therefore keeps a passage in its place only when it brings
//! evidence not yet shown above it, and moves the others behind the distinct
//! passages. Nothing is dropped: they still follow, in their own order, when
//! there is room for them.
//!
//! The evidence of a passage is its lines that carry at least
//! [`EVIDENCE_SHARE`] of the query weight of its best line. A passage is a
//! near-duplicate when every evidence line overlaps a line already shown by a
//! distinct passage by at least [`SIMILARITY`] (Jaccard over the distinct
//! words of the two lines, numbers ignored). A passage that repeats a template
//! line but also holds a different strong match stays distinct, and so does
//! one whose evidence is too short to compare ([`MIN_WORDS`]). A passage
//! whose stored text holds no query word (a purely semantic hit, or a match
//! beyond a stored snippet) has no evidence to compare and stays distinct:
//! frontmatter or boilerplate two pages share is no reason to hide one.
//!
//! Deterministic (#498): the result depends only on the input order, the
//! passage texts and the query term weights. A passage is compared only with
//! the distinct passages ranked above it, so a later candidate never moves
//! an earlier one, and a ranking without near-duplicates is unchanged.

use std::collections::HashMap;

use super::BM25Index;

/// Jaccard overlap from which two evidence lines count as the same line.
/// One changed word in a ten-word sentence (a date) is 9/11 ≈ 0.82; a
/// changed two-word name in it 9/13 ≈ 0.69.
pub const SIMILARITY: f64 = 0.6;

/// A line is evidence when its query weight reaches this share of the best
/// line's weight.
pub const EVIDENCE_SHARE: f64 = 0.5;

/// An evidence line of fewer distinct words is too short to call it a copy
/// of another; a passage with such a line is always distinct.
pub const MIN_WORDS: usize = 5;

/// How many candidates a ranking examines to fill `top_k` distinct slots:
/// enough that a group of a few hundred copies is stepped over even for a
/// short result list, bounded so a corpus of nothing but copies costs a
/// fixed amount. A larger group still fills the slots after the window.
#[must_use]
pub fn window(top_k: usize) -> usize {
    top_k.saturating_mul(4).clamp(256, 4096)
}

impl BM25Index {
    /// The index terms of `query` with their inverse document frequency,
    /// in query order, each once. A term the index does not hold weighs
    /// nothing and is left out.
    #[must_use]
    pub fn query_term_weights(&self, query: &str) -> Vec<(String, f64)> {
        let mut weights: Vec<(String, f64)> = Vec::new();
        let doc_count = self.doc_count as f64;
        for term in self.query_terms(&super::tokenize(query)) {
            if weights.iter().any(|(known, _)| *known == term) {
                continue;
            }
            let Some(&df) = self.doc_freqs.get(&term) else {
                continue;
            };
            let df = df as f64;
            let idf = ((doc_count - df + 0.5) / (df + 0.5) + 1.0).ln();
            if idf > 0.0 {
                weights.push((term, idf));
            }
        }
        weights
    }
}

/// Takes candidates from `ranked`, best first, until `top_k` distinct ones
/// are found or [`window`]`(top_k)` were examined, and returns them as
/// `(distinct, near_duplicates)`, each in rank order. Candidates not
/// examined stay in `ranked`, so a lazy iterator (a serve-time gate) is not
/// asked for more than it must.
pub fn split<'s, T>(
    ranked: &mut impl Iterator<Item = T>,
    top_k: usize,
    weights: &[(String, f64)],
    text: impl Fn(&T) -> &'s str,
) -> (Vec<T>, Vec<T>) {
    let mut distinct: Vec<T> = Vec::new();
    let mut copies: Vec<T> = Vec::new();
    let mut words = Words::default();
    let mut shown: Vec<Vec<u32>> = Vec::new();
    let mut examined = 0usize;
    let limit = window(top_k);
    while distinct.len() < top_k && examined < limit {
        let Some(candidate) = ranked.next() else {
            break;
        };
        examined += 1;
        let lines = evidence(text(&candidate), weights, &mut words);
        let copy = !lines.is_empty()
            && lines.iter().all(|line| {
                line.len() >= MIN_WORDS && shown.iter().any(|seen| similar(seen, line))
            });
        if copy {
            copies.push(candidate);
            continue;
        }
        for line in lines {
            if line.len() >= MIN_WORDS && !shown.contains(&line) {
                shown.push(line);
            }
        }
        distinct.push(candidate);
    }
    (distinct, copies)
}

/// `ranked` with every near-duplicate among its first candidates moved
/// behind the distinct ones (see [`split`]); nothing is dropped.
pub fn demote<'s, T>(
    ranked: Vec<T>,
    top_k: usize,
    weights: &[(String, f64)],
    text: impl Fn(&T) -> &'s str,
) -> Vec<T> {
    let mut rest = ranked.into_iter();
    let (mut ordered, copies) = split(&mut rest, top_k, weights, text);
    ordered.extend(copies);
    ordered.extend(rest);
    ordered
}

/// Word ids of one [`split`], so lines compare as sorted integer lists.
#[derive(Default)]
struct Words(HashMap<String, u32>);

impl Words {
    fn id(&mut self, word: String) -> u32 {
        let next = u32::try_from(self.0.len()).unwrap_or(u32::MAX);
        *self.0.entry(word).or_insert(next)
    }
}

/// The evidence lines of `text`, each as its sorted distinct word ids
/// without numbers; empty when no line holds a query word.
fn evidence(text: &str, weights: &[(String, f64)], ids: &mut Words) -> Vec<Vec<u32>> {
    let lines: Vec<(f64, Vec<String>)> = text
        .lines()
        .map(|line| {
            let mut words: Vec<String> = super::tokenize(line)
                .into_iter()
                .map(|word| word.to_lowercase())
                .collect();
            words.sort();
            words.dedup();
            let weight = weights
                .iter()
                .filter(|(term, _)| words.binary_search(term).is_ok())
                .map(|(_, weight)| weight)
                .sum::<f64>();
            (weight, words)
        })
        .collect();
    let best = lines.iter().map(|(weight, _)| *weight).fold(0.0, f64::max);
    if best <= 0.0 {
        return Vec::new();
    }
    lines
        .into_iter()
        .filter(|(weight, _)| *weight >= best * EVIDENCE_SHARE)
        .map(|(_, words)| {
            let mut line: Vec<u32> = words
                .into_iter()
                .filter(|word| !word.chars().all(|c| c.is_ascii_digit()))
                .map(|word| ids.id(word))
                .collect();
            line.sort_unstable();
            line
        })
        .collect()
}

/// Whether two sorted, deduplicated word lists overlap by at least
/// [`SIMILARITY`] (Jaccard).
fn similar(a: &[u32], b: &[u32]) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    // Jaccard is at most |short| / |long|: skip the merge when that is too low.
    if (short.len() as f64) < SIMILARITY * long.len() as f64 {
        return false;
    }
    let (mut i, mut j, mut shared) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = a.len() + b.len() - shared;
    union > 0 && shared as f64 >= SIMILARITY * union as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weights(terms: &[(&str, f64)]) -> Vec<(String, f64)> {
        terms.iter().map(|(t, w)| ((*t).to_string(), *w)).collect()
    }

    #[test]
    fn copies_of_one_template_follow_the_distinct_passages() {
        let w = weights(&[("tarif", 2.0), ("beratung", 2.0), ("der", 0.1)]);
        let ranked = vec![
            "Der Tarif für Beratung wurde in der Offerte vom 3. März bestätigt.",
            "Der Tarif für Beratung wurde in der Offerte vom 12. Mai bestätigt.",
            "Der Tarif für Beratung wurde in der Offerte vom 8. Juli bestätigt.",
            "Unser Tarif für Beratung beträgt CHF 185 pro Stunde.",
        ];
        let out = demote(ranked, 10, &w, |s| *s);
        assert_eq!(
            out,
            vec![
                "Der Tarif für Beratung wurde in der Offerte vom 3. März bestätigt.",
                "Unser Tarif für Beratung beträgt CHF 185 pro Stunde.",
                "Der Tarif für Beratung wurde in der Offerte vom 12. Mai bestätigt.",
                "Der Tarif für Beratung wurde in der Offerte vom 8. Juli bestätigt.",
            ]
        );
    }

    #[test]
    fn a_ranking_without_copies_is_unchanged() {
        let w = weights(&[("cache", 1.0)]);
        let ranked = vec![
            "fn evict_cache(entry: &Entry) -> bool {",
            "the cache keeps the last four reads in memory",
            "let cache = Cache::new(capacity, ttl);",
        ];
        assert_eq!(demote(ranked.clone(), 2, &w, |s| *s), ranked);
    }

    #[test]
    fn a_shared_line_beside_a_stronger_distinct_match_stays_distinct() {
        let w = weights(&[("ausfall", 3.0), ("pikett", 3.0), ("plattform", 1.0)]);
        let ranked = vec![
            "Bei einem Ausfall der Plattform informieren wir Petra Meier per Telefon.",
            "Bei einem Ausfall der Plattform informieren wir Nina Graf per Telefon.\n\
             Bei einem Ausfall ruft das Pikett die interne Nummer 7700 an.",
        ];
        assert_eq!(demote(ranked.clone(), 10, &w, |s| *s), ranked);
    }

    #[test]
    fn short_evidence_is_never_called_a_copy() {
        let w = weights(&[("todo", 1.0)]);
        let ranked = vec!["// TODO", "// TODO", "// TODO"];
        assert_eq!(demote(ranked.clone(), 10, &w, |s| *s), ranked);
    }

    #[test]
    fn passages_without_a_query_word_stay_distinct() {
        let w = weights(&[("tarif", 2.0)]);
        let frontmatter = "id: kuble.kunde.one\ncategory: kunde\nstatus: active\nowner: team";
        let ranked = vec![frontmatter, frontmatter, frontmatter];
        assert_eq!(demote(ranked.clone(), 10, &w, |s| *s), ranked);
        assert_eq!(demote(ranked.clone(), 10, &[], |s| *s), ranked);
    }

    #[test]
    fn mixed_template_lines_with_other_names_are_copies_once_each_line_was_shown() {
        let w = weights(&[("ausfall", 2.0), ("plattform", 2.0), ("kunden", 2.0)]);
        let outage = |name: &str| {
            format!("Bei einem Ausfall der Plattform informieren wir {name} per Telefon.")
        };
        let release = "Der Lohnlauf des Kunden darf durch ein Release nicht gestört werden.";
        let a = outage("Lea Huber");
        let b = format!("{release}\nWeitere Notizen ohne Bezug.");
        let c = format!("{}\n{release}", outage("Jonas Fischer"));
        let answer = "Bei einem Ausfall der Plattform ruft das Pikett sofort den Kunden an.";
        let ranked = vec![a.as_str(), b.as_str(), c.as_str(), answer];
        let out = demote(ranked, 10, &w, |s| *s);
        assert_eq!(out, vec![a.as_str(), b.as_str(), answer, c.as_str()]);
    }

    #[test]
    fn split_reads_no_further_than_it_needs() {
        let w = weights(&[("alpha", 1.0)]);
        let texts = [
            "alpha beta gamma delta epsilon zeta eta one",
            "alpha beta gamma delta epsilon zeta eta two",
            "alpha theta iota kappa lambda",
            "alpha mu nu xi omicron",
        ];
        let mut iter = texts.iter().copied();
        let (distinct, copies) = split(&mut iter, 2, &w, |s| *s);
        assert_eq!(distinct, vec![texts[0], texts[2]]);
        assert_eq!(copies, vec![texts[1]]);
        assert_eq!(iter.next(), Some(texts[3]));
    }

    #[test]
    fn many_copies_are_stepped_over_within_the_window() {
        let w = weights(&[("tarif", 2.0), ("beratung", 2.0)]);
        let mut texts: Vec<String> = (0..150)
            .map(|n| format!("Der Tarif für Beratung wurde in der Offerte vom {n}. Mai bestätigt."))
            .collect();
        texts.push("Unser Tarif für Beratung beträgt CHF 185 pro Stunde.".to_string());
        let ranked: Vec<&str> = texts.iter().map(String::as_str).collect();
        let out = demote(ranked, 5, &w, |s| *s);
        assert_eq!(
            out[1],
            "Unser Tarif für Beratung beträgt CHF 185 pro Stunde."
        );
        assert_eq!(out.len(), 151);
    }

    const NAMES: [&str; 6] = [
        "Petra Meier",
        "Nina Graf",
        "Urs Frei",
        "Lea Huber",
        "Sara Weber",
        "Marco Keller",
    ];
    const MONTHS: [&str; 6] = ["März", "Mai", "Juli", "August", "Oktober", "November"];

    fn chunk(path: String, start: usize, content: String) -> super::super::CodeChunk {
        let end = start + content.lines().count().saturating_sub(1);
        super::super::CodeChunk {
            input_origin: None,
            file_path: path,
            symbol_name: String::new(),
            kind: super::super::ChunkKind::Other,
            start_line: start,
            end_line: end,
            content,
            tokens: Vec::new(),
            token_count: 0,
        }
    }

    fn frontmatter(id: &str, category: &str, title: &str) -> String {
        format!(
            "---\nid: kuble.{id}\ncategory: {category}\ntitle: {title}\nstatus: active\n\
             owner: team@kuble.invalid\ncreated: 2025-06-01\nupdated: 2026-10-01\n\
             visibility: team\ndescription: {title}\ncreated_by: team@kuble.invalid\n---"
        )
    }

    /// 150 customer pages that each repeat one template sentence about the
    /// consulting rate, and the one page that states it. The answer page's
    /// stored snippet is its frontmatter only (content is kept to 10 lines
    /// after scoring), like a real page with a long header.
    fn template_corpus() -> BM25Index {
        let mut chunks = Vec::new();
        for n in 0..150 {
            let path = format!("brains/rapid/kunden/n{n:04}/index.md");
            let title = format!("Kunde {n:04} AG");
            chunks.push(chunk(
                path.clone(),
                1,
                frontmatter(&format!("kunde.n{n:04}"), "kunde", &title),
            ));
            let notes = format!(
                "## Notizen\nMeetings finden meist am Mittwoch statt, Protokoll führt {}.\n\
                 Das Backup der Testumgebung läuft nachts, Restore wurde im {} geprüft.\n\
                 Der Tarif für Beratung wurde in der Offerte vom {}. {} bestätigt.\n\
                 Das Onboarding neuer Benutzer übernimmt {} selbst.",
                NAMES[n % 6],
                MONTHS[(n / 6) % 6],
                1 + n % 28,
                MONTHS[n % 6],
                NAMES[(n / 6) % 6],
            );
            chunks.push(chunk(path, 18, notes));
        }
        let answer = format!(
            "{}\n# Offerten und Tarife\n\n\
             Unser Tarif für Beratung beträgt CHF 185 pro Stunde. Für Entwicklung verrechnen \
             wir CHF 165, für Projektleitung CHF 175.\n\n\
             Bei Rahmenverträgen ab 200 Stunden pro Jahr gewähren wir 8 Prozent Rabatt.\n\n\
             Jede Offerte enthält eine Annahme zum Aufwand und eine Gültigkeit von 60 Tagen.",
            frontmatter("slow.offerten", "wissen", "Offerten und Tarife")
        );
        chunks.push(chunk("brains/slow/offerten.md".into(), 1, answer));
        BM25Index::from_chunks_for_test(chunks)
    }

    const QUERY: &str = "wie hoch ist der tarif für beratung consulting";
    const ANSWER: &str = "brains/slow/offerten.md";

    fn position(results: &[super::super::SearchResult]) -> Option<usize> {
        results.iter().position(|r| r.file_path == ANSWER)
    }

    #[test]
    fn template_copies_bury_the_answer_without_demotion() {
        let index = template_corpus();
        let plain = index.rank(QUERY, None);
        assert!(
            position(&plain).is_some_and(|at| at >= 100),
            "the corpus must reproduce the burial: answer at {:?}",
            position(&plain)
        );
    }

    #[test]
    fn the_answer_page_ranks_in_the_top_five_among_template_pages() {
        let index = template_corpus();
        let top = index.search_gated(QUERY, 5, &mut None);
        assert_eq!(top.len(), 5);
        // One representative of the template, then the answer; the copies
        // fill the remaining slots.
        assert_eq!(position(&top), Some(1));
        // Deterministic (#498): the same corpus and query give the same list.
        let again = template_corpus().search_gated(QUERY, 5, &mut None);
        let key = |rs: &[super::super::SearchResult]| {
            rs.iter()
                .map(|r| (r.file_path.clone(), r.start_line))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&top), key(&again));
    }
}
