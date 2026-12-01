// SPDX-License-Identifier: Apache-2.0
//! Access grants → Unix users: the pure half of the key sync.
//!
//! The cloud answers the granted public keys of this computer (design
//! §2.3a, `GET /v1/me/computer/authorized-keys`, instance token):
//! `{"keys":[{"public_key","fingerprint","user_id","unix_user","admin"}]}`.
//! [`desired`] turns that answer into one key set per Unix user, dropping
//! every entry whose user name or key is not of the strict form (a dropped
//! entry grants nothing, so a malformed answer can only take access away).
//! [`diff`] compares it with the users this daemon created and names the
//! steps; `users.rs` carries them out.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::config::Role;

/// The group every grantee's user is in (sshd `AllowGroups lc-users`).
#[cfg(target_os = "linux")]
pub(crate) const GROUP_USERS: &str = "lc-users";
/// The extra group of a `weave_host` grantee (sshd `Match Group lc-diag`
/// forces the diagnostic menu).
#[cfg(target_os = "linux")]
pub(crate) const GROUP_DIAG: &str = "lc-diag";
/// The forced command of every key on a `weave_host` computer.
pub(crate) const DIAG_COMMAND: &str = "lean-ctx computer diag";

/// `lc-` and 8 to 16 lowercase letters or digits: the cloud's `unix_user`
/// column check (API §22 issues `lc-` and 12 hex digits).
pub(crate) fn valid_unix_user(name: &str) -> bool {
    name.strip_prefix("lc-").is_some_and(|rest| {
        (8..=16).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// The key types sshd accepts here.
const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "sk-ssh-ed25519@openssh.com",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ecdsa-sha2-nistp256@openssh.com",
    "ssh-rsa",
];

/// The longest base64 key blob accepted (an RSA-16384 key is ~2.8 KB).
const MAX_BLOB: usize = 4096;

/// `<type> <base64>` of a public key, its comment dropped; `None` for
/// anything else (options, several lines, an unknown type).
pub(crate) fn canonical_key(public_key: &str) -> Option<String> {
    let mut parts = public_key.trim().split(' ');
    let kind = parts.next()?;
    let blob = parts.next()?;
    if !KEY_TYPES.contains(&kind) {
        return None;
    }
    let body = blob.trim_end_matches('=');
    if body.is_empty()
        || blob.len() > MAX_BLOB
        || blob.len() - body.len() > 2
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return None;
    }
    // A comment may follow; it is dropped, but must stay printable ASCII.
    let rest: Vec<&str> = parts.collect();
    if rest
        .iter()
        .any(|p| !p.bytes().all(|b| b.is_ascii_graphic()))
    {
        return None;
    }
    Some(format!("{kind} {blob}"))
}

#[derive(Deserialize)]
struct Answer {
    keys: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    public_key: String,
    unix_user: String,
}

/// The users and keys an answer grants, plus how many entries were dropped.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Desired {
    pub users: BTreeMap<String, Vec<String>>,
    pub dropped: usize,
}

/// Parse the authorized-keys answer.
pub(crate) fn desired(body: &[u8]) -> Result<Desired, String> {
    let answer: Answer =
        serde_json::from_slice(body).map_err(|e| format!("authorized keys answer: {e}"))?;
    let mut out = Desired::default();
    for entry in answer.keys {
        match (
            valid_unix_user(&entry.unix_user),
            canonical_key(&entry.public_key),
        ) {
            (true, Some(key)) => {
                let keys = out.users.entry(entry.unix_user).or_default();
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            _ => out.dropped += 1,
        }
    }
    for keys in out.users.values_mut() {
        keys.sort();
    }
    Ok(out)
}

/// The hand-off from the unprivileged agent to the root user sync: the
/// checked grants in the cloud's own answer shape, so the root side parses
/// them again with [`desired`] and trusts nothing the agent wrote.
pub(crate) fn handoff(desired: &Desired) -> Vec<u8> {
    let keys: Vec<serde_json::Value> = desired
        .users
        .iter()
        .flat_map(|(user, keys)| {
            keys.iter()
                .map(move |key| serde_json::json!({"public_key": key, "unix_user": user}))
        })
        .collect();
    serde_json::json!({ "keys": keys }).to_string().into_bytes()
}

/// The `authorized_keys` file of a user with `keys` on a computer of `role`.
pub(crate) fn render_keys(role: Role, keys: &[String]) -> String {
    let mut out = String::new();
    for key in keys {
        if role == Role::WeaveHost {
            out.push_str("restrict,command=\"");
            out.push_str(DIAG_COMMAND);
            out.push_str("\" ");
        }
        out.push_str(key);
        out.push('\n');
    }
    out
}

/// The digest of a rendered `authorized_keys`, to skip unchanged rewrites.
pub(crate) fn keys_digest(rendered: &str) -> String {
    blake3::hash(rendered.as_bytes()).to_hex().to_string()
}

/// One user this daemon created, as recorded in its state file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Managed {
    /// Whether the user currently has a grant (else locked, home kept).
    pub active: bool,
    /// [`keys_digest`] of the keys last written; empty while none are (a
    /// user recorded before `useradd`, or one whose revoke began), so a
    /// grant for it unlocks the account again before writing keys.
    pub keys: String,
}

impl Managed {
    /// The record written before `useradd`: a crash or a failed
    /// `useradd` leaves a record, never an unrecorded user the sync would
    /// then refuse to touch.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn pending() -> Self {
        Self {
            active: true,
            keys: String::new(),
        }
    }

    /// Record a revoke attempt. The user counts as revoked only when its
    /// keys were emptied *and* its account expired; otherwise it stays
    /// active, so the next sync plans the revoke again.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn record_revoke(&mut self, emptied: bool, expired: bool) {
        if emptied || expired {
            self.keys.clear();
        }
        if emptied && expired {
            self.active = false;
        }
    }
}

/// The state file: every user this daemon created. Only these are ever
/// changed; a user the daemon did not create is never touched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedUsers {
    pub users: BTreeMap<String, Managed>,
}

/// One step of a sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Create the user, then write its keys.
    Create { user: String, keys: String },
    /// Unlock a user whose grant came back, then write its keys.
    Reactivate { user: String, keys: String },
    /// Rewrite the keys of an active user.
    SetKeys { user: String, keys: String },
    /// Lock the user, empty its keys, end its sessions; keep its home.
    Revoke { user: String },
}

/// The steps that take `managed` to `desired` on a computer of `role`.
pub(crate) fn diff(role: Role, desired: &Desired, managed: &ManagedUsers) -> Vec<Step> {
    let mut steps = Vec::new();
    for (user, keys) in &desired.users {
        let rendered = render_keys(role, keys);
        match managed.users.get(user) {
            None => steps.push(Step::Create {
                user: user.clone(),
                keys: rendered,
            }),
            Some(m) if !m.active || m.keys.is_empty() => steps.push(Step::Reactivate {
                user: user.clone(),
                keys: rendered,
            }),
            Some(m) if m.keys != keys_digest(&rendered) => steps.push(Step::SetKeys {
                user: user.clone(),
                keys: rendered,
            }),
            Some(_) => {}
        }
    }
    for (user, m) in &managed.users {
        if m.active && !desired.users.contains_key(user) {
            steps.push(Step::Revoke { user: user.clone() });
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
    const ED2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBc8nTy6vxDLkLs0yX7oQ1VWm3qzqv1h3dpdX6oJp9Ab";

    fn answer(entries: &[(&str, &str)]) -> Vec<u8> {
        let keys: Vec<_> = entries
            .iter()
            .map(|(user, key)| {
                serde_json::json!({"public_key": key, "fingerprint": "SHA256:x",
                    "user_id": "u", "unix_user": user, "admin": false})
            })
            .collect();
        serde_json::json!({ "keys": keys }).to_string().into_bytes()
    }

    #[test]
    fn unix_user_names_are_strict() {
        for good in ["lc-0123456789ab", "lc-abcdefgh", "lc-0123456789abcdef"] {
            assert!(valid_unix_user(good), "{good}");
        }
        for bad in [
            "root",
            "lc-",
            "lc-weave",
            "lc-users",
            "lc-diag",
            "lc-ABCDEF012345",
            "lc-0123456789abcdef0",
            "lc-0123-56789ab",
            "lc-01234567../",
            "xlc-0123456789ab",
            "lc-0123456789ab\n",
            "lc-01234567 9ab",
            "-lc-0123456789",
        ] {
            assert!(!valid_unix_user(bad), "{bad:?}");
        }
    }

    #[test]
    fn keys_are_reduced_to_type_and_blob() {
        assert_eq!(canonical_key(&format!("{ED} anna@laptop")).unwrap(), ED);
        assert_eq!(canonical_key(ED).unwrap(), ED);
        for bad in [
            format!("command=\"sh\" {ED}"),
            format!("restrict {ED}"),
            format!("{ED}\nssh-ed25519 AAAA"),
            "ssh-dss AAAAB3NzaC1kc3M=".to_string(),
            "ssh-ed25519".to_string(),
            "ssh-ed25519 AAA$AAA".to_string(),
            "ssh-ed25519 AAAA===".to_string(),
            format!("{ED} comment\twith tab"),
            String::new(),
        ] {
            assert!(canonical_key(&bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn an_answer_groups_keys_per_user_and_drops_bad_entries() {
        let body = answer(&[
            ("lc-0123456789ab", ED2),
            ("lc-0123456789ab", ED),
            ("lc-0123456789ab", ED),
            ("root", ED),
            ("lc-ffffffffffff", "command=\"sh\" ssh-ed25519 AAAA"),
        ]);
        let d = desired(&body).unwrap();
        assert_eq!(d.dropped, 2);
        assert_eq!(d.users.len(), 1);
        // Keys come back deduplicated and sorted, independent of answer order.
        let mut want = vec![ED.to_string(), ED2.to_string()];
        want.sort();
        assert_eq!(d.users["lc-0123456789ab"], want);
        assert!(desired(b"{\"keys\":null}").is_err());
        assert!(desired(b"[]").is_err());
        assert_eq!(desired(b"{\"keys\":[]}").unwrap(), Desired::default());
    }

    #[test]
    fn a_weave_host_key_carries_the_forced_diag_command() {
        let keys = vec![ED.to_string()];
        assert_eq!(
            render_keys(Role::WeaveHost, &keys),
            format!("restrict,command=\"lean-ctx computer diag\" {ED}\n")
        );
        assert_eq!(render_keys(Role::General, &keys), format!("{ED}\n"));
    }

    fn managed(entries: &[(&str, bool, &str)]) -> ManagedUsers {
        ManagedUsers {
            users: entries
                .iter()
                .map(|(u, active, keys)| {
                    (
                        (*u).to_string(),
                        Managed {
                            active: *active,
                            keys: (*keys).to_string(),
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn grants_diff_into_create_reactivate_rekey_and_revoke() {
        let role = Role::WeaveHost;
        let d = desired(&answer(&[
            ("lc-aaaaaaaaaaaa", ED),
            ("lc-bbbbbbbbbbbb", ED),
            ("lc-cccccccccccc", ED2),
            ("lc-dddddddddddd", ED),
        ]))
        .unwrap();
        let same = keys_digest(&render_keys(role, &[ED.to_string()]));
        let state = managed(&[
            ("lc-bbbbbbbbbbbb", false, &same),
            ("lc-cccccccccccc", true, &same),
            ("lc-dddddddddddd", true, &same),
            ("lc-eeeeeeeeeeee", true, &same),
            ("lc-ffffffffffff", false, &same),
        ]);
        let steps = diff(role, &d, &state);
        let rendered = |k: &str| render_keys(role, &[k.to_string()]);
        assert_eq!(
            steps,
            vec![
                Step::Create {
                    user: "lc-aaaaaaaaaaaa".into(),
                    keys: rendered(ED)
                },
                Step::Reactivate {
                    user: "lc-bbbbbbbbbbbb".into(),
                    keys: rendered(ED)
                },
                Step::SetKeys {
                    user: "lc-cccccccccccc".into(),
                    keys: rendered(ED2)
                },
                Step::Revoke {
                    user: "lc-eeeeeeeeeeee".into()
                },
            ]
        );
    }

    #[test]
    fn an_empty_answer_revokes_every_active_managed_user_and_nothing_else() {
        let state = managed(&[
            ("lc-aaaaaaaaaaaa", true, "x"),
            ("lc-bbbbbbbbbbbb", false, "x"),
        ]);
        assert_eq!(
            diff(Role::General, &Desired::default(), &state),
            vec![Step::Revoke {
                user: "lc-aaaaaaaaaaaa".into()
            }]
        );
        // Unmanaged users never appear: the diff only knows managed ones.
        assert!(diff(Role::General, &Desired::default(), &ManagedUsers::default()).is_empty());
    }

    #[test]
    fn a_revoke_that_failed_in_part_is_planned_again() {
        let user = "lc-aaaaaaaaaaaa";
        let none = Desired::default();
        let revoke = vec![Step::Revoke { user: user.into() }];
        for (emptied, expired) in [(false, false), (true, false), (false, true)] {
            let mut state = managed(&[(user, true, "digest")]);
            state
                .users
                .get_mut(user)
                .unwrap()
                .record_revoke(emptied, expired);
            assert!(state.users[user].active, "{emptied} {expired}");
            assert_eq!(diff(Role::General, &none, &state), revoke);
        }
        let mut state = managed(&[(user, true, "digest")]);
        state.users.get_mut(user).unwrap().record_revoke(true, true);
        assert_eq!(
            state.users[user],
            Managed {
                active: false,
                keys: String::new()
            }
        );
        assert!(diff(Role::General, &none, &state).is_empty());
    }

    #[test]
    fn a_grant_after_a_partial_revoke_or_a_pending_create_unlocks_first() {
        let role = Role::General;
        let user = "lc-aaaaaaaaaaaa";
        let d = desired(&answer(&[(user, ED)])).unwrap();
        let reactivate = vec![Step::Reactivate {
            user: user.into(),
            keys: render_keys(role, &[ED.to_string()]),
        }];
        // The account expired but the keys could not be emptied.
        let mut state = managed(&[(user, true, "digest")]);
        state
            .users
            .get_mut(user)
            .unwrap()
            .record_revoke(false, true);
        assert_eq!(diff(role, &d, &state), reactivate);
        // Recorded before a useradd that failed or never finished.
        let mut state = ManagedUsers::default();
        state.users.insert(user.into(), Managed::pending());
        assert_eq!(diff(role, &d, &state), reactivate);
    }

    #[test]
    fn the_handoff_reads_back_as_the_same_grants() {
        let body = serde_json::json!({"keys": [
            {"public_key": ED, "unix_user": "lc-0123456789ab", "admin": true},
            {"public_key": ED2, "unix_user": "lc-0123456789ab"},
            {"public_key": ED, "unix_user": "lc-aaaabbbbcccc"},
            {"public_key": ED, "unix_user": "root"},
        ]});
        let first = desired(body.to_string().as_bytes()).unwrap();
        let again = desired(&handoff(&first)).unwrap();
        assert_eq!(again.users, first.users);
        assert_eq!(again.dropped, 0);
        assert_eq!(
            desired(&handoff(&Desired::default())).unwrap(),
            Desired::default()
        );
    }
}
