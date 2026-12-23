// SPDX-License-Identifier: Apache-2.0
//! The `git` command for calls that only read the user's repository.
//!
//! It runs with `GIT_OPTIONAL_LOCKS=0`, so a `git status` from lean-ctx never
//! refreshes and rewrites `.git/index` or races the user's own git.

use std::process::Command;

/// Git's switch for optional locks (`git status` refreshing the index).
pub const OPTIONAL_LOCKS_ENV: &str = "GIT_OPTIONAL_LOCKS";

/// Tell this git child not to take optional locks.
pub fn skip_optional_locks(command: &mut Command) -> &mut Command {
    command.env(OPTIONAL_LOCKS_ENV, "0")
}

/// `git` for a call that only reads the repository.
#[must_use]
pub fn read_only_command() -> Command {
    let mut command = Command::new("git");
    skip_optional_locks(&mut command);
    command
}
