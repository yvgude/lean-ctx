// SPDX-License-Identifier: Apache-2.0
//! What the connector last exchanged with one source, kept in a private
//! (0700/0600) atomic JSON file under the data dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CloudError;

const VERSION: u32 = 1;

/// An item of the source written into the vault.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Exported {
    /// The item rev the page carries.
    pub rev: String,
    pub slug: String,
    /// The page is a tombstone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// The vault refused this rev (screening): not retried until it
    /// changes, or until the page is rendered differently (`held_under`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// The `page::RENDER_VERSION` the refused page was rendered under.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub held_under: u32,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// A page of another instance mirrored into the source.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Imported {
    pub rev: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// The source or the screening refused this rev: not retried until it
    /// changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceState {
    pub version: u32,
    /// The source base URL this state belongs to.
    pub source: String,
    /// This side's instance (the id prefix of the source's own items).
    pub instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default)]
    pub exported: BTreeMap<String, Exported>,
    #[serde(default)]
    pub imported: BTreeMap<String, Imported>,
    /// Handoffs taken over as tasks (the agent side of the contract).
    #[serde(default, skip_serializing_if = "super::agents::AgentState::is_empty")]
    pub agents: super::agents::AgentState,
}

impl SourceState {
    pub fn new(source: &str, instance: &str) -> Self {
        Self {
            version: VERSION,
            source: source.to_owned(),
            instance: instance.to_owned(),
            cursor: None,
            exported: BTreeMap::new(),
            imported: BTreeMap::new(),
            agents: super::agents::AgentState::default(),
        }
    }

    /// The state file of `source` feeding the vault at `root`.
    pub fn path(data_dir: &Path, source: &str, root: &Path) -> PathBuf {
        let key = blake3::hash(format!("{source}\n{}", root.display()).as_bytes());
        data_dir
            .join("source")
            .join(format!("{}.json", &key.to_hex()[..16]))
    }

    /// Loads the state, or a fresh one when there is none. A state of
    /// another source or instance is refused rather than reused.
    pub fn load(path: &Path, source: &str, instance: &str) -> Result<Self, CloudError> {
        let loaded: Option<Self> =
            crate::state::load_or_quarantine(path, |s: &Self| s.version == VERSION)?;
        match loaded {
            None => Ok(Self::new(source, instance)),
            Some(s) if s.source == source && s.instance == instance => Ok(s),
            Some(s) => Err(CloudError::Config(format!(
                "{} belongs to source {} as instance {}, not {source} as {instance}",
                path.display(),
                s.source,
                s.instance
            ))),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), CloudError> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
        else {
            return Err(CloudError::Local(format!(
                "bad state path {}",
                path.display()
            )));
        };
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| CloudError::Local(format!("source state: {e}")))?;
        crate::state::write_private(dir, name, &bytes)
    }
}
