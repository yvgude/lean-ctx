// SPDX-License-Identifier: Apache-2.0
//! Signed channel selection; package keys are delegated only for one digest.

use super::{InstallError, Result, channel, install, manifest, sha256, trust_key, verify_kind};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: String,
    channel: String,
    sequence: u64,
    expires_unix_ms: u64,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    target: String,
    manifest_sha256: String,
    artifact_key_hex: String,
    archive_url: String,
    manifest_url: String,
    signature_url: String,
    /// Additive and optional: the base URL of the companion directory of a
    /// v4 package (`<base>/<file name>`). A catalog without it is read and
    /// verified exactly as before; the signature covers the catalog bytes,
    /// so only a newly signed catalog can carry it. It names a location and
    /// nothing else: which files exist, how long they are and what they
    /// hash to comes from the signed manifest this entry pins.
    #[serde(default)]
    semantic_models_url: Option<String>,
}

/// Raw, signed authority retained beside each commercial package. This is not
/// trusted merely because it lives in a private directory or global config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delegation {
    document: String,
    signature_hex: String,
    signer_key_hex: String,
}

pub(super) struct Admission {
    pub(super) receipt: ChannelReceipt,
    pub(super) anchor: [u8; 32],
    pub(super) delegation: Option<Delegation>,
    /// Read from a bundle on disk rather than fetched now.
    pub(super) bundled: bool,
    /// The user asked for an older channel sequence than the active one.
    pub(super) downgrade: bool,
}

/// A package shipped as files: the root-signed catalog of its channel and
/// this host target's package, read without any network.
pub(crate) struct Bundle {
    pub(super) catalog: Vec<u8>,
    pub(super) catalog_signature: Vec<u8>,
    pub(super) archive: Vec<u8>,
    pub(super) manifest: Vec<u8>,
    pub(super) signature: Vec<u8>,
}

fn host_target() -> Result<&'static str> {
    let env = if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    };
    package_target(std::env::consts::ARCH, std::env::consts::OS, env)
        .ok_or(InstallError::PlatformUnavailable)
}

/// The package target a host of this architecture, OS and C environment
/// runs. A runtime is a separate executable spoken to over stdin/stdout, so
/// only the OS has to run it: on Linux the C library decides (a glibc binary
/// does not run on musl), on Windows any x86_64 host runs the MSVC package.
/// The official `x86_64-pc-windows-gnu` build has no package of its own and
/// would otherwise report every Cockpit as `verification_failed` (#2203).
fn package_target(arch: &str, os: &str, env: &str) -> Option<&'static str> {
    match (arch, os, env) {
        ("aarch64", "macos", _) => Some("aarch64-apple-darwin"),
        ("x86_64", "macos", _) => Some("x86_64-apple-darwin"),
        ("aarch64", "linux", "gnu") => Some("aarch64-unknown-linux-gnu"),
        ("x86_64", "linux", "gnu") => Some("x86_64-unknown-linux-gnu"),
        ("aarch64", "linux", "musl") => Some("aarch64-unknown-linux-musl"),
        ("x86_64", "linux", "musl") => Some("x86_64-unknown-linux-musl"),
        ("x86_64", "windows", "msvc" | "gnu") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn authenticated(
    raw: &[u8],
    signature: &[u8],
    key: &[u8; 32],
    production: bool,
) -> Result<Catalog> {
    if raw.len() > 65_536 {
        return Err(InstallError::Size);
    }
    manifest::verify_signature(
        raw,
        signature,
        key,
        if production {
            b"leanctx-runtime-channel-v2\0"
        } else {
            b"leanctx-runtime-channel-v1\0"
        },
    )?;
    let catalog: Catalog =
        serde_json::from_slice(raw).map_err(|_| InstallError::ChannelMismatch)?;
    if catalog.schema
        != if production {
            "leanctx.runtime-channel/v2"
        } else {
            "leanctx.runtime-channel/v1"
        }
        || catalog.channel != if production { "production" } else { "staging" }
        || catalog.sequence == 0
        || catalog.expires_unix_ms == 0
        || catalog.releases.is_empty()
        || catalog.releases.len() > 8
    {
        return Err(InstallError::ChannelMismatch);
    }
    let mut targets = std::collections::BTreeSet::new();
    if catalog.releases.iter().any(|release| {
        !targets.insert(&release.target)
            || !super::is_digest(&release.manifest_sha256, 64)
            || !super::is_digest(&release.artifact_key_hex, 64)
    }) {
        return Err(InstallError::ChannelMismatch);
    }
    Ok(catalog)
}

fn receipt(catalog: &Catalog, raw: &[u8], key: &[u8; 32]) -> ChannelReceipt {
    ChannelReceipt {
        sequence: catalog.sequence,
        catalog_sha256: sha256(raw),
        root_key_sha256: sha256(key),
        expires_unix_ms: catalog.expires_unix_ms,
    }
}

impl Delegation {
    /// No current-time expiry check here: expiry limits new selection, not
    /// execution of a previously authenticated installed package.
    pub(super) fn verify(
        &self,
        selected: &str,
        trusted: &super::rotation::TrustedRoot,
    ) -> Result<([u8; 32], ChannelReceipt)> {
        let key = trust_key(&self.signer_key_hex)?;
        if !super::is_digest(&self.signature_hex, 128) {
            return Err(InstallError::Signature);
        }
        let signature = hex::decode(&self.signature_hex).map_err(|_| InstallError::Signature)?;
        let catalog = authenticated(self.document.as_bytes(), &signature, &key, true)?;
        if !trusted.admits_catalog_key(&key, catalog.sequence) {
            return Err(InstallError::Signature);
        }
        let target = host_target()?;
        let release = catalog
            .releases
            .iter()
            .find(|release| release.target == target && release.manifest_sha256 == selected)
            .ok_or(InstallError::Manifest)?;
        Ok((
            trust_key(&release.artifact_key_hex)?,
            receipt(&catalog, self.document.as_bytes(), &key),
        ))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ChannelReceipt {
    pub(super) sequence: u64,
    catalog_sha256: String,
    root_key_sha256: String,
    expires_unix_ms: u64,
}

impl ChannelReceipt {
    pub(super) fn rooted_in(&self, trusted: &super::rotation::TrustedRoot) -> bool {
        trusted.roots.contains(&self.root_key_sha256)
    }

    /// `fresh`: the catalog must not have expired. A bundled catalog ships
    /// with the Engine and may be older than its window; root, sequence and
    /// rollback are checked all the same. An older sequence than the active
    /// one needs `downgrade` ([`InstallError::Downgrade`] otherwise); the
    /// root's minimum sequence holds either way.
    pub(super) fn admit(
        &self,
        previous: Option<&Self>,
        trusted: &super::rotation::TrustedRoot,
        fresh: bool,
        downgrade: bool,
    ) -> Result<()> {
        if self.sequence == 0
            || self.sequence < trusted.minimum_sequence
            || self.root_key_sha256 != sha256(&trusted.key)
            || fresh && self.expires_unix_ms <= now_ms()?
            || previous.is_some_and(|old| {
                !trusted.roots.contains(&old.root_key_sha256)
                    || self.sequence == old.sequence && self != old
            })
        {
            return Err(InstallError::State);
        }
        if !downgrade && previous.is_some_and(|old| self.sequence < old.sequence) {
            return Err(InstallError::Downgrade);
        }
        Ok(())
    }
}

pub(super) fn now_ms() -> Result<u64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| InstallError::State)?;
    u64::try_from(elapsed.as_millis()).map_err(|_| InstallError::State)
}

/// Whether a sync also loads the companion files of a v4 package (its
/// model set, hundreds of megabytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Companions {
    /// In the same call (an explicit install).
    Inline,
    /// Not in this call: setup installs the runtime only and the
    /// companions load later in the background ([`load_companions`]).
    Later,
}

/// `semantic_models_reason` of a sync that left the companions for later.
pub(super) const COMPANIONS_LATER: &str = "companions_later";

pub(super) fn sync(
    urls: [&str; 2],
    key: &[u8; 32],
    root: &std::path::Path,
    expected: &str,
    companions: Companions,
) -> Result<serde_json::Value> {
    sync_kind(
        super::RuntimeKind::Intelligence,
        urls,
        key,
        root,
        expected,
        companions,
    )
}

/// A channel catalog installs only while it is unexpired and expires at most
/// seven days ahead; anything else is its own error, never a manifest one:
/// an expired one is `ChannelExpired`, one with a longer window
/// `ChannelMismatch`.
pub(super) fn fresh_for(expires_unix_ms: u64, now: u64) -> Result<()> {
    match expires_unix_ms.checked_sub(now) {
        None | Some(0) => Err(InstallError::ChannelExpired),
        Some(remaining) if remaining > 7 * 24 * 60 * 60 * 1000 => {
            Err(InstallError::ChannelMismatch)
        }
        Some(_) => Ok(()),
    }
}

/// The channel's catalog, authenticated and fresh.
fn fetch_catalog(
    urls: [&str; 2],
    key: &[u8; 32],
    root: &std::path::Path,
    expected: &str,
) -> Result<(
    Vec<u8>,
    Vec<u8>,
    super::rotation::TrustedRoot,
    Catalog,
    bool,
)> {
    channel::validate_urls(&urls)?;
    let production = super::bootstrap::production_key(root)?;
    if production.is_some_and(|anchor| anchor != *key) {
        return Err(InstallError::Policy);
    }
    let trusted = install::channel_trust(root, expected, key)?;
    let raw = channel::fetch(urls[0], 65_536)?;
    let signature = channel::fetch(urls[1], 64)?;
    let catalog = authenticated(&raw, &signature, &trusted.key, production.is_some())?;
    fresh_for(catalog.expires_unix_ms, now_ms()?)?;
    Ok((raw, signature, trusted, catalog, production.is_some()))
}

/// This host target's release in `catalog`.
fn host_release(catalog: &Catalog) -> Result<&Release> {
    let target = host_target()?;
    catalog
        .releases
        .iter()
        .find(|release| release.target == target)
        .ok_or(InstallError::PlatformUnavailable)
}

/// Load the companions of the active package that setup left for later,
/// from the location the authenticated catalog names for it. `Ok(false)`
/// when the channel no longer names this package (the next install
/// updates it) or names no companion location.
pub(super) fn load_companions(
    urls: [&str; 2],
    key: &[u8; 32],
    root: &std::path::Path,
    active: &super::VerifiedPackage,
    wanted: &dyn Fn() -> bool,
) -> Result<bool> {
    let selected = active.receipt.manifest_sha256.as_str();
    let (_, _, _, catalog, _) = fetch_catalog(urls, key, root, selected)?;
    let release = host_release(&catalog)?;
    if release.manifest_sha256 != selected {
        return Ok(false);
    }
    install::install_channel_companions_while(
        root,
        active,
        release.semantic_models_url.as_deref(),
        wanted,
    )
}

/// Install the release of this host's target from the catalog of `kind`;
/// the package must authenticate as exactly that kind.
pub(super) fn sync_kind(
    kind: super::RuntimeKind,
    urls: [&str; 2],
    key: &[u8; 32],
    root: &std::path::Path,
    expected: &str,
    companions: Companions,
) -> Result<serde_json::Value> {
    let (raw, signature, trusted, catalog, production) = fetch_catalog(urls, key, root, expected)?;
    let production = production.then_some(());
    let release = host_release(&catalog)?;
    let receipt = receipt(&catalog, &raw, &trusted.key);
    receipt.admit(None, &trusted, true, false)?;
    let artifact_key = trust_key(&release.artifact_key_hex)?;
    let data = channel::download(
        [
            &release.archive_url,
            &release.manifest_url,
            &release.signature_url,
        ],
        &release.manifest_sha256,
        &artifact_key,
    )?;
    let package = verify_kind(
        kind,
        &data.archive,
        &data.manifest,
        &data.signature,
        &release.manifest_sha256,
        &artifact_key,
    )?;
    let admission = Admission {
        receipt: receipt.clone(),
        anchor: *key,
        delegation: if production.is_some() {
            Some(Delegation {
                document: String::from_utf8(raw).map_err(|_| InstallError::Manifest)?,
                signature_hex: hex::encode(signature),
                signer_key_hex: hex::encode(trusted.key),
            })
        } else {
            None
        },
        bundled: false,
        downgrade: false,
    };
    let mut result = install::install_selected(
        root,
        expected,
        &package,
        &data.archive,
        &data.manifest,
        &data.signature,
        Some(&admission),
    )?;
    if package.semantic.is_some() && companions == Companions::Later {
        result["semantic_models"] = "set_not_present".into();
        result["semantic_models_reason"] = COMPANIONS_LATER.into();
    } else if package.semantic.is_some() {
        // The package is installed and selected. Its model set is a separate
        // step that can only add semantic detectors: a companion that cannot
        // be fetched or does not verify leaves the package as "set not
        // present" and every other capability as it is.
        let outcome = install::install_channel_companions(
            root,
            &package,
            release.semantic_models_url.as_deref(),
        );
        let (state, reason) = match outcome {
            Ok(true) => ("installed", None),
            Ok(false) => ("set_not_present", Some("no_companion_location")),
            Err(InstallError::Download) => ("set_not_present", Some("companion_download_failed")),
            Err(_) => ("set_not_present", Some("companion_refused")),
        };
        result["semantic_models"] = state.into();
        result["semantic_models_reason"] = reason.into();
    }
    result["channel"] = serde_json::to_value(&receipt).map_err(|_| InstallError::State)?;
    result["artifact_key_hex"] = release.artifact_key_hex.clone().into();
    Ok(result)
}

/// Install this host target's release of `kind` from a bundle on disk: the
/// same root, catalog, manifest and package checks as [`sync_kind`], no
/// network, and no freshness window (the bundle ships with the Engine).
/// Bundles carry no semantic model companions. `downgrade` admits a catalog
/// sequence older than the active one.
pub(super) fn import_kind(
    kind: super::RuntimeKind,
    bundle: &Bundle,
    key: &[u8; 32],
    root: &std::path::Path,
    expected: &str,
    downgrade: bool,
) -> Result<serde_json::Value> {
    let production = super::bootstrap::production_key(root)?;
    if production.is_some_and(|anchor| anchor != *key) {
        return Err(InstallError::Policy);
    }
    let trusted = install::channel_trust(root, expected, key)?;
    let catalog = authenticated(
        &bundle.catalog,
        &bundle.catalog_signature,
        &trusted.key,
        production.is_some(),
    )?;
    let target = host_target()?;
    let release = catalog
        .releases
        .iter()
        .find(|release| release.target == target)
        .ok_or(InstallError::PlatformUnavailable)?;
    let receipt = receipt(&catalog, &bundle.catalog, &trusted.key);
    receipt.admit(None, &trusted, false, false)?;
    let artifact_key = trust_key(&release.artifact_key_hex)?;
    // An unauthenticated manifest never gets its archive unpacked.
    manifest::verify_manifest(
        &bundle.manifest,
        &bundle.signature,
        &release.manifest_sha256,
        &artifact_key,
    )?;
    let package = verify_kind(
        kind,
        &bundle.archive,
        &bundle.manifest,
        &bundle.signature,
        &release.manifest_sha256,
        &artifact_key,
    )?;
    if package.semantic.is_some() {
        return Err(InstallError::Manifest);
    }
    let admission = Admission {
        receipt: receipt.clone(),
        anchor: *key,
        delegation: if production.is_some() {
            Some(Delegation {
                document: String::from_utf8(bundle.catalog.clone())
                    .map_err(|_| InstallError::Manifest)?,
                signature_hex: hex::encode(&bundle.catalog_signature),
                signer_key_hex: hex::encode(trusted.key),
            })
        } else {
            None
        },
        bundled: true,
        downgrade,
    };
    let mut result = install::install_selected(
        root,
        expected,
        &package,
        &bundle.archive,
        &bundle.manifest,
        &bundle.signature,
        Some(&admission),
    )?;
    result["channel"] = serde_json::to_value(&receipt).map_err(|_| InstallError::State)?;
    result["artifact_key_hex"] = release.artifact_key_hex.clone().into();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::package_target;

    #[test]
    fn a_windows_gnu_host_runs_the_msvc_package() {
        // #2203: the official windows-gnu build looked for a package target
        // no channel publishes, so every Cockpit failed verification.
        for env in ["msvc", "gnu"] {
            assert_eq!(
                package_target("x86_64", "windows", env),
                Some("x86_64-pc-windows-msvc"),
                "{env}"
            );
        }
    }

    #[test]
    fn linux_keeps_the_c_library_of_the_host() {
        assert_eq!(
            package_target("x86_64", "linux", "gnu"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            package_target("aarch64", "linux", "musl"),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(package_target("x86_64", "linux", ""), None);
        assert_eq!(package_target("aarch64", "windows", "msvc"), None);
    }
}
