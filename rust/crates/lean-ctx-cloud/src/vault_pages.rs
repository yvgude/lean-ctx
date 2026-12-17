// SPDX-License-Identifier: Apache-2.0
//! The replica reader of the engine's vault-pages provider
//! ([`lean_ctx::core::providers::vault_pages`]): the doc pages of the vault
//! a checkout is linked to, as this machine's replica holds them (verified
//! events, then this engine's queued writes).
//!
//! Local only: nothing here contacts Cloud, signs in or writes an event.
//! A checkout whose vault has no replica yet reads as an error, so the
//! index keeps what it had until `lean-ctx cloud sync` cloned it.

use std::path::Path;

use lean_ctx::core::providers::vault_pages::{VaultPage, VaultReader, VaultSnapshot};

use crate::CloudError;

#[allow(clippy::needless_pass_by_value)] // used as `map_err(text)`
fn text(e: CloudError) -> String {
    e.to_string()
}

/// The vault record of the checkout at `root`, `None` when it is not linked.
fn record_of(
    root: &str,
) -> Result<Option<(crate::CloudStore, lean_ctx::core::vault_map::VaultRecord)>, String> {
    if !crate::local_docs::is_linked(root)? {
        return Ok(None);
    }
    let store = crate::CloudStore::open().map_err(text)?;
    let record = crate::resolution::vault_for_root(&store, Path::new(root)).map_err(text)?;
    Ok(record.map(|record| (store, record)))
}

/// The id of the vault linked to `root`. Reads the vault map only.
pub fn vault_of(root: &str) -> Result<Option<String>, String> {
    Ok(record_of(root)?.map(|(_, record)| record.vault_id))
}

/// The live pages of `root`'s vault from the local replica, links as
/// `/slug`. Of two pages claiming one slug only its owner is read.
pub fn read(root: &str) -> Result<Option<VaultSnapshot>, String> {
    let Some((store, record)) = record_of(root)? else {
        return Ok(None);
    };
    let dir = crate::replica::store::place_dir(store.data_dir(), &record.vault_id);
    if !dir.join("replica.db").exists() {
        return Err(format!(
            "@{}/{} has no replica here yet: run `lean-ctx cloud sync` first",
            record.ns, record.name
        ));
    }
    let (mk, _) = crate::replica::crypt::master_key(store.config_dir(), false).map_err(text)?;
    let (replica, _) =
        crate::replica::Replica::open(store.data_dir(), &record.vault_id, &mk).map_err(text)?;
    let space = crate::docs::space(&replica).map_err(text)?;
    let slug_of = |id: &str| space.pages.get(id).map(|p| p.slug().to_owned());
    let pages = space
        .by_slug
        .iter()
        .filter_map(|(slug, id)| {
            let page = space.pages.get(id)?;
            Some(VaultPage {
                slug: slug.clone(),
                title: page.title().to_owned(),
                markdown: lean_ctx_doc::links::to_slugs(&page.markdown(), slug_of),
            })
        })
        .collect();
    Ok(Some(VaultSnapshot {
        vault: record.vault_id,
        pages,
    }))
}

/// Install this reader into the engine (from `register_hooks`).
pub fn register() {
    lean_ctx::core::providers::vault_pages::register_reader(VaultReader { vault_of, read });
}
