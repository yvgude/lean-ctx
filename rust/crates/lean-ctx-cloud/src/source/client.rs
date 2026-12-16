// SPDX-License-Identifier: Apache-2.0
//! HTTP client of the source contract v1. The key is sent only as a
//! Bearer header to the configured origin (no redirects followed) and is
//! never part of an error, a log line or `Debug`.

use std::io::{BufRead as _, BufReader};
use std::time::Duration;

use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

use super::cycle::{SourceApi, SourceError};
use super::wire::{BatchAnswer, Item, ItemsPage, Mirror, MirrorRef, MirrorResult};

/// Entries per `POST /mirrors/batch` (the contract's limit).
pub const BATCH_MAX: usize = 500;
const MAX_BODY: u64 = 64 * 1024 * 1024;
const PREFIX: &str = "/api/source/v1";

pub struct SourceClient {
    base: String,
    key: Zeroizing<String>,
    agent: ureq::Agent,
}

impl std::fmt::Debug for SourceClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// `https://…`, or `http://` only for a loopback host; no path, query or
/// credentials. Returns the origin without a trailing slash.
pub fn normalize_base(raw: &str) -> Result<String, SourceError> {
    let bad = |why: &str| SourceError::Config(format!("source URL {why}"));
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| bad("needs a scheme"))?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return Err(bad(
            "must be an origin (scheme://host[:port]) without path or credentials",
        ));
    }
    let host = rest
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(rest, |(h, _)| h);
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    match scheme {
        "https" => Ok(trimmed.to_owned()),
        "http" if loopback => Ok(trimmed.to_owned()),
        _ => Err(bad("must use https (http only for localhost)")),
    }
}

/// Percent-encodes one path segment.
pub fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn transport(e: &ureq::Error) -> SourceError {
    let why = match e {
        ureq::Error::Timeout(_) => "timeout".to_owned(),
        ureq::Error::HostNotFound => "host not found".to_owned(),
        ureq::Error::ConnectionFailed => "connection failed".to_owned(),
        ureq::Error::Io(e) => format!("i/o: {}", e.kind()),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "tls".to_owned(),
        _ => "request failed".to_owned(),
    };
    SourceError::Offline(why)
}

/// The contract's error code of a failed answer, never its free text.
fn error_code(bytes: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
    let code = value
        .get("code")
        .or_else(|| value.get("error").and_then(|e| e.get("code")))
        .or_else(|| value.get("error"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(64)
        .collect()
}

impl SourceClient {
    pub fn new(base: &str, key: Zeroizing<String>) -> Result<Self, SourceError> {
        let base = normalize_base(base)?;
        if key.trim().is_empty() || key.contains(['\r', '\n']) {
            return Err(SourceError::Config(
                "source key is empty or malformed".into(),
            ));
        }
        let agent: ureq::Agent = ureq::config::Config::builder()
            .tls_config(lean_ctx::core::http_client::platform_tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        Ok(Self { base, key, agent })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}{PREFIX}{path}", self.base)
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.key.as_str())
    }

    /// Status and body of one request.
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>), SourceError> {
        let url = self.url(path);
        let auth = self.bearer();
        let result = match (method, body) {
            ("GET", _) => self
                .agent
                .get(&url)
                .header("Authorization", &auth)
                .header("Accept", "application/json")
                .call(),
            (_, body) => {
                let request = if method == "PUT" {
                    self.agent.put(&url)
                } else {
                    self.agent.post(&url)
                };
                request
                    .header("Authorization", &auth)
                    .header("Content-Type", "application/json")
                    .send(body.unwrap_or(b"{}"))
            }
        };
        let response = result.map_err(|e| transport(&e))?;
        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .into_with_config()
            .limit(MAX_BODY)
            .read_to_vec()
            .map_err(|e| SourceError::Protocol(format!("response body: {e}")))?;
        Ok((status, bytes))
    }

    pub(super) fn json<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<Option<T>, SourceError> {
        let (status, bytes) = self.request(method, path, body)?;
        match status {
            200..=299 => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| SourceError::Protocol(format!("{path}: {e}"))),
            404 => Ok(None),
            _ => Err(SourceError::Status {
                status,
                code: error_code(&bytes),
            }),
        }
    }

    /// Follows `GET /events` until the stream ends or fails, calling
    /// `changed` for every `changed` event (one right after connect).
    pub fn follow_events(&self, mut changed: impl FnMut()) -> Result<(), SourceError> {
        let agent: ureq::Agent = ureq::config::Config::builder()
            .tls_config(lean_ctx::core::http_client::platform_tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .build()
            .into();
        let response = agent
            .get(&self.url("/events"))
            .header("Authorization", &self.bearer())
            .header("Accept", "text/event-stream")
            .call()
            .map_err(|e| transport(&e))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(SourceError::Status {
                status,
                code: String::new(),
            });
        }
        let reader = BufReader::new(response.into_body().into_reader());
        let mut event = String::new();
        for line in reader.lines() {
            let line = line.map_err(|e| SourceError::Offline(format!("events: {}", e.kind())))?;
            if line.is_empty() {
                if event == "changed" {
                    changed();
                }
                event.clear();
            } else if let Some(name) = line.strip_prefix("event:") {
                name.trim().clone_into(&mut event);
            }
        }
        Err(SourceError::Offline("events stream ended".into()))
    }
}

impl SourceApi for SourceClient {
    fn items(&self, since: Option<&str>) -> Result<ItemsPage, SourceError> {
        let path = match since {
            Some(c) => format!("/items?since={}", encode_segment(c)),
            None => "/items".to_owned(),
        };
        self.json("GET", &path, None)?
            .ok_or_else(|| SourceError::Protocol("/items: 404".into()))
    }

    fn item(&self, id: &str) -> Result<Option<Item>, SourceError> {
        self.json("GET", &format!("/items/{}", encode_segment(id)), None)
    }

    fn mirrors(&self) -> Result<Vec<MirrorRef>, SourceError> {
        Ok(self.json("GET", "/mirrors", None)?.unwrap_or_default())
    }

    fn put_mirrors(&self, batch: &[Mirror]) -> Result<Vec<MirrorResult>, SourceError> {
        let body = serde_json::to_vec(&serde_json::json!({ "mirrors": batch }))
            .map_err(|e| SourceError::Protocol(format!("mirrors: {e}")))?;
        let answer: BatchAnswer = self
            .json("POST", "/mirrors/batch", Some(&body))?
            .ok_or_else(|| SourceError::Protocol("/mirrors/batch: 404".into()))?;
        Ok(answer.results)
    }

    fn put_mirror(&self, mirror: &Mirror) -> Result<MirrorResult, SourceError> {
        let body = serde_json::to_vec(mirror)
            .map_err(|e| SourceError::Protocol(format!("mirror: {e}")))?;
        self.json(
            "PUT",
            &format!("/mirrors/{}", encode_segment(&mirror.id)),
            Some(&body),
        )?
        .ok_or_else(|| SourceError::Status {
            status: 404,
            code: String::new(),
        })
    }
}
