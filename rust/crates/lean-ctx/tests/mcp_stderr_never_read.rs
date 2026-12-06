// SPDX-License-Identifier: Apache-2.0
//! #2300: OpenCode 1.x spawns `lean-ctx mcp` with a stderr pipe it never
//! reads. Once that pipe was full, the next diagnostic blocked a Tokio worker
//! in `write(2)` and the server stopped answering. Here the stderr pipe is
//! full before the server starts and is never read; every request must still
//! be answered.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(60);

/// A pipe whose buffer is already full: the next write to `write_end`
/// blocks until someone reads, which nobody does.
fn full_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe writes two descriptors into the two-element array.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let [read_end, write_end]: [RawFd; 2] = fds;
    // SAFETY: fcntl/write on the fresh pipe's write end with a buffer of the stated length; both ends are then owned by OwnedFd exactly once.
    unsafe {
        let flags = libc::fcntl(write_end, libc::F_GETFL);
        libc::fcntl(write_end, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let chunk = [b'.'; 4096];
        while libc::write(write_end, chunk.as_ptr().cast(), chunk.len()) > 0 {}
        // One byte at a time for the last partial page.
        while libc::write(write_end, chunk.as_ptr().cast(), 1) > 0 {}
        libc::fcntl(write_end, libc::F_SETFL, flags);
        (
            OwnedFd::from_raw_fd(read_end),
            OwnedFd::from_raw_fd(write_end),
        )
    }
}

#[test]
fn mcp_server_answers_while_its_stderr_is_never_read() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    for i in 0..20 {
        std::fs::write(
            project.path().join(format!("file_{i}.rs")),
            format!("pub fn function_{i}() -> u32 {{ {i} }}\n").repeat(50),
        )
        .unwrap();
    }
    let (_never_read, stderr_write) = full_pipe();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lean-ctx"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("LEAN_CTX_DATA_DIR", home.path().join("data"))
        .env("LEAN_CTX_TELEMETRY", "0")
        // As chatty as a host may make it: every diagnostic hits fd 2.
        .env("LEAN_CTX_LOG", "debug")
        .current_dir(project.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_write))
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdin = child.stdin.take().unwrap();
    let mut send = |message: String| {
        stdin.write_all(message.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };
    let await_id = |id: u64| -> Result<String, String> {
        let needle = format!("\"id\":{id}");
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(left) {
                Ok(line) if line.contains(&needle) => return Ok(line),
                Ok(_) => {}
                Err(_) => return Err(format!("no answer to request {id} within {BUDGET:?}")),
            }
        }
    };

    send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"opencode","version":"1.19.6"}}}"#.into());
    let outcome = await_id(1).and_then(|_| {
        send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.into());
        send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.into());
        await_id(2)?;
        for i in 0..20u64 {
            let path = project.path().join(format!("file_{i}.rs"));
            send(format!(
                r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"ctx_read","arguments":{{"path":{:?}}}}}}}"#,
                10 + i,
                path.to_string_lossy()
            ));
            await_id(10 + i)?;
        }
        Ok(String::new())
    });

    let _ = child.kill();
    let _ = child.wait();
    if let Err(message) = outcome {
        panic!("{message}");
    }
}
