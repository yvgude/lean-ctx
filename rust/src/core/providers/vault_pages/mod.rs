// SPDX-License-Identifier: Apache-2.0
//! Vault pages: the doc pages of the vault a checkout is linked to, read
//! from this machine's LOCAL replica and indexed as passages, so
//! `ctx_semantic_search` finds them beside the code.
//!
//! Local only: the replica is read on this machine (the Cloud crate
//! registers the reader, [`register_reader`]); nothing is uploaded, no
//! server-side index exists and no content is fetched over the network.
//! Pages are confidential project knowledge: they reach the stores only
//! through the consolidation pipeline and its admission, carry a provider
//! origin per passage, and every serve re-admits them.
//!
//! Generic over pages; a format adapter reads a page's own metadata. The
//! GTS adapter (`gts`, below) cuts the `## GTS-Metadaten` section off (never
//! indexed), cites a brain by its `meta.id`, revises by `version` and
//! `body_sha256`, and drops a `deleted: true` tombstone from the index.

pub mod glossary;
pub mod index;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::provider_trait::{CapabilityLevel, ConnectorDescriptor, ContextProvider};
use super::{ProviderItem, ProviderParams, ProviderResult};

/// Provider id, and the scheme of every chunk URI (`vault://…`).
pub const PROVIDER_ID: &str = "vault";
/// The one resource: page passages. Read as wiki input by admission.
pub const PAGES: &str = "pages";
/// A passage spans at most this many lines; a longer section is cut.
const MAX_PASSAGE_LINES: usize = 40;

/// One page as the local replica holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultPage {
    pub slug: String,
    pub title: String,
    /// `# {title}\n` and the section bodies, links as `/slug`.
    pub markdown: String,
}

/// The live pages of the vault linked to a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSnapshot {
    /// The vault's stable id (the place id), part of the source binding.
    pub vault: String,
    pub pages: Vec<VaultPage>,
}

/// Reads the linked vault of a checkout from the local replica. Registered
/// by the Cloud crate, which sits above the engine.
#[derive(Clone, Copy)]
pub struct VaultReader {
    /// The id of the vault linked to the checkout at `root`, `Ok(None)` when
    /// none is. Reads local configuration only.
    pub vault_of: fn(&str) -> Result<Option<String>, String>,
    /// The vault's live pages from the local replica, `Ok(None)` when the
    /// checkout is not linked. Never contacts Cloud.
    pub read: fn(&str) -> Result<Option<VaultSnapshot>, String>,
}

static READER: OnceLock<VaultReader> = OnceLock::new();

/// Install the replica reader. The first registration wins.
pub fn register_reader(reader: VaultReader) {
    let _ = READER.set(reader);
}

fn reader() -> Option<&'static VaultReader> {
    READER.get()
}

/// What a page's own metadata says, read by its format adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageFormat {
    /// Byte offset where the indexed text ends (metadata follows).
    pub body_end: usize,
    /// The id a passage is cited by.
    pub citation: String,
    /// Changes exactly when the page must be indexed again.
    pub revision: String,
    /// A withdrawn page: not indexed, removed when it was.
    pub deleted: bool,
    /// A body that stands for "no content" in this format.
    pub empty_body: Option<&'static str>,
}

impl PageFormat {
    /// Any page: indexed whole, cited by slug, revised by its text.
    fn generic(slug: &str, text: &str, body_end: usize) -> Self {
        Self {
            body_end,
            citation: slug.to_owned(),
            revision: format!("md:{}", blake3::hash(text.as_bytes()).to_hex()),
            deleted: false,
            empty_body: None,
        }
    }

    fn of(page: &VaultPage) -> Self {
        gts::read(&page.slug, &page.markdown)
            .unwrap_or_else(|| Self::generic(&page.slug, &page.markdown, page.markdown.len()))
    }
}

/// A page as the index sees it: its revision and its passages.
#[derive(Debug, Clone)]
pub(crate) struct PageEntry {
    pub slug: String,
    pub revision: String,
    pub deleted: bool,
    pub items: Vec<ProviderItem>,
}

/// The page's passages as provider items: id `{slug}#L{a}-{b}` (1-based
/// lines of the page markdown), titled with the page, section, citation
/// and line range. A deleted page has none.
pub(crate) fn page_entry(page: &VaultPage) -> PageEntry {
    let format = PageFormat::of(page);
    let items = if format.deleted {
        Vec::new()
    } else {
        passages(&page.markdown[..format.body_end], format.empty_body)
            .into_iter()
            .map(|p| passage_item(page, &format.citation, p))
            .collect()
    };
    PageEntry {
        slug: page.slug.clone(),
        revision: format.revision,
        deleted: format.deleted,
        items,
    }
}

/// Admit the replica's pages as external wiki input before anything is
/// cut, selected or indexed: each page's title and indexable body pass
/// the current admission policy under the vault origin (`InputKind::Wiki`).
/// A page the policy withholds is left out, as if the replica had dropped
/// it, so its passages leave the index. The metadata section is never
/// indexed or delivered and is kept as read, so the format adapter still
/// sees the revision and the `deleted` flag; a tombstone keeps its text.
pub(crate) fn admit(snapshot: VaultSnapshot) -> VaultSnapshot {
    use crate::core::context_admission::admit_source;
    use crate::core::context_admission::origin::{InputKind, InputOrigin, SourceClass};
    let class = SourceClass::External(InputOrigin::new(InputKind::Wiki, "vault:pages"));
    let pages = snapshot
        .pages
        .into_iter()
        .filter_map(|page| {
            let format = PageFormat::of(&page);
            if format.deleted {
                return Some(page);
            }
            let label = format!("provider:{PROVIDER_ID}/{PAGES}/{}", page.slug);
            let (body, meta) = page.markdown.split_at(format.body_end);
            let body = admit_source(body, &label, false, &class);
            let title = admit_source(&page.title, &label, false, &class);
            if let (Ok(body), Ok(title)) = (body, title) {
                Some(VaultPage {
                    markdown: format!("{body}{meta}"),
                    title,
                    slug: page.slug,
                })
            } else {
                tracing::debug!("[vault-pages] admission withheld {}", page.slug);
                None
            }
        })
        .collect();
    VaultSnapshot {
        vault: snapshot.vault,
        pages,
    }
}

/// Every page of `snapshot`, by slug (deterministic order).
pub(crate) fn entries(snapshot: &VaultSnapshot) -> Vec<PageEntry> {
    let mut out: Vec<PageEntry> = snapshot.pages.iter().map(page_entry).collect();
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    out.dedup_by(|a, b| a.slug == b.slug);
    out
}

/// The page slug of a passage id (`{slug}#L{a}-{b}`).
pub(crate) fn slug_of_item(item_id: &str) -> &str {
    item_id.rsplit_once("#L").map_or(item_id, |(slug, _)| slug)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Passage {
    first: usize,
    last: usize,
    heading: Option<String>,
    text: String,
}

fn passage_item(page: &VaultPage, citation: &str, p: Passage) -> ProviderItem {
    let range = format!("L{}-{}", p.first, p.last);
    let section = p.heading.map(|h| format!(" — {h}")).unwrap_or_default();
    ProviderItem {
        id: format!("{}#{range}", page.slug),
        title: format!(
            "{}{section} ({citation}, lines {}-{})",
            page.title, p.first, p.last
        ),
        url: Some(format!("vault:/{}#{range}", page.slug)),
        labels: vec![citation.to_owned()],
        body: Some(p.text),
        ..ProviderItem::default()
    }
}

fn heading_text(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    let rest = line[hashes..].strip_prefix(' ')?;
    ((1..=6).contains(&hashes) && !rest.trim().is_empty()).then(|| rest.trim().to_owned())
}

/// Passages of `text` (a page's indexed markdown): one per section, a long
/// section cut every [`MAX_PASSAGE_LINES`] lines. Line 1 (`# title`) is the
/// page title every passage carries; blank edges are trimmed; a passage of
/// only `empty_body` is none.
fn passages(text: &str, empty_body: Option<&str>) -> Vec<Passage> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut push = |start: usize, end: usize, heading: Option<String>| {
        let span = &lines[start..end];
        let Some(lead) = span.iter().position(|l| !l.trim().is_empty()) else {
            return;
        };
        let tail = span
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .unwrap_or(lead);
        let body = span[lead..=tail].join("\n");
        if empty_body.is_some_and(|e| body.trim() == e) {
            return;
        }
        out.push(Passage {
            first: start + lead + 1,
            last: start + tail + 1,
            heading,
            text: body,
        });
    };
    let (mut start, mut start_heading, mut current) = (1usize, None, None::<String>);
    let mut fenced = false;
    for (i, line) in lines.iter().enumerate().skip(1) {
        let heading = if fenced { None } else { heading_text(line) };
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        if (heading.is_some() && i > start) || i - start >= MAX_PASSAGE_LINES {
            push(start, i, start_heading.take());
            start = i;
            start_heading.clone_from(&current);
        }
        if let Some(h) = heading {
            if i == start {
                start_heading = Some(h.clone());
            }
            current = Some(h);
        }
    }
    if start < lines.len() {
        push(start, lines.len(), start_heading);
    }
    out
}

/// The source binding of `root`'s linked vault: a one-way tag of the
/// canonical checkout and the vault id. Another checkout or vault is
/// another source.
fn binding(root: &Path, vault: &str) -> String {
    let canonical = crate::core::pathutil::safe_canonicalize_or_self(root);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"lean-ctx/vault-pages/v1\0");
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(vault.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// The pages of the vault linked to one checkout.
pub struct VaultPagesProvider {
    root: PathBuf,
    /// A snapshot the index pass read once for this acquisition. A
    /// re-authorization never uses it: it reads the replica again.
    acquired: Option<VaultSnapshot>,
}

impl VaultPagesProvider {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            acquired: None,
        }
    }

    pub(crate) fn with_snapshot(root: &Path, snapshot: VaultSnapshot) -> Self {
        Self {
            root: root.to_path_buf(),
            acquired: Some(snapshot),
        }
    }

    fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn vault_id(&self) -> Option<String> {
        if let Some(snapshot) = &self.acquired {
            return Some(snapshot.vault.clone());
        }
        (reader()?.vault_of)(&self.root_text()).ok().flatten()
    }

    fn read_replica(&self) -> Result<VaultSnapshot, String> {
        let reader = reader().ok_or("vault pages need the Cloud connector")?;
        (reader.read)(&self.root_text())?
            .map(admit)
            .ok_or_else(|| "this checkout is not linked to a vault".into())
    }

    fn result(items: Vec<ProviderItem>, truncated: bool) -> ProviderResult {
        ProviderResult {
            provider: PROVIDER_ID.into(),
            resource_type: PAGES.into(),
            total_count: Some(items.len()),
            items,
            truncated,
        }
    }
}

impl ContextProvider for VaultPagesProvider {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn display_name(&self) -> &'static str {
        "Vault pages"
    }

    fn supported_actions(&self) -> &[&str] {
        &[PAGES]
    }

    /// Passages of the live, not withdrawn pages; `id` narrows to one page
    /// (slug) or passage, `query` to passages containing it, `limit` caps.
    fn execute(&self, action: &str, params: &ProviderParams) -> Result<ProviderResult, String> {
        if action != PAGES {
            return Err(format!("vault: unknown action '{action}' (use: pages)"));
        }
        let snapshot = match &self.acquired {
            Some(snapshot) => snapshot.clone(),
            None => self.read_replica()?,
        };
        let needle = params.query.as_deref().map(str::to_lowercase);
        let mut items: Vec<ProviderItem> = entries(&snapshot)
            .into_iter()
            .flat_map(|entry| entry.items)
            .filter(|item| {
                params
                    .id
                    .as_deref()
                    .is_none_or(|id| item.id == id || slug_of_item(&item.id) == id)
            })
            .filter(|item| {
                needle.as_deref().is_none_or(|q| {
                    item.title.to_lowercase().contains(q)
                        || item
                            .body
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(q)
                })
            })
            .collect();
        let limit = params.limit.unwrap_or(usize::MAX);
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok(Self::result(items, truncated))
    }

    fn reuse_binding(&self, action: &str, _params: &ProviderParams) -> Option<String> {
        (action == PAGES)
            .then(|| self.vault_id())
            .flatten()
            .map(|v| binding(&self.root, &v))
    }

    /// The passage as the replica holds it now: read again, never from a
    /// snapshot. A withdrawn or dropped page has no passage.
    fn reacquire_item(
        &self,
        action: &str,
        _params: &ProviderParams,
        item_id: &str,
    ) -> Result<ProviderResult, String> {
        if action != PAGES {
            return Err(format!("vault: unknown action '{action}'"));
        }
        let snapshot = self.read_replica()?;
        let slug = slug_of_item(item_id);
        let items = snapshot
            .pages
            .iter()
            .filter(|page| page.slug == slug)
            .flat_map(|page| page_entry(page).items)
            .filter(|item| item.id == item_id)
            .collect();
        Ok(Self::result(items, false))
    }

    fn cache_ttl_secs(&self) -> u64 {
        0
    }

    /// The background index pass ([`index`]) is the one writer: it removes
    /// withdrawn and dropped pages, which a listing cannot.
    fn consolidates(&self, _action: &str) -> bool {
        false
    }

    fn descriptor(&self) -> ConnectorDescriptor {
        descriptor()
    }

    fn requires_auth(&self) -> bool {
        false
    }

    fn is_available(&self) -> bool {
        self.vault_id().is_some()
    }
}

pub(crate) fn descriptor() -> ConnectorDescriptor {
    use CapabilityLevel as L;
    ConnectorDescriptor {
        principal_binding: "none: the local user's vault replica, selected by the checkout's Cloud link",
        search: L::Partial,
        list: L::Supported,
        get: L::Supported,
        delta: L::Supported,
        revalidate_acl: L::Unsupported,
        revalidate_revision: L::Supported,
        delete_event: L::Supported,
        content_trust: ConnectorDescriptor::UNTRUSTED,
        write_surface: ConnectorDescriptor::NO_WRITES,
        failure_policy: ConnectorDescriptor::FAIL_CLOSED,
        notes: "reads the local replica only, never the network; search is a substring filter (ranking is the index's); \
                no principal, so no ACL to re-check: personal-local use only, withheld from governed reuse",
    }
}

/// The GTS page format: a GTS knowledge page ("brain") travels through a
/// vault as `# {title}\n\n{body}` followed by a trailing `## GTS-Metadaten`
/// section with one fenced ```` ```gts-meta ```` JSON block (`v`, `id`,
/// `instance`, `category`, `version`, `deleted?`, `body_sha256?`, …).
/// Format of record: the GTS bridge (`leanctx-bridge/src/page.ts`).
///
/// The adapter only reads: where the indexed text ends (the metadata
/// section is never indexed), the citation id, the revision and whether
/// the page is a tombstone.
mod gts {
    use serde_json::Value;

    use super::PageFormat;

    /// The heading that opens the metadata section (`META_HEADING`).
    pub(super) const META_HEADING: &str = "## GTS-Metadaten";
    const META_FENCE: &str = "```gts-meta";
    /// The bridge's body of a brain without content.
    const EMPTY_BODY: &str = "(ohne Inhalt)";

    /// The page's format when its markdown ends with a GTS metadata section.
    /// `None` for any other page. A metadata section that does not parse still
    /// ends the indexed text there (its bytes are metadata, never content);
    /// the page then reads as a generic page.
    pub(super) fn read(slug: &str, markdown: &str) -> Option<PageFormat> {
        let at = markdown.rfind(&format!("\n{META_HEADING}\n"))?;
        let body_end = at + 1;
        let Some(meta) = parse_meta(&markdown[at..]) else {
            return Some(PageFormat::generic(slug, &markdown[..body_end], body_end));
        };
        let text = |k: &str| meta.get(k).and_then(Value::as_str).unwrap_or_default();
        let id = text("id");
        let version = text("version");
        Some(PageFormat {
            body_end,
            citation: id.to_owned(),
            revision: format!("gts:{version}:{}", text("body_sha256")),
            deleted: meta.get("deleted").and_then(Value::as_bool) == Some(true),
            empty_body: Some(EMPTY_BODY),
        })
    }

    /// The meta JSON of the section starting at `tail`, when it is a valid
    /// v1 block whose id belongs to its instance (the bridge's `parsePage`).
    fn parse_meta(tail: &str) -> Option<serde_json::Map<String, Value>> {
        let open = format!("{META_FENCE}\n");
        let start = tail.find(&open)? + open.len();
        let end = start + tail[start..].find("\n```")?;
        let Value::Object(meta) = serde_json::from_str(&tail[start..end]).ok()? else {
            return None;
        };
        let instance = meta.get("instance")?.as_str()?;
        let id = meta.get("id")?.as_str()?;
        let valid = meta.get("v").and_then(Value::as_u64) == Some(1)
            && !instance.is_empty()
            && id.starts_with(&format!("{instance}."))
            && meta.get("version").is_some_and(Value::is_string);
        valid.then_some(meta)
    }
}

#[cfg(test)]
mod tests;
