// SPDX-License-Identifier: Apache-2.0
//! The page format of a source item inside a vault: the item's title and
//! body as markdown, followed by one fenced JSON block with its identity.
//!
//! Pages written by the earlier GTS bridge (`## GTS-Metadaten`,
//! `gts-meta`) are read the same way, so a vault that bridge filled keeps
//! working: the connector finds a page by the id in its metadata, never by
//! its slug, and updates it in place.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

pub const META_HEADING: &str = "## Source metadata";
const META_FENCE: &str = "```source-meta";
const LEGACY_HEADING: &str = "## GTS-Metadaten";
const LEGACY_FENCE: &str = "```gts-meta";
const EMPTY: &str = "(no content)";
const LEGACY_EMPTY: &str = "(ohne Inhalt)";
/// First slug segment of every page this connector creates.
pub const SLUG_ROOT: &str = "source";
const MAX_SLUG_BYTES: usize = 128;
const MAX_SEGS: usize = 8;

/// Identity of a source item on its page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageMeta {
    pub v: u32,
    pub id: String,
    pub instance: String,
    pub category: String,
    /// The item's `rev` when the page was written.
    pub version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub h1: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_sha256: Option<String>,
}

/// A parsed page: metadata, title and the item body as the source had it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourcePage {
    pub meta: PageMeta,
    pub title: String,
    pub body: String,
}

pub fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The instance an id belongs to: everything before its first dot.
pub fn instance_of(id: &str) -> Option<&str> {
    id.split_once('.').map(|(i, _)| i).filter(|i| !i.is_empty())
}

/// The category (`kind`) of an id: its second dot-separated part.
pub fn category_of(id: &str) -> &str {
    id.split('.').nth(1).unwrap_or("")
}

fn plain_segment(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('-')
        && !raw.ends_with('-')
        && !raw.contains("--")
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn segment(raw: &str) -> String {
    if plain_segment(raw) {
        return raw.to_owned();
    }
    let mut clean = String::new();
    for c in raw.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            clean.push(c);
        } else if !clean.ends_with('-') {
            clean.push('-');
        }
    }
    let clean = clean.trim_matches('-');
    let clean = if clean.is_empty() { "x" } else { clean };
    format!("{clean}-h{}", &sha256_hex(raw)[..8])
}

/// The slug of a new page for `id`: `source/<instance>/<kind>/<name…>`,
/// at most 8 segments and 128 bytes.
pub fn slug_for(id: &str) -> String {
    let parts: Vec<String> = id.split('.').map(segment).collect();
    let mut segs: Vec<String> = std::iter::once(SLUG_ROOT.to_owned())
        .chain(parts.iter().cloned())
        .collect();
    if segs.len() > MAX_SEGS {
        let tail = segs.split_off(MAX_SEGS - 1).join("-");
        segs.push(tail);
    }
    let slug = segs.join("/");
    if slug.len() <= MAX_SLUG_BYTES {
        return slug;
    }
    let first = parts.first().map_or("x", String::as_str);
    format!("{SLUG_ROOT}/{first}/{}", &sha256_hex(id)[..32])
}

fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = joined.chars().take(120).collect();
    if cut.is_empty() {
        "Untitled".into()
    } else {
        cut
    }
}

fn meta_block(meta: &PageMeta) -> String {
    let json = serde_json::to_string(meta).unwrap_or_else(|_| "{}".into());
    format!("\n\n{META_HEADING}\n\n{META_FENCE}\n{json}\n```\n")
}

/// The page title of an item: its title, else `meta.title`, else its id.
pub fn title_of(id: &str, title: &str, meta: &Map<String, Value>) -> String {
    if !title.trim().is_empty() {
        return one_line(title);
    }
    match meta.get("title").and_then(Value::as_str) {
        Some(t) if !t.trim().is_empty() => one_line(t),
        _ => one_line(id),
    }
}

/// The version of [`render`]. A rev the vault refused under an older
/// version is offered again: the page it would get now may pass.
pub const RENDER_VERSION: u32 = 2;

/// The page of a live item. The item's metadata is kept without person
/// fields and e-mail values (as a mirror sends it): the vault screens pages
/// for personal data, and a source's owner or editor is not page content.
pub fn render(item: &super::wire::Item, instance: &str) -> String {
    let title = title_of(&item.id, &item.title, &item.meta);
    let first = format!("# {title}\n");
    let h1 = item.body.starts_with(&first) || item.body == format!("# {title}");
    let rest = if h1 {
        item.body.get(first.len()..).unwrap_or("")
    } else {
        &item.body
    };
    let category = if item.kind.is_empty() {
        category_of(&item.id).to_owned()
    } else {
        item.kind.clone()
    };
    let meta = PageMeta {
        v: 1,
        id: item.id.clone(),
        instance: instance.to_owned(),
        category,
        version: item.rev.clone(),
        deleted: false,
        frontmatter: Some(without_person_data(&item.meta)),
        h1,
        body_sha256: Some(sha256_hex(&item.body)),
    };
    let text = rest.trim_start_matches('\n').trim_end();
    let text = if text.is_empty() { EMPTY } else { text };
    format!("{first}\n{text}{}", meta_block(&meta))
}

/// The page that withdraws `id` from every instance of the vault.
pub fn render_tombstone(id: &str, instance: &str, version: &str) -> String {
    let meta = PageMeta {
        v: 1,
        id: id.to_owned(),
        instance: instance.to_owned(),
        category: category_of(id).to_owned(),
        version: version.to_owned(),
        deleted: true,
        frontmatter: None,
        h1: false,
        body_sha256: None,
    };
    format!(
        "# Withdrawn: {id}\n\nThis page is no longer shared by its source.{}",
        meta_block(&meta)
    )
}

fn meta_tail(markdown: &str) -> Option<(usize, &str, &'static str)> {
    let found = [(META_HEADING, META_FENCE), (LEGACY_HEADING, LEGACY_FENCE)]
        .into_iter()
        .filter_map(|(heading, fence)| {
            markdown
                .rfind(&format!("\n{heading}\n"))
                .map(|at| (at, fence))
        })
        .max_by_key(|(at, _)| *at)?;
    Some((found.0, &markdown[found.0..], found.1))
}

/// Reads a page this connector (or the earlier GTS bridge) wrote; `None`
/// for any other page or damaged metadata.
pub fn parse(markdown: &str) -> Option<SourcePage> {
    let (at, tail, fence) = meta_tail(markdown)?;
    let start = tail.find(&format!("{fence}\n"))? + fence.len() + 1;
    let end = start + tail[start..].find("\n```")?;
    let meta: PageMeta = serde_json::from_str(&tail[start..end]).ok()?;
    if meta.v != 1 || instance_of(&meta.id) != Some(meta.instance.as_str()) {
        return None;
    }
    let head = &markdown[..at];
    let (first, rest) = head.split_once('\n').unwrap_or((head, ""));
    let title = first.trim_start_matches('#').trim().to_owned();
    let mut rest = rest.trim_start_matches('\n').trim_end();
    if rest == EMPTY || rest == LEGACY_EMPTY {
        rest = "";
    }
    let body = match (meta.h1, rest.is_empty()) {
        (true, true) => format!("# {title}\n"),
        (true, false) => format!("# {title}\n\n{rest}\n"),
        (false, true) => String::new(),
        (false, false) => format!("{rest}\n"),
    };
    Some(SourcePage { meta, title, body })
}

const PERSON_FIELDS: [&str; 6] = [
    "owner",
    "created_by",
    "editor",
    "updated_by",
    "private_owner",
    "allowed_users",
];

fn holds_email(value: &Value) -> bool {
    match value {
        Value::String(s) => looks_like_email(s),
        Value::Array(a) => a.iter().any(holds_email),
        Value::Object(o) => o.values().any(holds_email),
        _ => false,
    }
}

fn looks_like_email(s: &str) -> bool {
    s.split_whitespace().any(|w| {
        let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        w.split_once('@').is_some_and(|(user, host)| {
            !user.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.')
        })
    })
}

/// Metadata without person fields and without any value holding an
/// e-mail address: what may go to another system as a mirror.
pub fn without_person_data(meta: &Map<String, Value>) -> Map<String, Value> {
    meta.iter()
        .filter(|(k, v)| !PERSON_FIELDS.contains(&k.as_str()) && !holds_email(v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The mirror `rev` of a page: its recorded version when that is the
/// contract's 7–64 lowercase hex, else a digest of metadata and body.
pub fn mirror_rev(page: &SourcePage, meta: &Map<String, Value>) -> String {
    let v = &page.meta.version;
    if (7..=64).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return v.clone();
    }
    let json = serde_json::to_string(meta).unwrap_or_default();
    sha256_hex(&format!("{json}\n{}", page.body))
}
