//! PII detection with checksum guardrails (GL #675).
//!
//! Each detector pairs a regex with a *validator* so structurally-valid noise
//! (a random 16-digit order number, a phone number that looks card-shaped) is
//! not flagged. Cards use the Luhn checksum plus layout and issuer checks. The
//! result is a low false-positive surface suitable for redacting content
//! before it reaches the model. Country- and industry-specific identifiers
//! (AHV, IBAN, SSN …) come as Cloud filter packs, not from this module.
//!
//! Privacy: callers receive only `(class, count)` pairs — never the matched
//! value — so audit logs can record *that* PII was present without leaking it.

use std::sync::OnceLock;

use regex::{Captures, Regex};

/// Supported PII categories. Their stable lowercase names are used in redaction
/// markers and privacy-preserving audit records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PiiKind {
    Card,
    Email,
    Phone,
}

impl PiiKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Email => "email",
            Self::Phone => "phone",
        }
    }

    /// True for classes a checksum validates (card). Only these run by
    /// default without a policy pack: their false-positive rate is low
    /// enough to rewrite content no one asked to filter.
    const fn is_checksummed(self) -> bool {
        matches!(self, Self::Card)
    }
}

/// The classes the built-in detector finds, in rule order — what a policy
/// pack's `[filters] pii` screens for.
pub const DETECTOR_NAMES: [&str; 3] = ["card", "email", "phone"];

/// The classes screened in every source without a policy pack (the gateway's
/// `pii` setting): only the checksum-validated ones.
pub const SOURCE_DETECTOR_NAMES: [&str; 1] = ["card"];

/// One PII detector: a labelled regex plus a checksum/shape validator. A match
/// is only counted/redacted when `validate` accepts the exact matched text.
struct PiiRule {
    kind: PiiKind,
    re: Regex,
    validate: fn(&str) -> bool,
}

fn rules() -> &'static [PiiRule] {
    static RULES: OnceLock<Vec<PiiRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            // Payment card (13–19 digits, contiguous or in card groupings), Luhn.
            PiiRule {
                kind: PiiKind::Card,
                re: Regex::new(r"(?-u:\b)\d(?:[ -]?\d){12,18}(?-u:\b)").expect("valid card regex"),
                validate: card_valid,
            },
            // Email — specific enough that no extra validation is needed.
            PiiRule {
                kind: PiiKind::Email,
                re: Regex::new(r"(?-u:\b)[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}(?-u:\b)")
                    .expect("valid email regex"),
                validate: |_| true,
            },
            // Phone candidates: explicit E.164 or commonly formatted local
            // numbers. Shape/context validation below rejects ordinary bare
            // repository numbers such as years, issue IDs, ports, and counts.
            // This runs after structured identifiers to avoid overlapping matches.
            PiiRule {
                kind: PiiKind::Phone,
                re: Regex::new(
                    r"(?:\+?[1-9]\d{0,2}[ .-])?(?:\(?\d{2,4}\)?[ .-]){1,3}\d{2,4}|\+?[1-9]\d{1,14}",
                )
                .expect("valid phone regex"),
                validate: |_| true,
            },
        ]
    })
}

/// Redact every validated PII match to `[REDACTED:<class>]`. Returns the
/// transformed text plus per-class hit counts (for privacy-preserving audit).
#[must_use]
pub fn redact(text: &str) -> (String, Vec<(&'static str, usize)>) {
    redact_where(text, |_| true)
}

/// [`redact`] restricted to checksum-validated classes (card).
#[must_use]
pub fn redact_checksummed(text: &str) -> (String, Vec<(&'static str, usize)>) {
    // One pass over the exact union of the checksummed rules: when it finds
    // nothing, no single rule can, so clean content skips three scans.
    if !checksummed_prefilter().is_match(text) {
        return (text.to_owned(), Vec::new());
    }
    redact_where(text, PiiKind::is_checksummed)
}

/// Number of `[REDACTED:<class>]` markers of the checksum-validated classes in
/// `text`, i.e. how many masked values a delivered excerpt carries.
#[must_use]
pub(crate) fn checksummed_marker_count(text: &str) -> usize {
    [PiiKind::Card]
        .into_iter()
        .filter(|kind| kind.is_checksummed())
        .map(|kind| {
            text.matches(&format!("[REDACTED:{}]", kind.as_str()))
                .count()
        })
        .sum()
}

fn checksummed_prefilter() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let union = rules()
            .iter()
            .filter(|rule| rule.kind.is_checksummed())
            .map(|rule| format!("(?:{})", rule.re.as_str()))
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&union).expect("valid checksummed PII prefilter")
    })
}

fn redact_where(text: &str, include: fn(PiiKind) -> bool) -> (String, Vec<(&'static str, usize)>) {
    let mut out = text.to_string();
    let mut counts = Vec::new();
    for rule in rules().iter().filter(|rule| include(rule.kind)) {
        // Most content has no candidate at all; skip the copy and rewrite.
        if !rule.re.is_match(&out) {
            continue;
        }
        let mut n = 0usize;
        let source = out.clone();
        out = rule
            .re
            .replace_all(&source, |caps: &Captures| {
                let m = caps.get(0).map_or("", |g| g.as_str());
                let valid_phone_shape = rule.kind != PiiKind::Phone
                    || caps
                        .get(0)
                        .is_some_and(|matched| phone_match_is_valid(&source, matched));
                let outside_version = rule.kind != PiiKind::Card
                    || caps
                        .get(0)
                        .is_some_and(|matched| !excluded_card_context(&source, &matched));
                if (rule.validate)(m) && valid_phone_shape && outside_version {
                    n += 1;
                    format!("[REDACTED:{}]", rule.kind.as_str())
                } else {
                    m.to_string()
                }
            })
            .to_string();
        if n > 0 {
            counts.push((rule.kind.as_str(), n));
        }
    }
    (out, counts)
}

/// Accept only phone-shaped candidates, not arbitrary digit runs. Explicit
/// E.164 numbers are sufficient by themselves. Other candidates need familiar
/// formatting or a nearby phone label, and every candidate must carry enough
/// digits to be a plausible subscriber number.
fn phone_match_is_valid(text: &str, matched: regex::Match<'_>) -> bool {
    let before = text[..matched.start()].chars().next_back();
    let after = text[matched.end()..].chars().next();
    let delimited = [before, after]
        .into_iter()
        .flatten()
        .all(|character| !character.is_alphanumeric() && !matches!(character, '.' | '-'));
    if !delimited {
        return false;
    }
    if overlaps_checksum_identifier(text, &matched) {
        return false;
    }

    let candidate = matched.as_str();
    let digit_count = candidate.bytes().filter(u8::is_ascii_digit).count();
    if !(7..=15).contains(&digit_count) {
        return false;
    }
    if candidate.starts_with('+') {
        return true;
    }
    if phone_label_near(text, &matched) {
        return true;
    }

    // Without an explicit prefix or label, keep the accepted shape narrow.
    // This avoids reclassifying failed checksum identifiers or date/build
    // sequences while covering the common formats reported in #1682.
    let groups = candidate
        .split(|character: char| !character.is_ascii_digit())
        .filter(|group| !group.is_empty())
        .map(str::len)
        .collect::<Vec<_>>();
    matches!(groups.as_slice(), [3, 3, 4] | [3 | 2, 3, 2, 2] | [2, 4, 4])
}

/// True when the digit run around `matched` is not a card number however its
/// digits fall: a Go pseudo-version stamp ([`inside_version_token`], #2135) or
/// the fraction of a decimal number ([`is_decimal_fraction`], #2304).
pub(crate) fn excluded_card_context(text: &str, matched: &regex::Match<'_>) -> bool {
    inside_version_token(text, matched) || is_decimal_fraction(text, matched)
}

/// True when `matched` is the fractional part of a decimal number, such as
/// the digits after `66.` in `"total_reduction_pct": 66.4…,` from
/// `gain --json` (#2304). A float printed with 16 fractional digits is
/// Luhn-valid one time in ten; redacting it broke the JSON.
///
/// Number-shaped on both sides: contiguous digits right after `<digits>.`,
/// where the integer part is not glued to a letter, `_` or another `.` (so not
/// a version such as `v1.2.3`), and not followed by a `-`/`.` separator glued
/// to another segment. A card in `v1.2.3-0.<card>-abcdef`, after a sentence
/// end or after a label (`no.4…`) stays a candidate.
fn is_decimal_fraction(text: &str, matched: &regex::Match<'_>) -> bool {
    if !matched.as_str().bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(integer) = text[..matched.start()].strip_suffix('.') else {
        return false;
    };
    let head = integer.trim_end_matches(|c: char| c.is_ascii_digit());
    if head.len() == integer.len() {
        return false;
    }
    if head
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
    {
        return false;
    }
    let mut after = text[matched.end()..].chars();
    let glued_after = matches!(after.next(), Some('-' | '.'))
        && after.next().is_some_and(|c| c.is_ascii_alphanumeric());
    !glued_after
}

/// True when `matched` is the `yyyymmddhhmmss` stamp of a Go pseudo-version,
/// as in `v0.0.0-20260901124541-abcdef123456` (about one in ten of which
/// passes Luhn, #2135): exactly 14 digits forming a plausible UTC timestamp,
/// and an inner segment of a `-`/`.` separated token (both neighbours a
/// separator glued to another alphanumeric segment). Any other digit run
/// between dashes — a card in `txn-<card>-ok`, or one at a sentence end or
/// after a label — stays a candidate.
pub(crate) fn inside_version_token(text: &str, matched: &regex::Match<'_>) -> bool {
    let mut before = text[..matched.start()].chars().rev();
    let mut after = text[matched.end()..].chars();
    let glued = |separator: Option<char>, segment: Option<char>| {
        matches!(separator, Some('-' | '.')) && segment.is_some_and(|c| c.is_ascii_alphanumeric())
    };
    is_pseudo_version_stamp(matched.as_str())
        && glued(before.next(), before.next())
        && glued(after.next(), after.next())
}

/// `yyyymmddhhmmss` with a year from 1970 to 2099 and in-range fields.
fn is_pseudo_version_stamp(digits: &str) -> bool {
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let field = |range: std::ops::Range<usize>| digits[range].parse::<u32>().unwrap_or(u32::MAX);
    (1970..=2099).contains(&field(0..4))
        && (1..=12).contains(&field(4..6))
        && (1..=31).contains(&field(6..8))
        && field(8..10) < 24
        && field(10..12) < 60
        && field(12..14) < 60
}

fn overlaps_checksum_identifier(text: &str, phone: &regex::Match<'_>) -> bool {
    rules()
        .iter()
        .filter(|rule| rule.kind == PiiKind::Card)
        .any(|rule| {
            rule.re.find_iter(text).any(|identifier| {
                phone.start() < identifier.end() && identifier.start() < phone.end()
            })
        })
}

fn phone_label_near(text: &str, matched: &regex::Match<'_>) -> bool {
    const LABELS: &[&str] = &["call", "fax", "mobile", "phone", "tel", "telephone"];
    const CONTEXT_CHARS: usize = 24;
    let before_context = text[..matched.start()]
        .chars()
        .rev()
        .take(CONTEXT_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let after_context = text[matched.end()..]
        .chars()
        .take(CONTEXT_CHARS)
        .collect::<String>();
    let before = before_context
        .rsplit(|character: char| !character.is_ascii_alphabetic())
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let after = after_context
        .split(|character: char| !character.is_ascii_alphabetic())
        .find(|part| !part.is_empty())
        .unwrap_or("");
    LABELS
        .iter()
        .any(|label| before.eq_ignore_ascii_case(label) || after.eq_ignore_ascii_case(label))
}

/// Count validated PII matches per class without rewriting (for block
/// decisions). Empty = no PII detected.
#[must_use]
pub fn detect(text: &str) -> Vec<(&'static str, usize)> {
    // Apply the same priority as redaction so a card is not also reported as
    // a phone number.
    redact(text).1
}

fn digits(s: &str) -> Vec<u32> {
    s.chars().filter_map(|c| c.to_digit(10)).collect()
}

/// Card numbers are printed either contiguously or in the issuers' groupings:
/// groups of four (the last one shorter for 13/15/17/19-digit PANs), Amex
/// 4-6-5 or Diners 4-6-4, with one separator throughout. Other separated
/// 13–19 digit runs are not cards however their Luhn sum falls — notably the
/// `YYYYmmdd-HHMMSS` timestamps in session ids, archive and export file names,
/// about one in ten of which is Luhn-valid and used to be masked out of tool
/// output, handing the agent a path that does not exist.
pub(crate) fn card_layout_plausible(s: &str) -> bool {
    let mut separators = s.chars().filter(|c| !c.is_ascii_digit());
    let Some(sep) = separators.next() else {
        return true;
    };
    if separators.any(|c| c != sep) {
        return false;
    }
    let groups: Vec<usize> = s.split(sep).map(str::len).collect();
    match groups.as_slice() {
        [4, 6, 4 | 5] => true,
        [init @ .., last] if init.len() >= 3 => {
            init.iter().all(|&g| g == 4) && (1..=4).contains(last)
        }
        _ => false,
    }
}

/// Luhn checksum for payment cards (13–19 digits).
fn luhn_valid(s: &str) -> bool {
    let d = digits(s);
    if d.len() < 13 || d.len() > 19 {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for &digit in d.iter().rev() {
        let mut x = digit;
        if double {
            x *= 2;
            if x > 9 {
                x -= 9;
            }
        }
        sum += x;
        double = !double;
    }
    sum.is_multiple_of(10)
}

/// A payment-card candidate: Luhn-valid and not a compact timestamp.
///
/// One in ten 14-digit numbers passes Luhn, and `YYYYMMDDhhmmss` is how files
/// and records are commonly named — lean-ctx's own handoff ledgers among them
/// (`<timestamp>-<md5>.json`). Such a path was redacted as a card number in
/// about every tenth second, and the gateway then withheld the tool reply
/// that carried it.
///
/// The exclusion is deliberately narrow, because it applies to all content:
/// exactly 14 contiguous digits that are a REAL calendar date and time
/// (`jiff` validates days per month and leap years) in the years 1970–2099.
/// Basis for "no card is lost", as far as the published scheme ranges go
/// (not machine-checked here): the 14-digit card numbers in use are Diners
/// Club's (prefixes 300–305, 36, 38–39), i.e. they start with 3; a number
/// starting with 19 or 20 belongs to no 14-digit range. Anything that is not
/// a valid timestamp — `20260231…`, 31 February — stays a card candidate.
///
/// Both rules apply (merge of the 3.11 line): a separated run must have a
/// card layout ([`card_layout_plausible`]), and a contiguous one must not be
/// a compact timestamp. Each rule only removes candidates.
fn card_valid(s: &str) -> bool {
    card_layout_plausible(s)
        && luhn_valid(s)
        && !is_compact_timestamp(s)
        && issuer_range_plausible(s)
}

/// Whether the digit count and leading digit fit a published card range.
///
/// Unix time in milliseconds is 13 digits starting with 1 until 2033 and in
/// microseconds 16 digits; one in ten passes Luhn, so every JSON answer
/// carrying such a stamp (`updated_at_epoch_ms`) was withheld at random.
/// Narrow on purpose, like [`is_compact_timestamp`]: the only 13-digit cards
/// are Visa's (leading 4), and the only scheme with a leading 1 is UATP,
/// whose numbers have 15 digits. Every other length and prefix stays a
/// candidate.
fn issuer_range_plausible(s: &str) -> bool {
    let d = digits(s);
    match (d.len(), d.first()) {
        (_, Some(1)) => d.len() == 15,
        (13, first) => first == Some(&4),
        _ => true,
    }
}

/// `YYYYMMDDhhmmss` without any separator, as a real date and time between
/// 1970 and 2099.
fn is_compact_timestamp(s: &str) -> bool {
    if s.len() != 14 || !s.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    lean_ctx_time::parse_civil_datetime(s, "%Y%m%d%H%M%S")
        .is_ok_and(|stamp| (1970..=2099).contains(&stamp.year()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_valid_card_via_luhn() {
        // 4111 1111 1111 1111 is the canonical Luhn-valid Visa test number.
        let (out, _) = redact("card 4111 1111 1111 1111 expires");
        assert!(out.contains("[REDACTED:card]"), "{out}");
    }

    /// Unix time in milliseconds passes Luhn one time in ten; a JSON answer
    /// carrying `updated_at_epoch_ms` was withheld at random.
    #[test]
    fn a_luhn_valid_epoch_millisecond_stamp_is_not_a_card() {
        let mut checked = 0;
        for offset in 0..200_u64 {
            let stamp = (1_791_877_109_000 + offset).to_string();
            if !luhn_valid(&stamp) {
                continue;
            }
            checked += 1;
            let text = format!("{{\"updated_at_epoch_ms\":{stamp}}}");
            let (out, counts) = redact_checksummed(&text);
            assert_eq!(out, text, "epoch stamp redacted as a card");
            assert!(counts.is_empty());
        }
        assert!(checked >= 10, "the loop must cover Luhn-valid stamps");
        // Controls: a 13-digit Visa number and a 15-digit UATP number stay cards.
        let visa13 = ["4222", "2222", "22222"].concat();
        let uatp15 = ["1354", "1234", "5678", "911"].concat();
        for card in [visa13, uatp15] {
            assert!(luhn_valid(&card), "{card} must be Luhn-valid");
            let (out, _) = redact_checksummed(&format!("paid with {card} today"));
            assert!(!out.contains(&card), "{card} not redacted: {out}");
        }
    }

    /// A compact timestamp that happens to pass Luhn is not a card: the
    /// handoff ledger's own file name (`<timestamp>-<md5>.json`) was redacted
    /// in about every tenth second, and the gateway withheld the reply.
    #[test]
    fn a_luhn_valid_compact_timestamp_is_not_a_card() {
        let mut checked = 0;
        for second in 0..60 {
            let stamp = format!("202610060452{second:02}");
            if !luhn_valid(&stamp) {
                continue;
            }
            checked += 1;
            let text =
                format!(" path: /data/handoffs/{stamp}-9e107d9d372bb6826bd81d3542a419d6.json");
            let (out, counts) = redact_checksummed(&text);
            assert_eq!(out, text, "timestamp redacted as a card");
            assert!(counts.is_empty());
        }
        assert!(
            checked >= 3,
            "the loop must cover Luhn-valid stamps: {checked}"
        );
        // Controls: real card numbers are still redacted, also next to a
        // timestamp.
        for card in ["30569309025904", "4111 1111 1111 1111"] {
            let (out, _) = redact_checksummed(&format!("20261006045200 paid with {card}"));
            assert!(out.contains("[REDACTED:card]"), "{card}: {out}");
        }
        // Not a real date: 31 February passes every field range and Luhn,
        // and stays a card candidate. So does the same shape with
        // milliseconds appended (17 digits), which is not excluded.
        let impossible = "20260231045200";
        assert!(luhn_valid(impossible), "the control must be Luhn-valid");
        assert!(!is_compact_timestamp(impossible), "31 February");
        let (out, _) = redact_checksummed(&format!("ref {impossible} end"));
        assert!(out.contains("[REDACTED:card]"), "{out}");
        assert!(
            !is_compact_timestamp("20260229000000"),
            "2026 has no 29 Feb"
        );
        assert!(
            is_compact_timestamp("20280229000000"),
            "2028 is a leap year"
        );
        assert!(!is_compact_timestamp("20261306045200"), "month 13");
        assert!(!is_compact_timestamp("20261006246000"), "hour 24");
        assert!(!is_compact_timestamp("19691231235959"), "before 1970");
        assert!(!is_compact_timestamp("21000101000000"), "after 2099");
        assert!(!is_compact_timestamp("20261006045200123"), "17 digits");
        assert!(!is_compact_timestamp("2026-10-06 04:52"), "separators");
        assert!(
            !is_compact_timestamp("30569309025904"),
            "a card, not a year"
        );
    }

    #[test]
    fn card_groupings_redact_but_timestamps_never_do() {
        for card in [
            "4111-1111-1111-1111",
            "4111 1111 1111 1111",
            "4111111111111111",
            "3782 822463 10005", // Amex 4-6-5
            "3056 930902 5904",  // Diners 4-6-4
        ] {
            let (out, _) = redact(&format!("pay with {card} today"));
            assert!(out.contains("[REDACTED:card]"), "{card}: {out}");
        }
        // A Luhn-valid `YYYYmmdd-HHMMSS` stamp, as in session ids and export
        // file names (GH: knowledge export path masked on the 3.11 landing).
        let stamp = (0..10)
            .map(|d| format!("20261006-16153{d}"))
            .find(|s| luhn_valid(s))
            .expect("one check digit makes the stamp Luhn-valid");
        let line = format!("Export saved: /data/exports/knowledge-3f2697eb-{stamp}.json");
        let (out, counts) = redact_checksummed(&line);
        assert_eq!(out, line, "a timestamp is not a card");
        assert!(counts.is_empty(), "{counts:?}");
        assert!(
            !card_layout_plausible("4111 1111-1111 1111"),
            "mixed separators"
        );
    }

    #[test]
    fn decimal_fractions_are_not_cards_but_cards_still_are() {
        // #2304: a float whose 16 fractional digits are Luhn-valid and start
        // in a card issuer range (a generated value, not a real card).
        let fraction = (0..10)
            .map(|d| format!("411111111111111{d}"))
            .find(|s| luhn_valid(s))
            .expect("one check digit makes the fraction a card candidate");
        for line in [
            format!("{{\"total_reduction_pct\": 66.{fraction}, \"n\": 3}}"),
            format!("co2_grams: 16.{fraction}"),
            format!("[-0.{fraction}]"),
            format!("ratio=1.{fraction}e-3 and 2.{fraction}"),
        ] {
            let (out, counts) = redact_checksummed(&line);
            assert_eq!(out, line, "a decimal fraction is not a card");
            assert!(counts.is_empty(), "{counts:?}");
        }
        for text in [
            format!("Order no.{fraction} paid"),
            format!("Paid. {fraction} is the card"),
            format!("v1.2.{fraction}"),
            format!("1.2.{fraction}"),
            format!("x1.{fraction}"),
            format!("3.{fraction}-abc"),
        ] {
            let (out, counts) = redact_checksummed(&text);
            assert!(out.contains("[REDACTED:card]"), "{text}: {out}");
            assert_eq!(counts, vec![("card", 1)], "{text}");
        }
    }

    #[test]
    fn go_pseudo_version_stamps_are_not_cards_but_cards_still_are() {
        // #2135: the `yyyymmddhhmmss` stamp of a Go pseudo-version.
        let stamp = (0..10)
            .map(|d| format!("2026090112454{d}"))
            .find(|s| luhn_valid(s))
            .expect("one check digit makes the stamp Luhn-valid");
        for line in [
            format!("replace a/b => github.com/c/d v0.6.1-0.{stamp}-3de7acda5f88"),
            format!("github.com/c/d v0.0.0-{stamp}-abcdef123456/go.mod h1:x="),
        ] {
            let (out, counts) = redact_checksummed(&line);
            assert_eq!(out, line, "a version stamp is not a card");
            assert!(counts.is_empty(), "{counts:?}");
        }

        // The Luhn-valid Visa test number, in its three printed layouts.
        let groups = ["4111", "1111", "1111", "1111"];
        let contiguous = groups.concat();
        let spaced = groups.join(" ");
        let dashed = groups.join("-");
        for text in [
            format!("pay with {contiguous} today"),
            format!("pay with {spaced} today"),
            format!("pay with {dashed} today"),
            format!("card: {contiguous}."),
            format!("card-{dashed} on file"),
            // Between dashes but not a 14-digit timestamp: still a card.
            format!("txn-{contiguous}-ok"),
            format!("v1.2.3-0.{contiguous}-abcdef"),
        ] {
            let (out, counts) = redact_checksummed(&text);
            assert!(out.contains("[REDACTED:card]"), "{text}: {out}");
            assert_eq!(counts, vec![("card", 1)], "{text}");
        }

        // The 3.12 rule is wider than #2135's version-token exemption: a
        // plausible yyyymmddhhmmss stamp is never a card, bare ones included
        // (`is_compact_timestamp`).
        let bare = format!("({stamp}) as a bare number");
        assert_eq!(redact_checksummed(&bare).0, bare);
    }

    #[test]
    fn ignores_non_luhn_16_digits() {
        // A random 16-digit order id that fails Luhn must survive.
        let (out, counts) = redact("order 1234567890123456 shipped");
        assert!(out.contains("1234567890123456"), "false positive: {out}");
        assert!(counts.is_empty(), "{counts:?}");
    }

    #[test]
    fn detector_names_are_the_rules_in_order() {
        let names: Vec<&str> = rules().iter().map(|rule| rule.kind.as_str()).collect();
        assert_eq!(names, DETECTOR_NAMES);
        let checksummed: Vec<&str> = rules()
            .iter()
            .filter(|rule| rule.kind.is_checksummed())
            .map(|rule| rule.kind.as_str())
            .collect();
        assert_eq!(checksummed, SOURCE_DETECTOR_NAMES);
    }

    #[test]
    fn redacts_email() {
        let (out, _) = redact("contact jane.doe@example.com please");
        assert!(out.contains("[REDACTED:email]"), "{out}");
    }

    #[test]
    fn redacts_e164_phone() {
        let (out, counts) = redact("call +14155552671");
        assert_eq!(out, "call [REDACTED:phone]");
        assert_eq!(counts, vec![("phone", 1)]);
    }

    #[test]
    fn phone_detection_requires_phone_shape_or_context() {
        for text in [
            "aa 25 bb",
            "aa 2026 bb",
            "fixes #1234",
            "run 17384920156",
            "port 8069",
            "at 14:22:05 UTC",
            "pattern {0,120} bound",
            "lean-ctx 3.10.0",
            "aa 2026-08-31 bb",
            "build 2026-08-31 1234",
            "invalid AHV 756 9217 0769 86",
            "invalid card 1234-5678-9012-3",
            "invalid card 123 456 7890 1234",
            "invalid IBAN CH00 0076 2011 6238 5295 7",
            "unicode-adjacent é612-338-6000",
        ] {
            assert!(detect(text).is_empty(), "false positive: {text}");
        }

        for text in [
            "call +14155552671",
            "call 6123386000",
            "phone: 6123386000",
            "aa 612-338-6000 bb",
            "aa 612.338.6000 bb",
            "aa +1 612-338-6000 bb",
            "aa (612) 338-6000 bb",
        ] {
            assert!(
                detect(text).iter().any(|(class, _)| *class == "phone"),
                "missed phone: {text}"
            );
        }
    }

    #[test]
    fn detect_counts_match_redact() {
        let text = "jane@example.com, +14155552671, 123-45-6789, and 4111 1111 1111 1111";
        let counts = detect(text);
        assert!(counts.iter().any(|(c, _)| *c == "email"));
        assert!(counts.iter().any(|(c, _)| *c == "phone"));
        assert!(counts.iter().any(|(c, _)| *c == "card"));
    }

    #[test]
    fn clean_text_has_no_pii() {
        {
            let found = &detect("just some ordinary source code, no secrets");
            assert!(found.is_empty(), "{found:?}");
        }
    }

    #[test]
    fn checksummed_scope_skips_unvalidated_classes() {
        let text = "jane@example.com, +14155552671, 123-45-6789, 4111 1111 1111 1111";
        let (out, counts) = redact_checksummed(text);
        assert_eq!(counts, vec![("card", 1)]);
        assert!(out.contains("jane@example.com") && out.contains("123-45-6789"));
        assert!(out.contains("[REDACTED:card]"));
    }
}
