// SPDX-License-Identifier: Apache-2.0
//! Public installation authority for the optional, separately licensed runtime.
//! No private implementation, account, entitlement, or implicit network access.

mod bootstrap;
mod catalog;
mod channel;
mod cli;
pub mod cockpit;
pub mod code_security;
pub mod compliance_frameworks;
mod configuration;
pub(crate) mod dashboard_pro;
mod exchange;
pub(crate) mod org_policy_verifier;
pub(crate) mod semantic_coverage;
pub mod semantic_detectors;

// Exercise the same explicit private-directory prerequisite as the CLI.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(
    not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))),
    allow(dead_code)
)]
pub(crate) fn private_root_for_test() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    builder.prefix("runtime-install-test-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().expect("private test root")
}

/// Signs `document` under `domain` as a release manifest would be signed.
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
pub(crate) fn sign_document(
    document: &serde_json::Value,
    key: &ed25519_dalek::SigningKey,
    domain: &[u8],
) -> (Vec<u8>, Vec<u8>, String) {
    use ed25519_dalek::Signer;
    let manifest = serde_json::to_vec(document).expect("manifest");
    let mut payload = domain.to_vec();
    payload.extend_from_slice(&manifest);
    let signature = key.sign(&payload).to_bytes().to_vec();
    let selected = sha256(&manifest);
    (manifest, signature, selected)
}

/// The company-journey fixture endpoint for tests outside the Engine (the
/// proxy's held-floor journey); inside the Engine it is the test module.
#[cfg(all(
    feature = "test-support",
    not(test),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
#[allow(dead_code, unused_imports, clippy::unwrap_used)]
#[path = "company_journey_tests.rs"]
pub mod company_journey_support;
mod semantic_worker;
pub use configuration::{
    COMPANIONS_LATER, DISCLOSURE, SetupRuntime, inspect_setup, load_companions,
};
mod health;
mod install;
mod license;
// The Cloud connector's runtime lease registers the source.
pub mod lease;
mod manifest;
mod rotation;
#[cfg(any(unix, windows))]
mod session;
#[cfg(windows)]
mod session_windows;

#[cfg(test)]
pub(crate) mod tests;

use std::io::Read;
use std::path::Path;

pub use cli::{USAGE, error_message, human_note, plain_install, run};

/// Whether this build installs from the bundled production channel (the
/// hosted LeanCTX Cloud's catalog). Connect to another Cloud then leaves
/// the runtime configuration untouched instead of pointing it at production.
#[must_use]
pub fn bundles_production_channel() -> bool {
    bootstrap::offers_production()
}
use manifest::{VerifiedPackage, verify, verify_kind};

// The signed archive member stays platform-neutral; only materialized files vary.
const EXECUTABLE_NAME: &str = if cfg!(windows) {
    "leanctx-intelligence.exe"
} else {
    "leanctx-intelligence"
};

/// The signed package kinds the runtime channel delivers. Both share the
/// archive shape, the signature domains and the trust chain; the signed
/// `runtime-description.json` names the kind (`engine_id`), and every use
/// re-authenticates the package as the kind it expects, so one kind never
/// runs as the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeKind {
    /// The Pro Intelligence Runtime: licence-bound outside staging.
    Intelligence,
    /// The Cockpit web UI: free for everyone, never licence-bound.
    Cockpit,
}

impl RuntimeKind {
    pub(crate) const fn engine_id(self) -> &'static str {
        match self {
            Self::Intelligence => "leanctx-intelligence",
            Self::Cockpit => "leanctx-cockpit",
        }
    }

    /// The store directory beside the context data: `<name>` for staging,
    /// `<name>-production` for production. Kinds never share a store.
    pub(crate) const fn store_name(self) -> &'static str {
        match self {
            Self::Intelligence => "intelligence-runtime",
            Self::Cockpit => "cockpit-runtime",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("invalid runtime installer arguments")]
    Usage,
    #[error("runtime download URL, transport or response rejected")]
    Download,
    #[error("runtime package I/O failed")]
    Io(#[from] std::io::Error),
    #[error("runtime metadata or package exceeds its size bound")]
    Size,
    #[error("runtime input is not a regular, non-symlink file")]
    Input,
    /// The package manifest of one release (not the channel catalog).
    #[error("runtime package manifest is not independently selected or compatible")]
    Manifest,
    /// The signed channel catalog is past its window: nothing new can be
    /// selected from it until the channel publishes a fresh one.
    #[error("runtime channel catalog has expired; try again later or update lean-ctx")]
    ChannelExpired,
    /// The signed channel catalog is not one this LeanCTX accepts (schema,
    /// channel name, window or release list).
    #[error("runtime channel catalog does not match the channel this LeanCTX version accepts")]
    ChannelMismatch,
    /// The channel carries no package for this operating system and CPU.
    #[error("Runtime for this platform is not available yet")]
    PlatformUnavailable,
    /// This build carries no runtime channel (a development or source
    /// build): the runtime is not offered here, nothing was rejected.
    #[error("Runtime is not offered by this build")]
    NotOffered,
    #[error("runtime signature does not match the independent trust key")]
    Signature,
    #[error("runtime archive is invalid or incompatible with this host")]
    Archive,
    #[error("runtime installation directory is not private and canonical")]
    Directory,
    #[error("another runtime installation is active")]
    Busy,
    #[error("runtime selection changed or retained package is inconsistent")]
    State,
    #[error("runtime channel is older than the active one; a downgrade must be requested")]
    Downgrade,
    #[error("atomic runtime selection write failed")]
    Commit,
    #[error("runtime health check failed or exceeded its bound")]
    Health,
    #[error("runtime invocation is not supported by the authenticated package and this host")]
    InvocationAdmission,
    #[error("runtime invocation failed or exceeded its bound")]
    Exchange,
    #[error("runtime request or policy input was rejected")]
    Policy,
    #[error("runtime global configuration could not be updated")]
    Configuration,
}

pub(crate) type Result<T> = std::result::Result<T, InstallError>;

fn trust_key(encoded: &str) -> Result<[u8; 32]> {
    if !is_digest(encoded, 64) {
        return Err(InstallError::Usage);
    }
    let mut key = [0; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[index * 2..index * 2 + 2], 16)
            .map_err(|_| InstallError::Usage)?;
    }
    Ok(key)
}

/// Open once and bound the actual read, including files that grow after stat.
pub(crate) fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !regular_metadata(&metadata) {
        return Err(InstallError::Input);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        // Bind the leaf itself even if it becomes a reparse point after stat.
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !regular_metadata(&metadata) {
        return Err(InstallError::Input);
    }
    if metadata.len() > limit as u64 {
        return Err(InstallError::Size);
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(InstallError::Size);
    }
    Ok(bytes)
}

fn regular_metadata(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        // Symlinks are only one reparse tag; reject every reparse-backed input.
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file() && !metadata.file_type().is_symlink()
}

use super::updater::sha256_hex as sha256;

pub(crate) fn is_digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
