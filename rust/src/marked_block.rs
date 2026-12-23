use std::path::Path;

/// Byte span (start, end-exclusive) of the first line whose *trimmed* content
/// equals `marker` (GL #1158). Marker detection must be line-based: a prose
/// mention like "(see the `<!-- lean-ctx -->` block below)" matched the old
/// substring search first, so block surgery deleted everything between the
/// mention and the real end marker — silent user-content loss.
pub fn marker_line_span(content: &str, marker: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        if line.trim() == marker {
            return Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    None
}

/// True when `content` carries `marker` as a whole (trimmed) line — the only
/// form the writers emit. Use instead of `content.contains(marker)` wherever
/// "this file has the block" is meant.
pub fn contains_marker_line(content: &str, marker: &str) -> bool {
    marker_line_span(content, marker).is_some()
}

/// Byte span of the first complete block: a `start` line up to and including
/// the `end` line after it, with no other `start` line in between. A `start`
/// line that never gets its `end` (a half-deleted block) opens nothing: the
/// lines below it are the user's, not part of a block that begins further down.
pub fn block_span(content: &str, start: &str, end: &str) -> Option<(usize, usize)> {
    let mut open = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let after = offset + line.len();
        let marker = line.trim();
        if marker == start {
            open = Some(offset);
        } else if marker == end
            && let Some(from) = open
        {
            return Some((from, after));
        }
        offset = after;
    }
    None
}

/// `content` without the complete blocks whose first and last line `is_start`
/// and `is_end` recognize (both get the trimmed line). Every other byte stays,
/// also a block without its last line, see [`block_span`].
pub fn remove_blocks_where(
    content: &str,
    is_start: impl Fn(&str) -> bool,
    is_end: impl Fn(&str) -> bool,
) -> String {
    let mut out = String::with_capacity(content.len());
    let mut open = None;
    for line in content.split_inclusive('\n') {
        let marker = line.trim();
        if is_start(marker) {
            open = Some(out.len());
        }
        out.push_str(line);
        if is_end(marker)
            && let Some(from) = open.take()
        {
            out.truncate(from);
        }
    }
    out
}

/// `content` with its first complete block replaced where it stands by `block`
/// (which ends in a newline), or with `block` appended when there is none.
pub fn upsert_in_place(content: &str, start: &str, end: &str, block: &str) -> String {
    if let Some((from, to)) = block_span(content, start, end) {
        return format!("{}{block}{}", &content[..from], &content[to..]);
    }
    let separator = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{content}{separator}{block}")
}

/// `text` with `original`'s line endings: a file the user keeps in CRLF gets
/// CRLF back from a rewrite instead of mixed endings.
pub fn with_line_endings_of(original: &str, text: String) -> String {
    if original.contains("\r\n") {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text
    }
}

/// Write a marked-block file of the user's (often a shell profile): atomically,
/// with its permission bits, and only while it still holds `base`. A failure is
/// always reported, also when `quiet`.
fn write_reported(path: &Path, base: Option<&str>, content: &str, label: &str) -> bool {
    match crate::config_io::write_edited_without_backup(path, base, content, true) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("  ! {label}: could not write {}: {e}", path.display());
            false
        }
    }
}

/// Insert or refresh the marked block. A file that exists but cannot be read
/// (permissions, not UTF-8) is left as it is: writing would replace all of the
/// user's content with the block.
pub fn upsert(path: &Path, start: &str, end: &str, block: &str, quiet: bool, label: &str) {
    let base = match crate::config_io::read_existing_config(path) {
        Ok(base) => base,
        Err(e) => {
            eprintln!("  ! {label}: {e}");
            return;
        }
    };
    let existing = base.as_deref().unwrap_or_default();

    if block_span(existing, start, end).is_some() {
        let cleaned = remove_content(existing, start, end);
        let out = if contains_marker_line(&cleaned, start) {
            // Moved to the end, the block would leave a half one above to pair
            // with a later end line on the next run.
            upsert_in_place(existing, start, end, &format!("{block}\n"))
        } else {
            let mut out = cleaned.trim_end().to_string();
            if !out.is_empty() {
                out.push('\n');
            }
            out.push('\n');
            out.push_str(block);
            out.push('\n');
            out
        };
        if write_reported(path, base.as_deref(), &out, label) && !quiet {
            println!("  Updated {label}");
        }
    } else {
        let mut out = existing.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(block);
        out.push('\n');
        if write_reported(path, base.as_deref(), &out, label) && !quiet {
            eprintln!("  Installed {label}");
        }
    }
}

/// Remove the marked block. Returns whether the file was changed: `false` also
/// when the write was refused or the block has no end line, which is reported.
pub fn remove_from_file(path: &Path, start: &str, end: &str, quiet: bool, label: &str) -> bool {
    let existing = match crate::config_io::read_existing_config(path) {
        Ok(Some(existing)) => existing,
        Ok(None) => return false,
        Err(e) => {
            eprintln!("  ! {label}: {e}");
            return false;
        }
    };
    if !contains_marker_line(&existing, start) {
        return false;
    }
    if block_span(&existing, start, end).is_none() {
        eprintln!(
            "  ! {label}: {} has the line `{start}` without `{end}`; left as it is, remove the block by hand",
            path.display()
        );
        return false;
    }
    let cleaned = remove_all_content(&existing, start, end);
    if contains_marker_line(&cleaned, start) {
        eprintln!(
            "  ! {label}: {} still has the line `{start}` without `{end}`; remove that block by hand",
            path.display()
        );
    }
    let cleaned = cleaned.trim_end().to_owned() + "\n";
    let removed = write_reported(path, Some(&existing), &cleaned, label);
    if removed && !quiet {
        println!("  Removed {label}");
    }
    removed
}

/// `content` without its complete blocks. What follows a block is searched on
/// its own: joined first, a start line above the block could pair with an end
/// line below it, and the user's text in between would go.
pub fn remove_all_content(content: &str, start: &str, end: &str) -> String {
    match block_span(content, start, end) {
        Some((_, to)) => {
            let rest = remove_all_content(&content[to..], start, end);
            remove_content(&format!("{}{rest}", &content[..to]), start, end)
        }
        None => content.to_string(),
    }
}

pub fn remove_content(content: &str, start: &str, end: &str) -> String {
    match block_span(content, start, end) {
        Some((si, end_after)) => {
            let before = content[..si].trim_end_matches('\n');
            let after = content[end_after..].trim_start_matches('\n');
            let mut out = before.to_string();
            if !after.is_empty() {
                out.push('\n');
                out.push_str(after);
            }
            out
        }
        None => content.to_string(),
    }
}

/// Replace the region between `start` and `end` markers with `replacement`
/// (trim-aware newlines). If markers are missing or invalid, returns `content` unchanged.
pub fn replace_marked_block(content: &str, start: &str, end: &str, replacement: &str) -> String {
    match block_span(content, start, end) {
        Some((si, end_after)) => {
            let before = &content[..si];
            let after = &content[end_after..];
            let mut out = String::new();
            out.push_str(before.trim_end_matches('\n'));
            out.push('\n');
            out.push('\n');
            out.push_str(replacement.trim_end_matches('\n'));
            out.push('\n');
            out.push_str(after.trim_start_matches('\n'));
            out
        }
        None => content.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_content_works() {
        let content = "before\n# >>> start >>>\nhook content\n# <<< end <<<\nafter\n";
        let cleaned = remove_content(content, "# >>> start >>>", "# <<< end <<<");
        assert!(!cleaned.contains("hook content"));
        assert!(cleaned.contains("before"));
        assert!(cleaned.contains("after"));
    }

    #[test]
    fn remove_content_preserves_when_missing() {
        let content = "no hook here\n";
        let cleaned = remove_content(content, "# >>> start >>>", "# <<< end <<<");
        assert_eq!(cleaned, content);
    }

    // --- GL #1158: markers match as whole lines only ---

    const START: &str = "<!-- lean-ctx -->";
    const END: &str = "<!-- /lean-ctx -->";

    /// The exact live-repro shape: the project AGENTS.md mentions the marker
    /// in prose ("see the `<!-- lean-ctx -->` block below") ABOVE dozens of
    /// lines of user content, followed by the real block. The old substring
    /// match anchored at the prose mention and deleted everything in between.
    fn agents_md_with_prose_mention() -> String {
        format!(
            "# Context Layer\n\n\
             The table is auto-injected (see the `{START}` block below) — it is\n\
             deliberately not duplicated here.\n\n\
             ## Development Workflow\n\n\
             1. build\n2. test\n\n\
             {START}\n## lean-ctx\nold pointer\n{END}\n"
        )
    }

    #[test]
    fn prose_marker_mention_is_not_a_block() {
        let prose_only = format!("docs: cite `{START}` and `{END}` in text\n");
        assert!(!contains_marker_line(&prose_only, START));
        let real = format!("{START}\nbody\n{END}\n");
        assert!(contains_marker_line(&real, START));
    }

    #[test]
    fn replace_marked_block_survives_prose_mention() {
        let content = agents_md_with_prose_mention();
        let updated = replace_marked_block(&content, START, END, &format!("{START}\nnew\n{END}"));
        assert!(
            updated.contains("## Development Workflow") && updated.contains("2. test"),
            "user content between prose mention and real block must survive:\n{updated}"
        );
        assert!(updated.contains("see the `<!-- lean-ctx -->` block below"));
        assert!(updated.contains("new"), "block itself must be replaced");
        assert!(!updated.contains("old pointer"));
    }

    #[test]
    fn remove_content_survives_prose_mention() {
        let content = agents_md_with_prose_mention();
        let cleaned = remove_content(&content, START, END);
        assert!(cleaned.contains("## Development Workflow"));
        assert!(cleaned.contains("see the `<!-- lean-ctx -->` block below"));
        assert!(!cleaned.contains("old pointer"));
    }

    /// A profile that is not UTF-8 was read as empty and replaced by the block.
    #[test]
    fn a_profile_that_cannot_be_read_as_text_stays_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join(".zshrc");
        let original = b"# caf\xe9\nexport EDITOR=vi\n<!-- lean-ctx -->\nold\n<!-- /lean-ctx -->\n";
        std::fs::write(&profile, original).unwrap();

        upsert(&profile, START, END, "block", true, "test");
        assert_eq!(std::fs::read(&profile).unwrap(), original);
        assert!(!remove_from_file(&profile, START, END, true, "test"));
        assert_eq!(std::fs::read(&profile).unwrap(), original);
    }

    #[test]
    fn end_marker_before_start_is_ignored() {
        // A stray end marker above the real block must not create a bogus span.
        let content = format!("{END}\nuser\n{START}\nbody\n{END}\n");
        let cleaned = remove_content(&content, START, END);
        assert!(cleaned.contains("user"));
        assert!(!cleaned.contains("body"));
    }

    /// A start line without its end line (half-deleted by hand): the next
    /// install appended a block, and the one after that deleted from the
    /// orphan to the new end line, with the user's lines in between.
    #[test]
    fn an_unfinished_block_never_takes_user_lines_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".zshrc");
        let orphan = format!("a\n{START}\nhalf\nexport MINE=1\n");
        std::fs::write(&path, &orphan).unwrap();

        assert!(!remove_from_file(&path, START, END, true, "test"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), orphan);
        for body in ["one", "two"] {
            let block = format!("{START}\n{body}\n{END}");
            upsert(&path, START, END, &block, true, "test");
            let now = std::fs::read_to_string(&path).unwrap();
            assert_eq!(now, format!("{orphan}\n{block}\n"));
            assert_eq!(
                upsert_in_place(&now, START, END, "new\n"),
                format!("{orphan}\nnew\n")
            );
        }
        assert!(remove_from_file(&path, START, END, true, "test"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), orphan);

        // Half a block above and half a one below: removing the complete one
        // between them must not join the two.
        let halves = format!("{START}\nmine 1\n{START}\nbody\n{END}\nmine 2\n{END}\n");
        let kept = remove_all_content(&halves, START, END);
        assert_eq!(kept, format!("{START}\nmine 1\nmine 2\n{END}\n"));
        std::fs::write(&path, &halves).unwrap();
        for body in ["one", "two"] {
            let block = format!("{START}\n{body}\n{END}");
            upsert(&path, START, END, &block, true, "test");
            let now = std::fs::read_to_string(&path).unwrap();
            assert!(now.contains("mine 1") && now.contains("mine 2") && now.contains(body));
        }
    }
}
