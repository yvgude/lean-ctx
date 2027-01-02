// SPDX-License-Identifier: Apache-2.0
//! Finds source code, diffs and search hits in the output of a shell command.
//!
//! The shell compressors are made for logs: they drop repeated and
//! unremarkable lines. In a file view every line is remarkable, and a dropped
//! one makes the next edit fail or an answer wrong. This module tells the two
//! apart line by line, so the funnels keep the source and still shorten the
//! log around it. All decisions are pure functions of the text (#498).

use std::ops::Range;

/// Search results above this size are cut at a line end, with a count.
const MAX_HITS_BYTES: usize = 32 * 1024;
/// Fewest code lines that make a block of source.
const MIN_CODE_LINES: usize = 6;
/// Lines without a signal that may sit between two code lines of a block.
const MAX_GAP: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Code,
    Log,
    /// Neither: prose, data, a bare name.
    Plain,
    Blank,
}

/// `content` with its source and search hits kept, or `None` when it holds
/// none and the ordinary compressors apply. `rest` compresses what lies
/// between blocks of source.
pub(crate) fn preserve(
    content: &str,
    command: Option<&str>,
    rest: impl Fn(&str) -> String,
) -> Option<String> {
    if is_diff(content) {
        return Some(content.to_owned());
    }
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    if is_search_result(&lines) {
        return Some(bounded_hits(content, &lines));
    }
    let kinds = classify(&lines);
    let count = |wanted| kinds.iter().filter(|kind| **kind == wanted).count();
    let filled = kinds.len() - count(Line::Blank);
    // Plain prose is no source: it keeps its own budget and recovery copy. A
    // Markdown file shows itself by its headings, lists and tables.
    let marked = lines.iter().filter(|line| is_markup(line)).count();
    let is_source = (count(Line::Code) + marked) * 10 >= filled && count(Line::Log) * 10 < filled;
    let is_document = is_markdown(&lines, filled) && count(Line::Log) * 10 < filled;
    let is_view = command.is_some_and(views_file) && is_source;
    if (is_view || is_document) && !is_repetitive(&lines) {
        return Some(content.to_owned());
    }
    let blocks = code_blocks(&kinds, &fences(&lines, &kinds));
    let covered: usize = blocks.iter().map(ExactSizeIterator::len).sum();
    if covered == 0 {
        return None;
    }
    if covered * 4 >= lines.len() {
        return Some(content.to_owned());
    }
    let mut out = String::with_capacity(content.len());
    let mut at = 0;
    for block in blocks {
        push_part(&mut out, &rest(&lines[at..block.start].concat()));
        push_part(&mut out, &lines[block.clone()].concat());
        at = block.end;
    }
    push_part(&mut out, &rest(&lines[at..].concat()));
    Some(out)
}

fn push_part(out: &mut String, part: &str) {
    if part.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(part);
}

/// Whether some segment of `command` prints a file or a revision as it is.
fn views_file(command: &str) -> bool {
    command.split(['\n', ';', '&', '|']).any(|segment| {
        // `NAME=value cat file` is a file view too.
        let mut words = segment
            .split_whitespace()
            .skip_while(|word| is_assignment(word));
        let program = words.next().unwrap_or_default();
        match program.rsplit('/').next().unwrap_or_default() {
            "cat" | "bat" | "nl" | "head" | "tail" | "sed" => true,
            "git" => words.any(|word| matches!(word, "show" | "diff" | "blame")),
            _ => false,
        }
    })
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// A Markdown heading, list item, quote or table row. Counted for file views
/// only: in other output a leading dash says little.
fn is_markup(line: &str) -> bool {
    let text = without_prefix(line.trim_end()).trim_start();
    let heading = text.trim_start_matches('#');
    heading.len() < text.len() && heading.starts_with(' ')
        || ["- ", "+ ", "> ", "| ", "1. "]
            .iter()
            .any(|mark| text.starts_with(mark))
}

/// A Markdown document, whatever command printed it: headings outside the code
/// fences, at least three and one per fifty lines. Cutting it into the parts
/// around its fences would shorten each part on its own.
fn is_markdown(lines: &[&str], filled: usize) -> bool {
    let mut fenced = false;
    let headings = lines
        .iter()
        .filter(|line| {
            fenced ^= is_fence(line);
            let text = line.trim_start_matches('#');
            !fenced && (1..=6).contains(&(line.len() - text.len())) && text.starts_with(' ')
        })
        .count();
    headings >= 3 && headings * 50 >= filled
}

/// Many equal lines: a log, whatever command printed it.
fn is_repetitive(lines: &[&str]) -> bool {
    let long: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| line.len() > 12)
        .collect();
    let distinct: std::collections::HashSet<&&str> = long.iter().collect();
    long.len() >= 20 && distinct.len() * 2 < long.len()
}

fn is_diff(content: &str) -> bool {
    content
        .lines()
        .any(|line| line.starts_with("@@ -") && line[4..].contains(" @@"))
}

fn is_search_result(lines: &[&str]) -> bool {
    let filled = lines.iter().filter(|line| !line.trim().is_empty()).count();
    let hits = lines.iter().filter(|line| is_hit(line)).count();
    hits >= 5 && hits * 10 >= filled * 8
}

/// `path:12:text`, `path-12-text` (context), `12:text`, `path:text`, `--`.
fn is_hit(line: &str) -> bool {
    let line = line.trim_end();
    if line == "--" {
        return true;
    }
    if is_log(line) {
        return false;
    }
    if let Some(text) = after_number(line) {
        return !is_diagnostic(text);
    }
    let Some((path, text)) = split_path(line) else {
        return false;
    };
    match after_number(text) {
        Some(text) => !is_diagnostic(text),
        // `nginx.conf: syntax ok` is a message, not a hit.
        None => {
            line.as_bytes()[path.len()] == b':'
                && (!text.starts_with(' ') || text.starts_with("  "))
        }
    }
}

/// `path:12:text` or `12:text`: a hit among other output. A clock time or a
/// date also starts with a number, but goes on with a digit.
fn is_numbered_hit(line: &str) -> bool {
    let text = split_path(line).map_or(line, |(_, text)| text);
    !is_log(line)
        && after_number(text).is_some_and(|text| {
            !text.starts_with(|c: char| c.is_ascii_digit()) && !is_diagnostic(text)
        })
}

/// The text behind `12:` or `12-`.
fn after_number(line: &str) -> Option<&str> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 7 {
        return None;
    }
    line[digits..].strip_prefix([':', '-'])
}

/// Splits a leading file path from the `:` or `-12-` behind it.
fn split_path(line: &str) -> Option<(&str, &str)> {
    let end = line
        .char_indices()
        .find(|(at, c)| *c == ':' || *c == '-' && after_number(&line[at + 1..]).is_some())
        .map(|(at, _)| at)?;
    let (path, text) = (&line[..end], &line[end + 1..]);
    let named = path.contains('/')
        || path.rsplit_once('.').is_some_and(|(stem, extension)| {
            !stem.is_empty()
                && (1..=5).contains(&extension.len())
                && extension.bytes().all(|b| b.is_ascii_alphanumeric())
        });
    let plain = !path.contains([' ', '\t', '(', '"', '<', '=']);
    (named && plain && !text.starts_with("//")).then_some((path, text))
}

/// The message of a compiler or linter behind `path:line:`.
fn is_diagnostic(text: &str) -> bool {
    let text = after_number(text).unwrap_or(text).trim_start();
    ["error", "warning", "note", "info"]
        .iter()
        .any(|level| text.starts_with(level) && !text[level.len()..].starts_with(['_', '(', '.']))
}

fn bounded_hits(content: &str, lines: &[&str]) -> String {
    if content.len() <= MAX_HITS_BYTES {
        return content.to_owned();
    }
    let mut out = String::with_capacity(MAX_HITS_BYTES + 80);
    let mut kept = 0;
    for line in lines {
        if out.len() + line.len() > MAX_HITS_BYTES {
            break;
        }
        out.push_str(line);
        kept += 1;
    }
    let total = lines.len();
    out.push_str(&format!(
        "[{} of {total} search result lines omitted]",
        total - kept
    ));
    out
}

fn classify(lines: &[&str]) -> Vec<Line> {
    let mut fenced = false;
    lines
        .iter()
        .map(|line| {
            let text = without_prefix(line.trim_end());
            if is_fence(line) {
                fenced = !fenced;
                return Line::Code;
            }
            if text.trim().is_empty() {
                Line::Blank
            } else if is_log(text) {
                Line::Log
            } else if fenced || is_numbered_hit(line) || is_code(text) {
                Line::Code
            } else {
                Line::Plain
            }
        })
        .collect()
}

fn is_fence(line: &str) -> bool {
    without_prefix(line).trim_start().starts_with("```")
}

/// Closed Markdown fences without log lines. The author marked them as
/// content to copy, so they stay whole at any length.
fn fences(lines: &[&str], kinds: &[Line]) -> Vec<Range<usize>> {
    let marks: Vec<usize> = (0..lines.len()).filter(|at| is_fence(lines[*at])).collect();
    marks
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[open, close]| *open..*close + 1)
        .filter(|fence| !kinds[fence.clone()].contains(&Line::Log))
        .collect()
}

/// The line without the number `cat -n`, `nl` or `grep -n` put before it, and
/// without the path of a search hit.
fn without_prefix(line: &str) -> &str {
    let line = split_path(line)
        .filter(|(_, text)| after_number(text).is_some())
        .map_or(line, |(_, text)| text);
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return line;
    }
    let rest = &trimmed[digits..];
    rest.strip_prefix(['\t', '\u{2192}', '\u{2502}'])
        .or_else(|| rest.strip_prefix(':').filter(|_| !is_log(trimmed)))
        .unwrap_or(line)
}

fn is_log(line: &str) -> bool {
    let text = line.trim_start().trim_start_matches(['[', '(']);
    let bytes = text.as_bytes();
    let digits = |range: Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    let date = digits(0..4) && bytes.get(4) == Some(&b'-') && digits(5..7);
    let time = digits(0..2) && bytes.get(2) == Some(&b':') && digits(3..5);
    if date || time && bytes.get(5) == Some(&b':') {
        return true;
    }
    // One JSON object per line is a structured log.
    if text.starts_with("{\"") && text.ends_with('}') {
        return true;
    }
    let word_end = text
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(text.len());
    let (word, rest) = text.split_at(word_end);
    match word {
        "TRACE" | "DEBUG" | "INFO" | "WARN" | "WARNING" | "ERROR" | "FATAL" => {
            rest.starts_with([' ', ':', ']'])
        }
        "Compiling" | "Checking" | "Downloading" | "Downloaded" | "Finished" | "Running"
        | "Fetching" | "Building" | "Installing" | "Collecting" | "PASS" | "FAIL" | "ok" => {
            rest.starts_with(' ')
        }
        "npm" => rest.starts_with(" warn") || rest.starts_with(" WARN"),
        "warning" | "error" => rest.starts_with(": ") || rest.starts_with('['),
        "test" => rest.contains(" ... "),
        "at" => rest.starts_with(' ') && rest.ends_with(')'),
        _ => false,
    }
}

fn is_code(line: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "fn ",
        "pub ",
        "use ",
        "mod ",
        "impl ",
        "struct ",
        "enum ",
        "trait ",
        "let ",
        "match ",
        "def ",
        "class ",
        "import ",
        "from ",
        "return",
        "async ",
        "await ",
        "function ",
        "const ",
        "var ",
        "export ",
        "interface ",
        "type ",
        "func ",
        "package ",
        "public ",
        "private ",
        "protected ",
        "static ",
        "void ",
        "if ",
        "elif ",
        "else",
        "for ",
        "while ",
        "try",
        "except",
        "raise ",
        "throw ",
        "with ",
        "switch ",
        "case ",
        "#include",
        "#define",
        "#[",
        "@",
    ];
    const COMMENTS: &[&str] = &["//", "/*", "*/", "* ", "# ", "<!--", "--- ", "\"\"\""];
    let text = line.trim();
    let indented = line.starts_with([' ', '\t']);
    if COMMENTS.iter().any(|mark| text.starts_with(mark)) {
        return true;
    }
    let closes = text.bytes().all(|b| {
        matches!(
            b,
            b'}' | b'{' | b')' | b'(' | b']' | b'[' | b';' | b',' | b'>'
        )
    });
    let ends =
        text.ends_with(['{', '}', ';', ':', '(', '[', ',', ')', '\\']) || text.ends_with("=>");
    let tag = text.starts_with('<')
        && text[1..].starts_with(|c: char| c == '/' || c == '!' || c.is_ascii_alphabetic())
        || indented && text.ends_with('>') && text.contains("</");
    let assigns = [" = ", " := ", " += ", " == ", " => ", " -> ", "=\""]
        .iter()
        .any(|sign| text.contains(sign));
    let keyword = KEYWORDS.iter().any(|word| text.starts_with(word));
    let calls = text
        .find('(')
        .is_some_and(|at| at > 0 && text.as_bytes()[at - 1].is_ascii_alphanumeric())
        && ends;
    closes || tag || calls || keyword && (ends || assigns) || indented && (ends || assigns) || {
        // `.card {`, `key = value`, `x += 1;` at the left margin.
        text.ends_with('{') || text.ends_with(';') || assigns && !text.contains(": ")
    }
}

/// Runs of lines that are mostly code. A log line ends a run unless code
/// follows at once (a string literal can look like a log line).
fn code_blocks(kinds: &[Line], fences: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut blocks: Vec<Range<usize>> = Vec::new();
    let mut at = 0;
    while at < kinds.len() {
        if kinds[at] != Line::Code {
            at += 1;
            continue;
        }
        let (start, mut end) = (at, at + 1);
        let (mut code, mut other, mut gap, mut logs) = (1, 0, 0, 0);
        for (index, kind) in kinds.iter().enumerate().skip(at + 1) {
            match kind {
                Line::Blank => continue,
                Line::Code => {
                    code += 1;
                    other += gap;
                    (gap, logs) = (0, 0);
                    end = index + 1;
                }
                Line::Plain => gap += 1,
                Line::Log => {
                    gap += 1;
                    logs += 1;
                }
            }
            if gap > MAX_GAP || logs > 1 {
                break;
            }
        }
        if code >= MIN_CODE_LINES && code * 10 >= (code + other) * 6 {
            // The edges of a block carry no signal of their own.
            // Plain lines between two blocks belong to the earlier one.
            let taken = blocks.last().map_or(0, |block| block.end);
            let start = widen(kinds, start, false).max(taken);
            let end = widen(kinds, end, true);
            blocks.push(start..end);
            at = end;
        } else if let Some(fence) = fences.iter().find(|f| (start..end).contains(&f.start)) {
            blocks.push(fence.clone());
            at = fence.end;
        } else {
            at = end;
        }
    }
    blocks
}

/// Takes in up to `MAX_GAP` plain lines next to a block.
fn widen(kinds: &[Line], edge: usize, forward: bool) -> usize {
    let mut edge = edge;
    for _ in 0..MAX_GAP {
        let next = if forward {
            Some(edge)
        } else {
            edge.checked_sub(1)
        };
        match next.and_then(|at| kinds.get(at)) {
            Some(Line::Plain | Line::Blank) if forward => edge += 1,
            Some(Line::Plain | Line::Blank) => edge -= 1,
            _ => break,
        }
    }
    edge
}
