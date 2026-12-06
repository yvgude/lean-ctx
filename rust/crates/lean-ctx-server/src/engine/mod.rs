// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{Context, Result, anyhow};
use rmcp::{
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResult, ClientJsonRpcMessage,
        ClientRequest, JsonRpcRequest, NumberOrString, ServerJsonRpcMessage, ServerResult,
    },
    service::RoleServer,
    service::serve_directly,
    transport::OneshotTransport,
};
use serde_json::{Map, Value};

use crate::tools::LeanCtxServer;

pub struct ContextEngine {
    server: LeanCtxServer,
    next_id: AtomicI64,
}

impl ContextEngine {
    pub fn new() -> Self {
        Self {
            server: LeanCtxServer::new(),
            next_id: AtomicI64::new(1),
        }
    }

    pub fn with_project_root(project_root: impl Into<PathBuf>) -> Self {
        let root = project_root.into().to_string_lossy().to_string();
        Self {
            server: LeanCtxServer::new_with_project_root(Some(&root)),
            next_id: AtomicI64::new(1),
        }
    }

    pub fn from_server(server: LeanCtxServer) -> Self {
        Self {
            server,
            next_id: AtomicI64::new(1),
        }
    }

    pub fn server(&self) -> &LeanCtxServer {
        &self.server
    }

    pub fn manifest(&self) -> Value {
        lean_ctx::core::mcp_manifest::manifest_value()
    }

    pub async fn call_tool_value(&self, name: &str, arguments: Option<Value>) -> Result<Value> {
        let result = self.call_tool_result(name, arguments).await?;
        serde_json::to_value(result).map_err(|e| anyhow!("serialize CallToolResult: {e}"))
    }

    /// [`Self::call_tool_value`] under a caller's session rights (process-v1
    /// §9): the shared daemon runs a forwarded call with the rights of the
    /// session that sent it, not with its own. `terminal` marks a call the CLI
    /// forwarded, whose result no model turn receives (#2303).
    pub async fn call_tool_value_with_rights(
        &self,
        name: &str,
        arguments: Option<Value>,
        rights: lean_ctx::core::session_rights::State,
        terminal: bool,
    ) -> Result<Value> {
        let result = self
            .call_tool_bound(name, arguments, Some(rights), terminal)
            .await?;
        serde_json::to_value(result).map_err(|e| anyhow!("serialize CallToolResult: {e}"))
    }

    pub async fn call_tool_result(
        &self,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<CallToolResult> {
        self.call_tool_bound(name, arguments, None, false).await
    }

    async fn call_tool_bound(
        &self,
        name: &str,
        arguments: Option<Value>,
        rights: Option<lean_ctx::core::session_rights::State>,
        terminal: bool,
    ) -> Result<CallToolResult> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_id = NumberOrString::Number(id);

        let args_obj: Map<String, Value> = match arguments {
            None => Map::new(),
            Some(Value::Object(m)) => m,
            Some(other) => {
                return Err(anyhow!(
                    "tool arguments must be a JSON object (got {other})"
                ));
            }
        };

        let params = CallToolRequestParams::new(name.to_string()).with_arguments(args_obj);
        let mut call: CallToolRequest = CallToolRequest::new(params);
        if let Some(rights) = rights {
            // In-process only: extensions never travel over the wire.
            call.extensions
                .insert(lean_ctx::core::session_rights::RequestRights(rights));
        }
        if terminal {
            call.extensions
                .insert(crate::server::tool_trait::TerminalCall);
        }
        let client_req = ClientRequest::CallToolRequest(call);
        let msg = ClientJsonRpcMessage::Request(JsonRpcRequest::new(req_id, client_req));

        let (transport, mut rx) = OneshotTransport::<RoleServer>::new(msg);
        let service = serve_directly(self.server.clone(), transport, None);
        tokio::spawn(async move {
            let _ = service.waiting().await;
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(2);
        loop {
            let server_msg = match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => return Err(anyhow!("no response from tool call")),
                Err(_) => return Err(anyhow!("tool call timed out after 120s")),
            };

            match server_msg {
                ServerJsonRpcMessage::Notification(_) => {}
                ServerJsonRpcMessage::Response(r) => {
                    return match r.result {
                        ServerResult::CallToolResult(result) => Ok(result),
                        other => Err(anyhow!("unexpected server result: {other:?}")),
                    };
                }
                ServerJsonRpcMessage::Error(e) => {
                    return Err(anyhow!("{e:?}")).context("tool call error");
                }
                ServerJsonRpcMessage::Request(_) => {
                    return Err(anyhow!("unexpected request"));
                }
            }
        }
    }

    pub async fn call_tool_text(&self, name: &str, arguments: Option<Value>) -> Result<String> {
        let result = self.call_tool_result(name, arguments).await?;
        let mut out = String::new();
        for c in result.content {
            if let Some(t) = c.as_text() {
                out.push_str(&t.text);
            }
        }
        if out.is_empty()
            && let Some(v) = result.structured_content
        {
            out = v.to_string();
        }
        Ok(out)
    }
}

impl Default for ContextEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Stable Rust-native boundary over the existing Local operators.
pub mod operators;

#[cfg(test)]
mod canary_sweep_tests;
#[cfg(test)]
mod transport_tests;
