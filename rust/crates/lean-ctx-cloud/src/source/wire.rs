// SPDX-License-Identifier: Apache-2.0
//! Wire types of the source contract v1 (`/api/source/v1`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `GET /items?since=` answer: a delta, or the whole visible set when
/// `full` is set (unknown or missing cursor).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ItemsPage {
    pub cursor: String,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub items: Vec<ItemRef>,
}

/// One entry of `/items`: what changed, without content.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ItemRef {
    pub id: String,
    #[serde(default)]
    pub rev: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub deleted: bool,
}

/// `GET /items/{id}`: one item with content; `meta` is the source's
/// free-form metadata (frontmatter).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Item {
    pub id: String,
    pub rev: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

/// One mirror for `POST /mirrors/batch` (`PUT /mirrors/{id}` body plus id).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mirror {
    pub id: String,
    pub origin: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rev: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub meta: Map<String, Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

impl Mirror {
    /// A delete needs only the origin.
    pub fn delete(id: &str, origin: &str) -> Self {
        Self {
            id: id.to_owned(),
            origin: origin.to_owned(),
            rev: String::new(),
            kind: String::new(),
            title: String::new(),
            body: String::new(),
            meta: Map::new(),
            deleted: true,
        }
    }
}

/// `GET /mirrors` entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MirrorRef {
    pub id: String,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub rev: String,
}

/// Per-entry outcome of a mirror write.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MirrorResult {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BatchAnswer {
    #[serde(default)]
    pub results: Vec<MirrorResult>,
}
