// SPDX-License-Identifier: Apache-2.0
//! Source connector (`lean-ctx source run`): keeps a linked vault and an
//! external knowledge source in step over the open source contract
//! (`/api/source/v1`), so any system that speaks the contract can feed a
//! vault and receive the pages other instances shared there.
//!
//! Two directions, one cycle ([`cycle`]):
//! - **import**: the source's own items (ids `<instance>.<kind>.…`) become
//!   doc pages of the vault; a withdrawn item becomes a tombstone page, so
//!   every other instance of the vault withdraws it too;
//! - **mirror**: pages other instances wrote into the vault go back to the
//!   source as mirrors (`/mirrors/batch`, at most [`client::BATCH_MAX`] per
//!   request); a tombstone page deletes the mirror.
//!
//! Wake-ups only say *that* something changed: the source's `/events`
//! stream, a moved replica (the daemon pulled a `log.advanced`), and a full
//! reconcile every [`RECONCILE`]. Content always comes from `/items/{id}`
//! or the signed vault. `rev` and cursors are opaque strings compared for
//! equality only; `full: true` resets the delta.
//!
//! Every mirror passes the installation's screening before it leaves the
//! machine; person fields (owner, editors, any e-mail value) are dropped.
//! The source key is read from the environment or a 0600 file, never from
//! argv, and never reaches logs or errors.

pub mod agents;
pub mod client;
pub mod cycle;
pub mod page;
pub mod state;
pub mod wire;

#[cfg(test)]
mod agents_tests;
#[cfg(test)]
mod tests;

/// How often the connector compares both sides in full.
pub const RECONCILE: std::time::Duration = std::time::Duration::from_secs(60);
