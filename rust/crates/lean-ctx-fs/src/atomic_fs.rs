// SPDX-License-Identifier: Apache-2.0
//! Shared, policy-free atomic-write mechanics.
//!
//! Both the engine's config installer (`config_io`) and its edit tools
//! (`tools::edit_io`) need the same durable write dance: a
//! same-directory temp file + `rename`, with an in-place-overwrite fallback when
//! the directory is read-only but the file inode is writable (#459). Only the
//! *mechanism* lives here — one audited implementation. The differing *policy*
//! stays in each caller:
//!
//! * `edit_io` rejects symlinks (`reject_symlink` + `O_NOFOLLOW`) and guards
//!   TOCTOU/read-only-roots before calling in;
//! * `config_io` resolves a user-managed symlink to its real target (within
//!   `$HOME`) and then writes through to it.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn invalid_input(msg: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, msg)
}

/// Durable, crash-atomic write: a temp file in the **same directory** as `path`
/// followed by `rename` over the target. Requires write permission on the parent
/// directory; the read-only-directory fallback is handled by
/// [`write_bytes_with_fallback`].
pub fn try_atomic_write(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
) -> std::io::Result<()> {
    try_atomic_write_if(path, bytes, permissions, || true)
}

/// [`try_atomic_write`] with a last word for the caller: `may_commit` is asked once
/// the new content is fully staged and synced, immediately before the replace.
/// On `false` the staged file is removed, `path` is untouched and the error
/// kind is `TimedOut`. Everything slow (cleanup, create, write, sync) lies
/// before that question; after it only the replace itself follows — which on
/// Windows may retry a held target for about a second.
pub fn try_atomic_write_if(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
    may_commit: impl FnOnce() -> bool,
) -> std::io::Result<()> {
    write_staged(path, bytes, permissions, may_commit, true)
}

/// [`try_atomic_write`] without the sweep for orphaned temps: for a directory
/// of very many files (the gateway evidence store) where listing it on every
/// write would cost more than the write, and whose owner removes stale temps
/// itself ([`is_orphaned_temp`]).
pub fn try_atomic_write_unswept(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_staged(path, bytes, None, || true, false)
}

/// Whether `name` is a temp file of these atomic writes that a crash left
/// behind: its writer is gone, or it is older than an hour (#958).
pub fn is_orphaned_temp(name: &str, modified: SystemTime, now: SystemTime) -> bool {
    let Some(rest) = name
        .strip_prefix('.')
        .and_then(|name| name.split_once(".lean-ctx.tmp."))
        .map(|(_, rest)| rest)
    else {
        return false;
    };
    let pid: Option<u32> = rest.split('.').next().and_then(|s| s.parse().ok());
    pid.is_some_and(|p| !crate::process::is_alive(p))
        || now
            .duration_since(modified)
            .is_ok_and(|age| age > ORPHAN_AGE)
}

const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_hours(1);

fn write_staged(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
    may_commit: impl FnOnce() -> bool,
    sweep: bool,
) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| invalid_input("invalid path (no parent directory)"))?;
    let filename = path
        .file_name()
        .ok_or_else(|| invalid_input("invalid path (no filename)"))?
        .to_string_lossy();

    // #958: sweep this directory for temps orphaned by a previous crash
    // between temp-file creation and rename — the only place these were
    // ever cleaned up before was the rename error path, so a hard crash
    // left them behind for good with no separate startup pass to catch
    // them. Piggybacking here means every atomic write into this directory
    // gets a chance to reap whatever an earlier crashed write left behind.
    if sweep {
        cleanup_orphaned_temps(parent, &filename);
    }

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(".{filename}.lean-ctx.tmp.{pid}.{nanos}"));

    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(perms) = permissions {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(perms.mode());
        }
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
    }

    if let Some(perms) = permissions {
        std::fs::set_permissions(&tmp, perms.clone())?;
    }

    if !may_commit() {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "atomic write was not admitted to commit",
        ));
    }

    // #956: on Windows, `rename` fails outright if `path` already exists, so
    // this used to `remove_file(path)` first and rename second — two
    // non-atomic syscalls. A reader landing in that window sees ENOENT for a
    // file that "exists", and a process that dies after the remove but
    // before the rename loses the original file for good while the temp file
    // is left behind orphaned. `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`
    // performs the swap as one atomic operation, matching what `rename(2)`
    // already gives us for free on Unix.
    #[cfg(windows)]
    if let Err(e) = windows_replace(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(not(windows))]
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Don't leave a half-written temp behind before the caller decides
        // whether to fall back.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(unix)]
    fsync_dir(parent);

    Ok(())
}

/// Atomically move a fully written `tmp` over `path`: `rename(2)` on Unix,
/// `windows_replace` (with its bounded retry of a held target) on Windows.
/// `tmp` is left in place on failure; the caller removes it.
pub fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        windows_replace(tmp, path)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, path)
    }
}

/// Atomically replace `path` with `tmp` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
/// — the Windows equivalent of POSIX `rename(2)`'s implicit replace-if-exists.
#[cfg(windows)]
fn windows_replace(tmp: &Path, path: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
    windows_move(tmp, path, MOVEFILE_REPLACE_EXISTING)
}

/// Move a fully written `source` to `destination` only if no file of that
/// name exists — publication that must never overwrite another writer's file
/// (the config migration journal). Fails with `AlreadyExists` when the
/// destination exists; retries a briefly held source or a delete-pending
/// destination like [`replace_file`] does (#2184). `source` is left in place
/// on failure; the caller removes it.
#[cfg(windows)]
pub fn move_file_without_overwrite(source: &Path, destination: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
    // Deliberately without MOVEFILE_REPLACE_EXISTING.
    windows_move(source, destination, MOVEFILE_WRITE_THROUGH)
}

/// `MoveFileExW(tmp, path, flags)` with a bounded retry of transient holds.
#[cfg(windows)]
fn windows_move(
    tmp: &Path,
    path: &Path,
    flags: windows_sys::Win32::Storage::FileSystem::MOVE_FILE_FLAGS,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    fn to_wide(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let tmp_w = to_wide(tmp);
    let path_w = to_wide(path);

    // A reader, Defender or the search indexer briefly holding either file
    // open without FILE_SHARE_DELETE makes the move fail with ACCESS_DENIED
    // (5) or SHARING_VIOLATION (32) until the handle closes; so does a
    // destination name whose deletion is still pending behind such a handle.
    // Those are transient: retry with backoff for about a second before
    // reporting the error. The window stays short on purpose — a caller of
    // `try_atomic_write_if` decides admission right before this move.
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    let mut delay = std::time::Duration::from_millis(5);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        // SAFETY: both vectors own NUL-terminated UTF-16 buffers and remain
        // alive for the duration of the call.
        let ok = unsafe { MoveFileExW(tmp_w.as_ptr(), path_w.as_ptr(), flags) };
        if ok != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        let transient = matches!(
            error.raw_os_error(),
            Some(ACCESS_DENIED | SHARING_VIOLATION)
        );
        if !transient || std::time::Instant::now() >= deadline {
            return Err(error);
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(std::time::Duration::from_millis(100));
    }
}

/// Best-effort `fsync` of a directory's inode so a preceding `rename`/`create`
/// into it survives a crash (Unix only).
#[cfg(unix)]
fn fsync_dir(dir: &Path) {
    if let Ok(f) = std::fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Make a preceding `rename`/`create`/`remove` in `dir` durable, reporting
/// failure. On Unix this fsyncs the directory. Windows cannot flush a directory
/// through a plain `File::open` (it fails with `ERROR_ACCESS_DENIED`); NTFS
/// journals directory metadata itself, so only the directory's existence is
/// verified there — the same contract as the `#[cfg(unix)]` sync sites
/// elsewhere in the crate.
pub fn sync_directory(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        if std::fs::metadata(dir)?.is_dir() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "sync target is not a directory",
            ))
        }
    }
}

/// Directory listings made on this thread, so tests assert a write path
/// lists nothing by counting operations instead of timing them.
#[cfg(any(test, feature = "test-support"))]
pub mod listings {
    use std::cell::Cell;

    thread_local! {
        static SEEN: Cell<u64> = const { Cell::new(0) };
    }

    pub fn seen() {
        SEEN.with(|n| n.set(n.get() + 1));
    }

    /// The listings since the last call.
    pub fn take() -> u64 {
        SEEN.with(|n| n.replace(0))
    }
}

/// Removes `.{filename}.lean-ctx.tmp.{pid}.{nanos}` leftovers in `parent` from
/// a crash between temp-file creation and rename (#958).
fn cleanup_orphaned_temps(parent: &Path, filename: &str) {
    const STALE_AGE: std::time::Duration = ORPHAN_AGE;
    let prefix = format!(".{filename}.lean-ctx.tmp.");
    #[cfg(any(test, feature = "test-support"))]
    listings::seen();

    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_string_lossy()
            .strip_prefix(&prefix)
            .map(str::to_string)
        else {
            continue;
        };
        let pid: Option<u32> = rest.split('.').next().and_then(|s| s.parse().ok());
        let pid_dead = pid.is_some_and(|p| !crate::process::is_alive(p));
        let stale_by_age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STALE_AGE);
        if pid_dead || stale_by_age {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// In-place overwrite of an existing file inode (`O_WRONLY|O_TRUNC`, plus
/// `O_NOFOLLOW` on Unix). Works when the parent directory is read-only but the
/// file itself is writable. Not crash-atomic — used only as a fallback when the
/// atomic path is impossible.
pub fn in_place_overwrite(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW: a symlink swapped in after the caller's checks must never
        // be followed here (mirrors the read-side O_NOFOLLOW boundary).
        opts.custom_flags(libc::O_NOFOLLOW);
    }

    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    let _ = f.flush();
    let _ = f.sync_all();

    if let Some(perms) = permissions {
        let _ = std::fs::set_permissions(path, perms.clone());
    }
    Ok(())
}

/// Why a store file could not be read safely.
#[derive(Debug)]
pub enum StoreReadError {
    /// The path, a directory on it, or the opened file is a symlink, not a regular
    /// file, or resolves outside `store_root`.
    Escapes,
    Io(std::io::Error),
}

/// Read a file of a local content store (archive, tee) for the model without
/// following links out of the store and without a check-then-open race.
///
/// The parent directory must canonicalize to a path inside `store_root`, the final
/// component is opened without following symlinks (`O_NOFOLLOW` on Unix), and the
/// opened handle must be a regular file. Whatever the path pointed at between the
/// check and the read, the bytes returned come from the file that was checked.
pub fn read_store_file(
    store_root: &std::path::Path,
    path: &std::path::Path,
) -> Result<String, StoreReadError> {
    use std::io::Read;

    let root = std::fs::canonicalize(store_root).map_err(StoreReadError::Io)?;
    let parent = path.parent().ok_or(StoreReadError::Escapes)?;
    let canonical_parent = std::fs::canonicalize(parent).map_err(StoreReadError::Io)?;
    if !canonical_parent.starts_with(&root) {
        return Err(StoreReadError::Escapes);
    }
    let link = std::fs::symlink_metadata(path).map_err(StoreReadError::Io)?;
    if link.file_type().is_symlink() || !link.is_file() {
        return Err(StoreReadError::Escapes);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|error| {
        // ELOOP: the final component was swapped for a symlink after the check.
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return StoreReadError::Escapes;
        }
        StoreReadError::Io(error)
    })?;
    let opened = file.metadata().map_err(StoreReadError::Io)?;
    if !opened.is_file() {
        return Err(StoreReadError::Escapes);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != link.dev() || opened.ino() != link.ino() {
            return Err(StoreReadError::Escapes);
        }
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(StoreReadError::Io)?;
    Ok(content)
}

/// True for errors that mean "this directory won't accept create/rename" even
/// though the target file may be writable: `EROFS` (read-only fs) plus
/// `EACCES`/`EPERM` (directory write denied).
pub fn is_readonly_dir_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            e.raw_os_error(),
            Some(libc::EROFS | libc::EACCES | libc::EPERM)
        )
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Atomic write with the read-only-directory in-place fallback (#459). Tries the
/// crash-atomic temp+rename first; if that fails because the *directory* is
/// read-only/permission-denied but an existing file inode is writable, overwrite
/// it in place. `permissions`, when given, is applied to the written file.
pub fn write_bytes_with_fallback(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
) -> Result<(), String> {
    write_bytes_with_fallback_if(path, bytes, permissions, || true).map(|_| ())
}

/// [`write_bytes_with_fallback`] with a last word for the caller, asked right
/// before the replace (see [`try_atomic_write_if`]) and again before the
/// in-place fallback. `Ok(false)` means it said no and `path` is untouched.
pub fn write_bytes_with_fallback_if(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&std::fs::Permissions>,
    may_commit: impl Fn() -> bool,
) -> Result<bool, String> {
    let refused = std::cell::Cell::new(false);
    let admitted = || {
        refused.set(!may_commit());
        !refused.get()
    };
    match try_atomic_write_if(path, bytes, permissions, admitted) {
        Ok(()) => Ok(true),
        Err(_) if refused.get() => Ok(false),
        Err(e) if is_readonly_dir_error(&e) && path.is_file() => {
            if !may_commit() {
                return Ok(false);
            }
            in_place_overwrite(path, bytes, permissions)
                .map(|()| true)
                .map_err(|fallback_err| {
                    format!(
                        "atomic write failed ({e}); in-place fallback also failed: {fallback_err} ({})",
                        path.display()
                    )
                })
        }
        Err(e) => Err(format!("atomic write failed: {e} ({})", path.display())),
    }
}

/// Sets `path` to mode 0700 on Unix, but only when its mode differs (GH #2227).
///
/// A `chmod` updates the inode's ctime and raises an inotify `IN_ATTRIB` event
/// even when the mode stays the same, so an unconditional chmod on a path that
/// runs per call floods watchers, backup and sync tools. Like `chmod`, this
/// follows a symlink at `path`. A no-op on other platforms. The engine
/// re-exports it as `core::secure_fs::restrict_to_owner`.
pub fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if std::fs::metadata(path)?.permissions().mode() & 0o7777 != 0o700 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_dir_error_classification() {
        assert!(is_readonly_dir_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_readonly_dir_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        #[cfg(unix)]
        {
            assert!(is_readonly_dir_error(&std::io::Error::from_raw_os_error(
                libc::EROFS
            )));
            assert!(is_readonly_dir_error(&std::io::Error::from_raw_os_error(
                libc::EACCES
            )));
            assert!(is_readonly_dir_error(&std::io::Error::from_raw_os_error(
                libc::EPERM
            )));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fsync_dir_succeeds_on_a_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        fsync_dir(dir.path());
    }

    // --- #958: orphaned-temp sweep ---

    #[test]
    fn cleanup_orphaned_temps_removes_dead_pid_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let filename = "cfg.toml";
        let dead_pid = 999_999_999u32;
        let orphan = dir
            .path()
            .join(format!(".{filename}.lean-ctx.tmp.{dead_pid}.123"));
        std::fs::write(&orphan, b"stale").unwrap();

        cleanup_orphaned_temps(dir.path(), filename);

        assert!(
            !orphan.exists(),
            "orphaned temp with a dead PID must be removed"
        );
    }

    #[test]
    fn cleanup_orphaned_temps_keeps_fresh_temp_from_a_live_pid() {
        let dir = tempfile::tempdir().unwrap();
        let filename = "cfg.toml";
        let my_pid = std::process::id();
        let in_progress = dir
            .path()
            .join(format!(".{filename}.lean-ctx.tmp.{my_pid}.123"));
        std::fs::write(&in_progress, b"still writing").unwrap();

        cleanup_orphaned_temps(dir.path(), filename);

        assert!(
            in_progress.exists(),
            "a live writer's own in-progress temp must survive"
        );
    }

    #[test]
    fn cleanup_orphaned_temps_removes_old_temp_even_with_a_live_pid() {
        let dir = tempfile::tempdir().unwrap();
        let filename = "cfg.toml";
        let my_pid = std::process::id();
        let ancient = dir
            .path()
            .join(format!(".{filename}.lean-ctx.tmp.{my_pid}.123"));
        std::fs::write(&ancient, b"ancient").unwrap();
        filetime::set_file_mtime(&ancient, filetime::FileTime::from_unix_time(0, 0)).unwrap();

        cleanup_orphaned_temps(dir.path(), filename);

        assert!(
            !ancient.exists(),
            "ancient temp must be removed regardless of PID liveness"
        );
    }

    #[test]
    fn cleanup_orphaned_temps_ignores_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let filename = "cfg.toml";
        let unrelated = dir.path().join("other-file.txt");
        std::fs::write(&unrelated, b"keep me").unwrap();

        cleanup_orphaned_temps(dir.path(), filename);

        assert!(unrelated.exists(), "non-matching files must be left alone");
    }
    #[test]
    fn try_atomic_write_creates_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        try_atomic_write(&path, b"first", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        // No leftover temp files.
        let strays: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".lean-ctx.tmp."))
            .collect();
        assert!(strays.is_empty(), "temp file must not linger");
        try_atomic_write(&path, b"second", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");

        // A commit the caller does not admit leaves the target as it was
        // and nothing staged behind.
        let refused = try_atomic_write_if(&path, b"third", None, || false).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn in_place_overwrite_truncates_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.jsonc");
        std::fs::write(&path, b"longer original content").unwrap();
        in_place_overwrite(&path, b"short", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"short");
    }

    #[cfg(unix)]
    #[test]
    fn fallback_overwrites_when_parent_dir_is_readonly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.toml");
        std::fs::write(&path, b"original").unwrap();
        // Read-only parent dir: temp+rename is impossible, but the file inode
        // stays writable, so the in-place fallback must succeed.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let res = write_bytes_with_fallback(&path, b"updated", None);
        let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
        res.expect("read-only-dir fallback must succeed");
        assert_eq!(std::fs::read(&path).unwrap(), b"updated");
    }

    /// Opens `path` the way Defender or an indexer does — without
    /// FILE_SHARE_DELETE — and closes it after `hold` on another thread.
    #[cfg(windows)]
    fn hold_without_share_delete(
        path: &Path,
        hold: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .expect("hold");
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(handle);
        })
    }

    /// #2184: a freshly written journal file still held by a scanner is
    /// published once the handle closes, instead of pausing the migration.
    #[cfg(windows)]
    #[test]
    fn publish_without_overwrite_waits_out_a_held_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join(".journal.tmp");
        let destination = dir.path().join("journal");
        std::fs::write(&source, b"journal").unwrap();
        let held = hold_without_share_delete(&source, std::time::Duration::from_millis(300));
        move_file_without_overwrite(&source, &destination).expect("published after the hold");
        held.join().unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"journal");
        assert!(!source.exists());
    }

    /// The retry never turns into an overwrite: an existing destination is
    /// refused at once with `AlreadyExists`, held or not.
    #[cfg(windows)]
    #[test]
    fn publish_without_overwrite_refuses_an_existing_destination_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join(".journal.tmp");
        let destination = dir.path().join("journal");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&destination, b"owned").unwrap();
        let started = std::time::Instant::now();
        let error = move_file_without_overwrite(&source, &destination).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert_eq!(std::fs::read(&destination).unwrap(), b"owned");
        assert!(source.exists(), "the caller removes the source");
    }

    /// The replace keeps its bounded retry of a held target.
    #[cfg(windows)]
    #[test]
    fn replace_waits_out_a_held_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"old").unwrap();
        let held = hold_without_share_delete(&path, std::time::Duration::from_millis(300));
        try_atomic_write(&path, b"new", None).expect("replaced after the hold");
        held.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
}
