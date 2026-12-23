use std::path::{Path, PathBuf};

mod migration;
pub use migration::*;

/// Directory below the lean-ctx data dir that holds every config backup.
pub const BACKUP_DIR: &str = "config-backups";

/// How often a TOML edit is redone when another program changes the file.
const EDIT_ATTEMPTS: usize = 3;

/// Why a conditional write did not happen.
enum WriteFailure {
    /// The file no longer holds the content the edit was based on.
    Changed,
    Other(String),
}

impl WriteFailure {
    fn describe(self, path: &Path) -> String {
        match self {
            Self::Changed => format!(
                "{} was changed by another program while lean-ctx was editing it; \
                 it was left as it is, please run the command again",
                path.display()
            ),
            Self::Other(error) => error,
        }
    }
}

/// [`write_edited`] for a file that keeps its permission bits (a shell profile,
/// a project file). Returns the backup, `None` when there was no file.
pub fn write_edited_keep_mode(
    path: &Path,
    base: Option<&str>,
    content: &str,
) -> Result<Option<PathBuf>, String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    let path = guard.path();
    write_locked_as(path, base.map(str::as_bytes), content, true)
        .map_err(|failure| failure.describe(path))
}

/// Delete a file that an edit of `base` left without content of its own, and
/// return its backup. Refused like [`write_edited`] when the file no longer
/// holds `base`. A link is removed itself, its target stays.
pub fn remove_edited(path: &Path, base: &str) -> Result<PathBuf, String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    let target = guard.path();
    let base = base.as_bytes();
    let changed = || WriteFailure::Changed.describe(target);
    if !holds(target, Some(base)) {
        return Err(changed());
    }
    let backup = backup_config(target, base)?;
    // Again after the backup: the same small window as before a rename.
    if !holds(target, Some(base)) {
        return Err(changed());
    }
    std::fs::remove_file(path).map_err(|e| format!("cannot delete {}: {e}", path.display()))?;
    Ok(backup)
}

/// Run a read-modify-write, again from the read when another program changed
/// the file in between, at most [`EDIT_ATTEMPTS`] times.
fn retry_changed<T>(
    path: &Path,
    mut attempt: impl FnMut() -> Result<T, WriteFailure>,
) -> Result<T, String> {
    for _ in 1..EDIT_ATTEMPTS {
        match attempt() {
            Err(WriteFailure::Changed) => {}
            settled => return settled.map_err(|failure| failure.describe(path)),
        }
    }
    attempt().map_err(|failure| failure.describe(path))
}

/// Replace a file with content that does not depend on what the file held (a
/// generated file or an export), keeping a backup. An edit of existing content
/// uses [`write_edited`].
pub fn write_atomic_with_backup(path: &Path, content: &str) -> Result<(), String> {
    // Resolve once: a retargeted caller alias must not redirect the locked write.
    let guard = ConfigWriteGuard::acquire(path)?;
    let path = guard.path();
    let current = read_bytes(path)?;
    write_locked(path, current.as_deref(), content).map_err(|failure| failure.describe(path))
}

/// Write the result of an edit, with a backup of what it replaces. `base` is
/// the text the edit started from, `None` when there was no file. If the file
/// holds anything else by now (an agent or an editor saved it), nothing is
/// written and the error says so.
pub fn write_edited(path: &Path, base: Option<&str>, content: &str) -> Result<(), String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    let path = guard.path();
    write_locked(path, base.map(str::as_bytes), content).map_err(|failure| failure.describe(path))
}

fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "refusing to overwrite an unreadable config at {}: {e}",
            path.display()
        )),
    }
}

/// Current content of a config file, or `None` when there is no file yet.
///
/// Only a missing file counts as absent. A file that exists but cannot be read
/// (permissions, not UTF-8) is an error: treating it as empty makes the next
/// write replace every setting the user has.
pub fn read_existing_config(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "refusing to overwrite an unreadable config at {}: {e}",
            path.display()
        )),
    }
}

fn unparseable_config(path: &Path, error: &str) -> String {
    format!(
        "refusing to overwrite an unparseable config at {}: {}",
        path.display(),
        error.trim_end()
    )
}

/// Writes TOML config while preserving comments, formatting, key ordering, and
/// any keys present on disk but absent from `new_content` (user customizations,
/// unknown/future keys). Values from `new_content` are merged onto the existing
/// document. A file that cannot be read or parsed is left untouched.
pub fn write_toml_preserving(path: &Path, new_content: &str) -> Result<(), String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    let path = guard.path();
    retry_changed(path, || {
        let existing = read_existing_config(path).map_err(WriteFailure::Other)?;
        let merged = match existing.as_deref() {
            Some(text) if !text.trim().is_empty() => merge_toml(text, new_content)
                .map_err(|e| WriteFailure::Other(unparseable_config(path, &e)))?,
            _ => new_content.to_string(),
        };
        write_locked(path, existing.as_deref().map(str::as_bytes), &merged)
    })
}

/// Edits a TOML config in place, keeping comments, formatting and every key
/// `edit` does not touch. The write lock spans read, edit and write.
///
/// A missing file starts as an empty document. A file that cannot be read or
/// parsed is left byte-identical and reported, as is an error from `edit`.
/// Nothing is written when `edit` changes nothing. `edit` must not write
/// configs itself: the lock is not reentrant. It runs again on the new content
/// when another program changed the file meanwhile.
pub fn edit_toml_document<T>(
    path: &Path,
    mut edit: impl FnMut(&mut toml_edit::DocumentMut) -> Result<T, String>,
) -> Result<T, String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    let path = guard.path();
    retry_changed(path, || {
        let existing = read_existing_config(path).map_err(WriteFailure::Other)?;
        let mut doc = existing
            .as_deref()
            .unwrap_or_default()
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| WriteFailure::Other(unparseable_config(path, &e.to_string())))?;
        let before = doc.to_string();
        let outcome = edit(&mut doc).map_err(WriteFailure::Other)?;
        let after = doc.to_string();
        if after != before {
            write_locked(path, existing.as_deref().map(str::as_bytes), &after)?;
        }
        Ok(outcome)
    })
}

/// Like `write_toml_preserving`, but keeps the config minimal: keys whose value
/// equals the type's default AND are not already present on disk are skipped,
/// so a hand-written config is not bloated with every default key. Existing
/// keys are always updated (preserving comments), and non-default values are
/// always written. `default_content` is `toml::to_string_pretty(&T::default())`.
pub fn write_toml_preserving_minimal(
    path: &Path,
    new_content: &str,
    default_content: &str,
) -> Result<(), String> {
    let guard = ConfigWriteGuard::acquire(path)?;
    guard.write_toml_preserving_minimal(new_content, default_content)
}

/// Lock-free core: the caller must already hold [`ConfigWriteGuard`].
///
/// Holding the lock around this (rather than only around the final byte write)
/// is what pulls the merge read below inside the critical section: the merge
/// decides the output from the current on-disk document, so reading it
/// unlocked let a concurrent writer's committed value be merged away.
fn write_toml_preserving_minimal_locked(
    path: &Path,
    new_content: &str,
    default_content: &str,
) -> Result<(), String> {
    retry_changed(path, || {
        let existing = read_existing_config(path).map_err(WriteFailure::Other)?;
        let merged = match existing.as_deref() {
            // Refuse to overwrite a non-empty file we cannot parse. `new_content`
            // and `default_content` come from our own serializer (always valid),
            // so a merge failure means the on-disk config is corrupt — clobbering
            // it with defaults would silently wipe customizations (#443). We
            // propagate the error and leave the file untouched instead.
            Some(text) if !text.trim().is_empty() => {
                merge_toml_inner(text, new_content, Some(default_content))
                    .map_err(|e| WriteFailure::Other(unparseable_config(path, &e)))?
            }
            // No existing file: write a fresh minimal document (drop defaults).
            _ => merge_toml_inner("", new_content, Some(default_content))
                .unwrap_or_else(|_| new_content.to_string()),
        };
        write_locked(path, existing.as_deref().map(str::as_bytes), &merged)
    })
}

/// Merges `incoming` TOML values onto the `existing` document, retaining the
/// existing document's comments, whitespace, and unknown keys.
fn merge_toml(existing: &str, incoming: &str) -> Result<String, String> {
    merge_toml_inner(existing, incoming, None)
}

fn merge_toml_inner(
    existing: &str,
    incoming: &str,
    defaults: Option<&str>,
) -> Result<String, String> {
    let mut existing_doc = existing
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| e.to_string())?;
    let incoming_doc = incoming
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| e.to_string())?;
    let default_doc = match defaults {
        Some(d) => Some(
            d.parse::<toml_edit::DocumentMut>()
                .map_err(|e| e.to_string())?,
        ),
        None => None,
    };
    merge_table(
        existing_doc.as_table_mut(),
        incoming_doc.as_table(),
        default_doc.as_ref().map(toml_edit::DocumentMut::as_table),
    );
    Ok(existing_doc.to_string())
}

/// Recursively merges `source` keys into `target`, updating values in place so
/// surrounding comments (key decor) survive, recursing into nested tables, and
/// preserving inline value decor (trailing comments) on updated leaves.
///
/// When `defaults` is `Some`, a key that is absent from `target` and whose value
/// equals the corresponding default is skipped (minimal-config mode).
fn merge_table(
    target: &mut toml_edit::Table,
    source: &toml_edit::Table,
    defaults: Option<&toml_edit::Table>,
) {
    use toml_edit::Item;
    for (key, source_item) in source {
        let default_item = defaults.and_then(|d| d.get(key));
        match (source_item, target.get_mut(key)) {
            (Item::Table(source_tbl), Some(Item::Table(target_tbl))) => {
                merge_table(
                    target_tbl,
                    source_tbl,
                    default_item.and_then(Item::as_table),
                );
            }
            (Item::Value(source_val), Some(Item::Value(target_val))) => {
                let prefix = target_val.decor().prefix().cloned();
                let suffix = target_val.decor().suffix().cloned();
                let mut new_val = source_val.clone();
                if let Some(p) = prefix {
                    new_val.decor_mut().set_prefix(p);
                }
                if let Some(s) = suffix {
                    new_val.decor_mut().set_suffix(s);
                }
                *target_val = new_val;
            }
            (_, Some(target_item)) => {
                *target_item = source_item.clone();
            }
            (Item::Table(source_tbl), None) if defaults.is_some() => {
                // New table in minimal mode: build it from non-default leaves
                // only and skip it entirely if nothing meaningful remains.
                let mut fresh = toml_edit::Table::new();
                merge_table(
                    &mut fresh,
                    source_tbl,
                    default_item.and_then(Item::as_table),
                );
                if !fresh.is_empty() {
                    target.insert(key, Item::Table(fresh));
                }
            }
            (_, None) => {
                if defaults.is_none() || !item_equals_default(source_item, default_item) {
                    target.insert(key, source_item.clone());
                }
            }
        }
    }
}

/// Compares a serialized item against its default, ignoring decor. Both sides
/// originate from the same serializer, so their normalized string form matches
/// exactly when the underlying values are equal.
fn item_equals_default(item: &toml_edit::Item, default: Option<&toml_edit::Item>) -> bool {
    match default {
        Some(d) => item.to_string().trim() == d.to_string().trim(),
        None => false,
    }
}

/// Remove stale timestamped `.bak` files left by the old backup scheme.
/// Called once at startup to clean up the accumulated backups.
pub fn cleanup_legacy_backups(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.contains(".lean-ctx.") && name.ends_with(".bak") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Back up `base` and replace it with `content`. The caller must already hold
/// [`ConfigWriteGuard`] and pass its path.
fn write_locked(path: &Path, base: Option<&[u8]>, content: &str) -> Result<(), WriteFailure> {
    write_locked_as(path, base, content, false).map(|_| ())
}

/// [`write_locked`] with the `keep_mode` of [`write_edited_without_backup`];
/// returns the backup.
fn write_locked_as(
    path: &Path,
    base: Option<&[u8]>,
    content: &str,
    keep_mode: bool,
) -> Result<Option<PathBuf>, WriteFailure> {
    // Before the backup too: a stale edit must not touch the backups.
    if !holds(path, base) {
        return Err(WriteFailure::Changed);
    }
    let backup = base
        .map(|bytes| backup_config(path, bytes))
        .transpose()
        .map_err(WriteFailure::Other)?;
    write_if_unchanged(path, base, content, keep_mode)?;
    Ok(backup)
}

/// True when `path` holds exactly `base` (`None`: there is no file).
fn holds(path: &Path, base: Option<&[u8]>) -> bool {
    match std::fs::read(path) {
        Ok(current) => base == Some(current.as_slice()),
        Err(e) => base.is_none() && e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Save `bytes`, the content of the config `path` about to be replaced, and
/// return the backup's path.
///
/// Two files per config in `<data dir>/config-backups/`: `….original.bak` is
/// written once and holds what lean-ctx found when it first replaced the file;
/// `….latest.bak` holds the content before the most recent write. They never
/// lie beside the config: a `<config>.bak` there may be the user's, and in a
/// project it could be committed, with whatever secrets the file holds.
pub fn backup_config(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let mut saved = try_backup_config(path, bytes);
    // Unit tests share the process env: one that is not isolated can resolve
    // the data directory of a test that is just deleting it.
    for _ in 0..3 {
        if saved.is_ok() || !crate::core::data_dir::sandboxed() {
            break;
        }
        saved = try_backup_config(path, bytes);
    }
    saved
}

fn try_backup_config(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let failed = |error: String| {
        format!(
            "cannot create config backup before updating {}: {error}",
            path.display()
        )
    };
    let [original, latest] = config_backup_paths(path).map_err(failed)?;
    if original.symlink_metadata().is_err() {
        write_state_backup(path, &original, bytes).map_err(failed)?;
    }
    write_state_backup(path, &latest, bytes).map_err(failed)?;
    Ok(latest)
}

/// The `[original, latest]` backups of `path`, whether or not they exist. The
/// name starts with the config's directory and file name so a person can find
/// it; the hash of the full path keeps equal names apart.
pub fn config_backup_paths(path: &Path) -> Result<[PathBuf; 2], String> {
    let target = canonicalize_existing_prefix(&resolve_write_target(path)?)?;
    let part = |name: Option<&std::ffi::OsStr>| -> String {
        let name = name.unwrap_or_default().to_string_lossy();
        // Keeps the whole name below the usual limit of 255 bytes.
        name[..name.floor_char_boundary(64)].to_string()
    };
    let mut full = target.to_string_lossy().into_owned();
    if cfg!(windows) {
        // The part of the path that exists comes back with `/`, the name of a
        // file that is gone is joined with `\`: one file, one key.
        full = full.replace('\\', "/");
    }
    let key = blake3::hash(full.as_bytes()).to_hex();
    let stem = format!(
        "{}-{}.{}",
        part(target.parent().and_then(Path::file_name)),
        part(target.file_name()),
        &key[..32]
    );
    let dir = crate::core::data_dir::lean_ctx_data_dir()?.join(BACKUP_DIR);
    Ok(["original", "latest"].map(|kind| dir.join(format!("{stem}.{kind}.bak"))))
}

/// Write one of the [`config_backup_paths`]: only the owner can read it, and no
/// link at the backup directory or the file is followed.
fn write_state_backup(source: &Path, backup: &Path, bytes: &[u8]) -> Result<(), String> {
    let (Some(name), Some(data_dir)) = (backup.file_name(), backup.parent().and_then(Path::parent))
    else {
        return Err(format!("invalid backup path: {}", backup.display()));
    };
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    crate::core::pathjail_write::write_below(
        data_dir,
        &Path::new(BACKUP_DIR).join(name),
        bytes,
        backup_mode(source),
    )
    .map(|_| ())
}

/// The mode of `source` without any access for group and others.
fn backup_mode(source: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(source).map_or(0o600, |m| m.permissions().mode() & 0o700)
    }
    #[cfg(not(unix))]
    {
        // Windows has no permission bits to carry over.
        let _ = source;
        0o600
    }
}

/// Write `bytes` as the backup `bak` of `source` without following a link at
/// `bak`. The same writer updates project files
/// (`AGENTS.md`, `.cursorrules`, rule files), and a cloned repository can ship
/// `<file>.bak` as a dangling symlink: a plain copy would create the link's
/// target outside the project and fill it with the repository's own file.
/// Only the owner can read the backup, whatever the source allows: it may hold
/// a token the user has since removed or protected.
pub fn write_backup_nofollow(source: &Path, bak: &Path, bytes: &[u8]) -> Result<(), String> {
    let Some(name) = bak.file_name() else {
        return Err(format!("invalid backup path: {}", bak.display()));
    };
    let dir = match bak.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    crate::core::pathjail_write::write_below(dir, Path::new(name), bytes, backup_mode(source))
        .map(|_| ())
}

pub fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    write_atomic_when(path, content, false, || true).map(|_| ())
}

/// Write the result of an edit without a backup. `base` as in [`write_edited`].
/// With `keep_mode` an existing file keeps its permission bits (a shell
/// profile, a project's `AGENTS.md`); otherwise it becomes owner-only.
pub fn write_edited_without_backup(
    path: &Path,
    base: Option<&str>,
    content: &str,
    keep_mode: bool,
) -> Result<(), String> {
    write_if_unchanged(path, base.map(str::as_bytes), content, keep_mode)
        .map_err(|failure| failure.describe(path))
}

/// Replace `path` only while it still holds `base`.
///
/// The lock excludes lean-ctx processes only, so the content is compared once
/// more when the new file is staged, right before the rename. This narrows the
/// race with other programs, it does not close it: there is no portable
/// compare-and-rename, and a save that lands between the comparison and the
/// rename (microseconds on Unix; up to about a second on Windows while another
/// process holds the file open) is still lost.
fn write_if_unchanged(
    path: &Path,
    base: Option<&[u8]>,
    content: &str,
    keep_mode: bool,
) -> Result<(), WriteFailure> {
    match write_atomic_when(path, content, keep_mode, || holds(path, base)) {
        Ok(true) => Ok(()),
        Ok(false) => Err(WriteFailure::Changed),
        Err(error) => Err(WriteFailure::Other(error)),
    }
}

/// `Ok(false)`: `may_commit` said no right before the replace.
fn write_atomic_when(
    path: &Path,
    content: &str,
    keep_mode: bool,
    may_commit: impl Fn() -> bool,
) -> Result<bool, String> {
    // #596: a user may symlink agent config (`~/.claude.json`,
    // `~/.codex/config.toml`, …) into a managed dotfiles repo. Resolve the
    // symlink to its real target and write THROUGH it (preserving the symlink)
    // instead of hard-blocking. The target must stay within `$HOME`, so a
    // planted symlink can never redirect a config write outside the user's own
    // home (preserves the GL#442 symlink-hijack protection).
    let target = resolve_write_target(path)?;

    if let Some(parent) = target.parent() {
        ensure_dir(parent)?;
    }

    // Force owner-only perms on the real config file (a symlink itself has no
    // meaningful mode) unless the caller keeps them; Windows ACLs are left
    // untouched. The temp+rename
    // mechanics and the read-only-directory in-place fallback (#459) are shared
    // with the edit tools via `core::atomic_fs`.
    #[cfg(unix)]
    let perms = {
        use std::os::unix::fs::PermissionsExt;
        let kept = keep_mode
            .then(|| std::fs::metadata(&target).ok())
            .flatten()
            .map(|meta| meta.permissions());
        Some(kept.unwrap_or_else(|| std::fs::Permissions::from_mode(0o600)))
    };
    #[cfg(not(unix))]
    let perms: Option<std::fs::Permissions> = {
        let _ = keep_mode;
        None
    };

    crate::core::atomic_fs::write_bytes_with_fallback_if(
        &target,
        content.as_bytes(),
        perms.as_ref(),
        may_commit,
    )
}

/// Resolve the real file to write, honoring a user-managed symlink (#596).
///
/// * not a symlink (or missing) → `path` unchanged.
/// * symlink whose resolved target stays within `$HOME` → the target (write
///   THROUGH, preserving the symlink) — the legitimate dotfiles pattern.
/// * symlink whose target escapes `$HOME` → refuse (preserves the GL#442
///   symlink-hijack protection).
fn resolve_write_target(path: &Path) -> Result<PathBuf, String> {
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(path.to_path_buf());
    };
    if !crate::core::pathutil::is_symlink_or_reparse(&meta) {
        return Ok(path.to_path_buf());
    }

    let real_target = resolve_symlink_target(path)?;
    ensure_target_allowed(path, &real_target)?;
    Ok(real_target)
}

/// Read a symlink and resolve its target to an absolute path, resolving symlinks
/// in the existing-ancestor portion (so a symlinked *parent* is followed too)
/// while tolerating a not-yet-created target file/dir.
fn resolve_symlink_target(link_path: &Path) -> Result<PathBuf, String> {
    let link = std::fs::read_link(link_path)
        .map_err(|e| format!("cannot read symlink {}: {e}", link_path.display()))?;
    let raw_target = if link.is_absolute() {
        link
    } else {
        link_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(link)
    };
    canonicalize_existing_prefix(&raw_target)
}

/// Canonicalize `path` by resolving its deepest *existing* ancestor (following
/// symlinks) and re-appending the not-yet-created tail, so the home-only check
/// runs on a real path even when the target file/dir doesn't exist yet.
fn canonicalize_existing_prefix(path: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = crate::core::pathutil::canonicalize_secure(cur) {
            let mut out = real;
            for comp in tail.iter().rev() {
                out.push(comp);
            }
            return Ok(out);
        }
        match cur.parent() {
            Some(parent) if parent != cur => {
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_os_string());
                }
                cur = parent;
            }
            _ => {
                return Err(format!(
                    "cannot resolve any existing ancestor of {}",
                    path.display()
                ));
            }
        }
    }
}

/// SECURITY (#596 / GL#442): a resolved symlink target must stay within `$HOME`
/// or under one of the explicitly opted-in [`allowed_symlink_roots`]. Otherwise
/// a planted symlink could redirect a config write to an attacker-chosen path.
fn ensure_target_allowed(link_path: &Path, real_target: &Path) -> Result<(), String> {
    let home = crate::core::home::resolve_home_dir()
        .ok_or_else(|| "cannot determine $HOME to validate symlink target".to_string())?;
    let real_home = crate::core::pathutil::canonicalize_secure_or_self(&home);
    if real_target.starts_with(&real_home) {
        return Ok(());
    }
    if allowed_symlink_roots()
        .iter()
        .any(|root| real_target.starts_with(root))
    {
        return Ok(());
    }
    Err(format!(
        "refusing to write through a symlink whose target escapes $HOME:\n  \
         {} -> {}\n  \
         The target is outside your home directory, so lean-ctx will not follow it \
         (symlink-hijack protection). To allow this location, either:\n    \
         - point the agent at the real path (set CLAUDE_CONFIG_DIR / CODEX_HOME), or\n    \
         - move the target under $HOME, or\n    \
         - add its parent to `allow_symlink_roots` in your lean-ctx config \
         (or the LEAN_CTX_ALLOW_SYMLINK_ROOTS env var).",
        link_path.display(),
        real_target.display()
    ))
}

/// Trusted roots OUTSIDE `$HOME` the user explicitly opted into for symlinked
/// agent configs (#596). Sourced from the `LEAN_CTX_ALLOW_SYMLINK_ROOTS` env var
/// (path-list separator) and the user-level `allow_symlink_roots` config key
/// (untrusted project-local configs are stripped at load — see
/// `strip_sensitive_overrides`). Each entry is made absolute + canonicalized so
/// the boundary check compares real paths; relative/empty entries are dropped.
fn allowed_symlink_roots() -> Vec<PathBuf> {
    let mut raw: Vec<PathBuf> = Vec::new();
    if let Some(env) = std::env::var_os("LEAN_CTX_ALLOW_SYMLINK_ROOTS") {
        raw.extend(std::env::split_paths(&env));
    }
    raw.extend(
        crate::core::config::Config::load()
            .allow_symlink_roots
            .into_iter()
            .map(PathBuf::from),
    );
    raw.into_iter()
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .map(|p| crate::core::pathutil::canonicalize_secure_or_self(&p))
        .collect()
}

/// Write `content` to `path` atomically with a backup, logging (not
/// returning) a failure.
pub fn write_if_changed(path: &Path, content: &str) {
    // Skip identical rewrites: re-running setup/init must not churn mtimes or
    // replace the latest backup for content that did not change (GL #558).
    if std::fs::read_to_string(path).is_ok_and(|existing| existing == content) {
        return;
    }
    if let Err(e) = write_atomic_with_backup(path, content) {
        tracing::error!("Error writing {}: {e}", path.display());
    }
}

/// Create a setup directory, surfacing a clear error instead of silently
/// swallowing it (#596).
///
/// A user may symlink `~/.claude` / `~/.codex` (or a child) into a dotfiles
/// repo; [`ensure_dir`] follows such a symlink to its real
/// in-`$HOME` target and tolerates a dangling one. Returns `false` (after
/// printing the reason) when the directory cannot be prepared, so the caller can
/// skip the now-impossible writes rather than failing confusingly downstream.
pub fn ensure_dir_reported(dir: &Path) -> bool {
    match ensure_dir(dir) {
        Ok(()) => true,
        Err(e) => {
            // Always surface — a swallowed dir failure was the #596 footgun.
            eprintln!("lean-ctx setup: cannot prepare {}: {e}", dir.display());
            false
        }
    }
}

/// `create_dir_all` that tolerates a user-managed symlinked directory (#596):
///
/// * regular dir / missing path → `create_dir_all`.
/// * symlink to an existing directory → ok (no-op).
/// * dangling symlink whose target is within `$HOME` → create the real target.
/// * symlink to a non-directory, or a target escaping `$HOME` → clear error.
pub fn ensure_dir(dir: &Path) -> Result<(), String> {
    match dir.symlink_metadata() {
        Ok(meta) if crate::core::pathutil::is_symlink_or_reparse(&meta) => {
            match std::fs::metadata(dir) {
                Ok(m) if m.is_dir() => Ok(()),
                Ok(_) => Err(format!(
                    "{} is a symlink to a non-directory; fix or remove the symlink",
                    dir.display()
                )),
                Err(_) => {
                    // Dangling symlink: create the intended target if it is in
                    // $HOME (or an explicitly allow-listed root, #596).
                    let real_target = resolve_symlink_target(dir)?;
                    ensure_target_allowed(dir, &real_target)?;
                    std::fs::create_dir_all(&real_target).map_err(|e| {
                        format!(
                            "cannot create symlink target dir {}: {e}",
                            real_target.display()
                        )
                    })
                }
            }
        }
        _ => std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create directory {}: {e}", dir.display())),
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod symlink_596_tests;
