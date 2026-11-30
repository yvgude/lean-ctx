// SPDX-License-Identifier: Apache-2.0
//! `cat <file> | head|tail [-n N]` as a cached `lean-ctx read` line range
//! (gh-2277), optionally behind one leading `cd <dir> &&` / `cd <dir>;`.
//!
//! `cat F | head -n N` prints exactly what `head -n N F` prints for one file,
//! so it takes the same `read -m lines:…` mapping the single-command
//! `head`/`tail` rewrites use ([`rewrite_file_read_command`]). The pipe
//! otherwise passes through unchanged: neither `cat` nor `head` is a
//! `-c`-wrappable command, and the in-place chain rewrite declines every
//! pipe.
//!
//! Deliberately narrow. Only this exact shape is mapped; anything else
//! returns `None` and keeps the existing behaviour:
//! - `cat` with exactly one operand and no flags (`cat -n`, `cat a b` decline);
//! - `head`/`tail` with no operand and at most one count (`-N`, `-n N`,
//!   `-nN`; `tail` also `-n +N`), N ≥ 1. Byte counts, `-q`/`-v`, follow,
//!   `--lines`, the obsolescent `tail +N` and `head -n -N` decline;
//! - exactly one pipe and nothing after the sink (`| head | wc`, `| head && x`);
//! - at most one leading `cd` with one plain relative or absolute directory:
//!   no `cd -`, no flags, no `~`, no `..` component, so the file the read
//!   names can be checked against the jail where it runs. A second `cd`
//!   (`cd a; cd b && …`) declines;
//! - no expansion, substitution, glob, escape, redirect or subshell anywhere
//!   (strict lexer of [`safe_commands::parse_strict`]).
//!
//! The rewritten line still meets every check the original would: the caller
//! applies the rewrite guards before, and the enforcement-wrap rule after.

use super::file_rewrite::{
    is_outside_project_path, needs_enforcement_wrap, rewrite_file_read_command,
};
use super::safe_commands::{self, Segment as StrictSegment};
use super::shell_quote;
use lean_ctx_ext::compound_lexer::{self, Segment};

/// [`rewrite_cat_pipe_read`] as the rewrite hook takes it. A `cd` prefix runs
/// natively in front of the read: when the line violates the allowlist, the
/// form that runs must pass it, or `None` leaves the line to the enforcement
/// wrap (as for the in-place chain rewrite).
pub(super) fn classify_cat_pipe(cmd: &str, binary: &str) -> Option<String> {
    let rewritten = rewrite_cat_pipe_read(cmd, &shell_quote(binary))?;
    (!needs_enforcement_wrap(cmd, binary) || lean_ctx_shell_policy::passes_enforced(&rewritten))
        .then_some(rewritten)
}

/// The `lean-ctx read` form of `[cd <dir> (&&|;)] cat <file> | head|tail …`,
/// or `None` for any other command. `binary` is spliced in as given (the
/// caller passes it shell-quoted, as for the other direct rewrites).
pub(super) fn rewrite_cat_pipe_read(cmd: &str, binary: &str) -> Option<String> {
    // Every byte must parse under the strict lexer: no `$`, backticks,
    // backslashes, subshells, braces, `<`, newlines or background `&`.
    // Redirects are refused outright (the strict lexer accepts `2>/dev/null`
    // and drops it from the words, which a rebuilt line would lose).
    if cmd.contains(['>', '<', '\n', '\r']) {
        return None;
    }
    let strict = safe_commands::parse_strict(cmd)?;
    if strict.iter().flat_map(|s| &s.words).any(|w| w.glob) {
        return None;
    }

    let segments = compound_lexer::split_compound(cmd);
    let (cd, cat, sink) = match segments.as_slice() {
        [
            Segment::Command(cat),
            Segment::Operator(pipe),
            Segment::Command(sink),
        ] if pipe == "|" => (None, cat, sink),
        [
            Segment::Command(cd),
            Segment::Operator(sep),
            Segment::Command(cat),
            Segment::Operator(pipe),
            Segment::Command(sink),
        ] if pipe == "|" && (sep == "&&" || sep == ";") => (Some((cd, sep)), cat, sink),
        _ => return None,
    };
    // The strict lexer must see the same simple commands, in the same order.
    let words = |raw: &str| -> Option<Vec<String>> {
        let mut segs = safe_commands::parse_strict(raw)?;
        (segs.len() == 1).then(|| segs.remove(0)).map(words_of)
    };
    let expected = usize::from(cd.is_some()) + 2;
    if strict.len() != expected {
        return None;
    }

    let cat_words = words(cat)?;
    let [cat_prog, file] = cat_words.as_slice() else {
        return None;
    };
    if cat_prog != "cat" || file.is_empty() || file.starts_with('-') {
        return None;
    }

    let sink_words = words(sink)?;
    let (prog, count) = sink_words.split_first()?;
    let count = parse_count(prog, count)?;

    let dir = match cd {
        Some((raw, _)) => Some(plain_cd_dir(&words(raw)?)?),
        None => None,
    };
    if let Some(dir) = &dir {
        // The read runs inside `dir`: the file must stay below it and the
        // joined path must pass the same jail check a direct read gets.
        if has_parent_component(file) {
            return None;
        }
        let joined = if file.starts_with('/') {
            file.clone()
        } else {
            format!("{}/{file}", dir.trim_end_matches('/'))
        };
        if is_outside_project_path(&joined) {
            return None;
        }
    }

    // `head -n N F` is the single-command form `cat F | head -n N` prints the
    // same as; reuse its mapping so both always rewrite alike.
    let single = match &count {
        SinkCount::Lines(n) => format!("{prog} -n {n} {}", shell_quote(file)),
        SinkCount::Default => format!("{prog} {}", shell_quote(file)),
    };
    let read = rewrite_file_read_command(&single, binary)?;
    Some(match cd {
        Some((raw, sep)) if sep == "&&" => format!("{} && {read}", raw.trim()),
        Some((raw, _)) => format!("{}; {read}", raw.trim()),
        None => read,
    })
}

fn words_of(seg: StrictSegment) -> Vec<String> {
    seg.words.into_iter().map(|w| w.text).collect()
}

/// The line count a `head`/`tail` sink was given.
enum SinkCount {
    /// No count: the program's default.
    Default,
    /// `-N`, `-n N` or `-nN` (tail also `+N` after `-n`), as written.
    Lines(String),
}

/// The count of a `head`/`tail` sink with no operand, `None` for anything else.
fn parse_count(prog: &str, args: &[String]) -> Option<SinkCount> {
    if !matches!(prog, "head" | "tail") {
        return None;
    }
    let raw = match args {
        [] => return Some(SinkCount::Default),
        [flag, n] if flag == "-n" => n.as_str(),
        [one] => one
            .strip_prefix("-n")
            .filter(|n| !n.is_empty())
            .or_else(|| one.strip_prefix('-').filter(|n| is_positive(n)))?,
        _ => return None,
    };
    let digits = match raw.strip_prefix('+') {
        Some(from) if prog == "tail" => from,
        Some(_) => return None,
        None => raw,
    };
    is_positive(digits).then(|| SinkCount::Lines(raw.to_owned()))
}

/// ASCII digits only, at least one, and not zero.
fn is_positive(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.bytes().any(|b| b != b'0')
}

/// The directory of `cd <dir>` when it is one plain operand the read's path
/// check can follow: no flag (`-`, `-P`), no `~`, no `..` component.
fn plain_cd_dir(words: &[String]) -> Option<String> {
    let [prog, dir] = words else {
        return None;
    };
    if prog != "cd" || dir.is_empty() || dir.starts_with('-') || dir.contains('~') {
        return None;
    }
    (!has_parent_component(dir)).then(|| dir.clone())
}

fn has_parent_component(path: &str) -> bool {
    path.split(['/', '\\']).any(|c| c == "..")
}
