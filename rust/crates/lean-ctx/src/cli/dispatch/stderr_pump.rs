// SPDX-License-Identifier: Apache-2.0
//! Keeps a stdio MCP server responsive when its host never reads stderr
//! (GH #2300, OpenCode 1.x).
//!
//! A host that spawns `lean-ctx mcp` with a stderr pipe it never drains lets
//! that pipe fill (64 KiB on Linux). The next write to fd 2 (a tracing event,
//! an `eprintln!`, a child process that inherited stderr) then blocks in
//! `write(2)`, and with it the Tokio worker that emitted it, until the server
//! stops answering.
//!
//! [`install`] puts a private pipe on fd 2. A reader thread drains it into a
//! bounded queue that drops its oldest bytes when full; a writer thread
//! forwards the queue to the host's stderr with ordinary blocking writes. A
//! host that never reads blocks only the writer thread; every writer in the
//! process, and every child that inherits fd 2, writes into a pipe that is
//! always being read.
//!
//! No descriptor flag is changed: `O_NONBLOCK` belongs to the open file
//! description, which the host's stderr may share with its own process or
//! other children (`stdio: inherit`, a journald or CI log pipe), so setting
//! it on our copy would make *their* writes fail with `EAGAIN`.

use std::collections::VecDeque;
use std::io;
use std::os::fd::RawFd;
use std::sync::{Arc, Condvar, Mutex};

const CHUNK: usize = 8192;
/// What the queue holds while the host does not read; older bytes go first.
const QUEUE_LIMIT: usize = 256 * 1024;
/// Written once after the queue had to drop bytes, before what follows.
pub(crate) const DROPPED_MARKER: &[u8] = b"[lean-ctx: stderr output dropped]\n";

/// Installs the pump on fd 2. Best effort: on any failure stderr stays as it
/// was.
pub(super) fn install() {
    let _ = install_on(libc::STDERR_FILENO);
}

/// Installs the pump on `target`. Returns `false` (and changes nothing) when
/// `target` is not a pipe or socket: a file or a terminal does not stay full.
pub(crate) fn install_on(target: RawFd) -> io::Result<bool> {
    if !is_pipe_or_socket(target) {
        return Ok(false);
    }
    // SAFETY: plain descriptor syscalls; every descriptor created here is
    // checked, and closed on the error paths.
    unsafe {
        let host = libc::fcntl(target, libc::F_DUPFD_CLOEXEC, 3);
        if host < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fds = [0 as libc::c_int; 2];
        if libc::pipe(fds.as_mut_ptr()) < 0 {
            let error = io::Error::last_os_error();
            libc::close(host);
            return Err(error);
        }
        let [read_end, write_end] = fds;
        libc::fcntl(read_end, libc::F_SETFD, libc::FD_CLOEXEC);

        let queue = Arc::new(Queue::default());
        let writer_queue = Arc::clone(&queue);
        let writer = std::thread::Builder::new()
            .name("lean-ctx-stderr-out".into())
            .spawn(move || forward(&writer_queue, host));
        if writer.is_err() {
            libc::close(read_end);
            libc::close(write_end);
            libc::close(host);
            return Err(io::Error::other("cannot start the stderr writer"));
        }
        let closer = Arc::clone(&queue);
        let reader = std::thread::Builder::new()
            .name("lean-ctx-stderr-in".into())
            .spawn(move || drain(read_end, &queue));
        if reader.is_err() {
            // The writer owns `host`: closing the queue lets it close `host`
            // and end instead of staying parked on an empty queue.
            closer.close();
            libc::close(read_end);
            libc::close(write_end);
            return Err(io::Error::other("cannot start the stderr reader"));
        }
        if libc::dup2(write_end, target) < 0 {
            let error = io::Error::last_os_error();
            // The reader sees end of file and closes `read_end`.
            libc::close(write_end);
            return Err(error);
        }
        libc::close(write_end);
    }
    Ok(true)
}

fn is_pipe_or_socket(fd: RawFd) -> bool {
    // SAFETY: fstat writes into the zeroed struct only.
    unsafe {
        let mut stat: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &raw mut stat) != 0 {
            return false;
        }
        let kind = stat.st_mode & libc::S_IFMT;
        kind == libc::S_IFIFO || kind == libc::S_IFSOCK
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    bytes: VecDeque<u8>,
    /// Bytes were dropped since the writer last took from the queue.
    dropped: bool,
    /// Every writer of the private pipe is gone.
    closed: bool,
}

impl Queue {
    /// Appends `chunk`, dropping the oldest bytes beyond [`QUEUE_LIMIT`].
    /// Never blocks on the host.
    fn push(&self, chunk: &[u8]) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.bytes.extend(chunk);
        let excess = state.bytes.len().saturating_sub(QUEUE_LIMIT);
        if excess > 0 {
            state.bytes.drain(..excess);
            state.dropped = true;
        }
        drop(state);
        self.ready.notify_one();
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        self.ready.notify_one();
    }

    /// The next bytes to forward (marker first after a drop), or `None` once
    /// the queue is closed and empty.
    fn take(&self) -> Option<Vec<u8>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.bytes.is_empty() && !state.closed {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if state.bytes.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        if std::mem::take(&mut state.dropped) {
            out.extend_from_slice(DROPPED_MARKER);
        }
        let n = state.bytes.len().min(CHUNK);
        out.extend(state.bytes.drain(..n));
        Some(out)
    }
}

/// Reads the private pipe until every writer is gone. Only ever blocks on
/// the pipe itself, never on the host.
fn drain(source: RawFd, queue: &Queue) {
    let mut buffer = [0u8; CHUNK];
    loop {
        // SAFETY: reads into a buffer of the stated length.
        let read = unsafe { libc::read(source, buffer.as_mut_ptr().cast(), CHUNK) };
        if read < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if read == 0 {
            break;
        }
        queue.push(&buffer[..read.unsigned_abs()]);
    }
    queue.close();
    // SAFETY: owned by this thread.
    unsafe { libc::close(source) };
}

/// Forwards the queue to `host` with blocking writes. A host that never
/// reads parks this thread only; once the host is gone, the rest is
/// discarded.
fn forward(queue: &Queue, host: RawFd) {
    let mut host_open = true;
    while let Some(chunk) = queue.take() {
        if host_open {
            host_open = write_all(host, &chunk);
        }
    }
    // SAFETY: owned by this thread.
    unsafe { libc::close(host) };
}

fn write_all(fd: RawFd, mut chunk: &[u8]) -> bool {
    while !chunk.is_empty() {
        // SAFETY: writes from a slice of the stated length.
        let written = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
        if written > 0 {
            chunk = &chunk[written.unsigned_abs()..];
        } else if written == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn pipe() -> (RawFd, RawFd) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe writes two descriptors into the two-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn status_flags(fd: RawFd) -> libc::c_int {
        // SAFETY: F_GETFL only reads the flags of a descriptor this test owns.
        unsafe { libc::fcntl(fd, libc::F_GETFL) }
    }

    fn write_fd(fd: RawFd, data: &[u8]) {
        assert!(
            write_all(fd, data),
            "write failed: {}",
            io::Error::last_os_error()
        );
    }

    #[test]
    fn writes_never_block_when_the_host_never_reads() {
        // The host side: a pipe whose read end nobody drains. A second
        // descriptor on the same open file description stands in for the
        // host's own stderr (`stdio: inherit`).
        let (host_read, host_write) = pipe();
        // SAFETY: dup of a descriptor this test owns.
        let hosts_own = unsafe { libc::dup(host_write) };
        let flags_before = status_flags(hosts_own);
        assert!(install_on(host_write).unwrap());
        // Without the pump the first ~64 KiB fill the pipe and the next write
        // blocks forever; with it, 4 MiB go through promptly.
        let line = [b'x'; 1024];
        let started = Instant::now();
        for _ in 0..4096 {
            write_fd(host_write, &line);
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "writes blocked"
        );
        // The shared description stays blocking: the host's own writes still
        // block (other bits may change: macOS sets FWASWRITTEN on first write).
        assert_eq!(flags_before & libc::O_NONBLOCK, 0);
        assert_eq!(status_flags(hosts_own) & libc::O_NONBLOCK, 0);
        // SAFETY: closes descriptors this test owns, once.
        unsafe {
            libc::close(host_write);
            libc::close(hosts_own);
            libc::close(host_read);
        }
    }

    #[test]
    fn a_reading_host_still_gets_the_output() {
        let (host_read, host_write) = pipe();
        assert!(install_on(host_write).unwrap());
        write_fd(host_write, b"diagnostic line\n");
        let mut buffer = [0u8; 64];
        // SAFETY: reads into a buffer of the stated length.
        let n = unsafe { libc::read(host_read, buffer.as_mut_ptr().cast(), buffer.len()) };
        assert_eq!(&buffer[..n.unsigned_abs()], b"diagnostic line\n");
        // SAFETY: closes descriptors this test owns, once.
        unsafe {
            libc::close(host_write);
            libc::close(host_read);
        }
    }

    #[test]
    fn a_full_queue_drops_the_oldest_and_marks_it_once() {
        let queue = Queue::default();
        queue.push(b"old");
        queue.push(&vec![b'n'; QUEUE_LIMIT]);
        queue.push(b"tail");
        queue.close();
        let mut out = Vec::new();
        while let Some(chunk) = queue.take() {
            out.extend(chunk);
        }
        assert!(out.starts_with(DROPPED_MARKER), "marker first");
        let rest = &out[DROPPED_MARKER.len()..];
        assert_eq!(rest.len(), QUEUE_LIMIT);
        assert!(rest.ends_with(b"tail"));
        assert!(!rest.windows(3).any(|w| w == b"old"));
        assert_eq!(
            out.windows(DROPPED_MARKER.len())
                .filter(|w| *w == DROPPED_MARKER)
                .count(),
            1
        );
    }

    #[test]
    fn files_are_left_alone() {
        use std::os::fd::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        assert!(!install_on(file.as_raw_fd()).unwrap());
    }
}
