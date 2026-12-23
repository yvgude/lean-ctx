// SPDX-License-Identifier: Apache-2.0
//! Shared proxy-setup constants and helpers.

use std::path::Path;

pub(crate) const PROXY_ENV_START: &str = "# >>> lean-ctx proxy env >>>";
pub(crate) const PROXY_ENV_END: &str = "# <<< lean-ctx proxy env <<<";

use lean_ctx::core::proxy_endpoint::{
    DEFAULT_PROXY_PORT, default_port, proxy_timeout, uid_based_port,
};

/// Comment written in place of the `ANTHROPIC_BASE_URL` export when no Anthropic API
/// key is detectable. Anthropic does not permit third-party tools to route requests
/// through a Claude Pro/Max subscription login, so we must not route it through the
/// proxy.
pub(crate) const ANTHROPIC_OMITTED_NOTE: &str = "ANTHROPIC_BASE_URL omitted: a Claude Pro/Max subscription login stays on api.anthropic.com (set ANTHROPIC_API_KEY to route Claude through the proxy)";

/// Comment written in place of the `ANTHROPIC_BASE_URL` export when the shell
/// that runs setup already points Claude at a custom endpoint (#2280): the
/// proxy export would shadow it and send the gateway's key to
/// api.anthropic.com.
pub(crate) const ANTHROPIC_CUSTOM_NOTE: &str = "ANTHROPIC_BASE_URL omitted: your shell already points Claude at a custom endpoint (run `lean-ctx proxy enable --force` to route it through the proxy)";

/// The custom Anthropic endpoint this process's environment points Claude
/// at, normalized: a non-empty `ANTHROPIC_BASE_URL` that is not the lean-ctx
/// proxy itself (#2280). A gateway exported in a shell rc or `.zshenv` is as
/// much the user's as one in Claude Code's `settings.json`.
pub(crate) fn shell_anthropic_endpoint() -> Option<String> {
    std::env::var("ANTHROPIC_BASE_URL")
        .ok()
        .and_then(|v| lean_ctx::core::config::normalize_url_opt(&v))
        .filter(|url| !is_local_lean_ctx_url(url))
}

/// Comment written when Grok is not routable through the proxy (no session and no API key).
pub(crate) const GROK_OMITTED_NOTE: &str = "Grok proxy env omitted: run `grok login` (subscription) or set XAI_API_KEY to route Grok through lean-ctx";

/// Comment written when Command Code is not routable through the proxy (no session and no API key).
pub(crate) const COMMANDCODE_OMITTED_NOTE: &str =
    "Command Code omitted (no ~/.commandcode auth — run `cmd login` or set COMMAND_CODE_API_KEY)";

/// Comment written in place of the `OPENAI_BASE_URL` export when Codex is signed
/// in with a ChatGPT subscription (#1685).
///
/// `api.openai.com` accepts API keys only; a subscription OAuth token sent to its
/// `/v1` rail comes back as `401 … Missing scopes: api.responses.write`, which
/// reads like an organization-permission problem and is not one.
pub(crate) const OPENAI_OMITTED_NOTE: &str = "OPENAI_BASE_URL omitted: Codex is signed in with a ChatGPT subscription, whose token only authenticates against chatgpt.com (set OPENAI_API_KEY to route OpenAI through the proxy)";

/// True when `url` is the lean-ctx proxy itself: a loopback base URL on a port
/// lean-ctx owns. Callers use this to decide what lean-ctx may overwrite or
/// remove, so "any localhost URL" is not enough — another local gateway
/// (Omniroute, LiteLLM, a corporate relay) belongs to the user (#1972).
pub fn is_local_lean_ctx_url(url: &str) -> bool {
    is_owned_proxy_url(url, &owned_proxy_ports())
}

/// [`is_local_lean_ctx_url`], also owning `install_port` — the port an install
/// pass is wiring right now, which may differ from the configured one.
pub(crate) fn is_lean_ctx_url_on(url: &str, install_port: Option<u16>) -> bool {
    is_local_lean_ctx_url(url) || install_port.is_some_and(|port| is_owned_proxy_url(url, &[port]))
}

/// The ports a lean-ctx proxy listens on: the configured or UID-derived port,
/// plus the historical default that older installs wrote.
fn owned_proxy_ports() -> [u16; 3] {
    [default_port(), uid_based_port(), DEFAULT_PROXY_PORT]
}

/// [`is_local_lean_ctx_url`] with the owned ports passed in, so the rule is
/// testable without reading config or the environment.
pub(crate) fn is_owned_proxy_url(url: &str, ports: &[u16]) -> bool {
    loopback_port(url).is_some_and(|port| ports.contains(&port))
}

/// Port of a plain-HTTP loopback URL (`127.0.0.1`, `localhost`, `[::1]`),
/// path allowed; `None` for anything else.
fn loopback_port(url: &str) -> Option<u16> {
    let url = url.trim();
    let rest = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
        .iter()
        .find_map(|prefix| url.strip_prefix(prefix))?;
    let port = rest.split('/').next()?;
    port.parse().ok()
}

pub(crate) fn is_proxy_reachable(port: u16) -> bool {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    TcpStream::connect_timeout(&addr, proxy_timeout()).is_ok()
}

/// Tells the user, also in quiet mode, that an agent config was left as it is.
pub(crate) fn report_not_updated(agent: &str, path: &Path, why: &str) {
    eprintln!(
        "  \x1b[31m✗\x1b[0m {agent}: {} not updated: {why}. The file was left unchanged; \
         fix it and run the same command again.",
        path.display()
    );
}

/// An agent config as text, `""` when it is missing. `None` (reported) when it
/// exists but cannot be read: treating it as empty replaced the user's file.
pub(crate) fn read_agent_config(agent: &str, path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(e) => {
            report_not_updated(agent, path, &format!("cannot read it ({e})"));
            None
        }
    }
}

/// [`read_agent_config`] for a JSON(C) settings file: always an object, `{}`
/// when missing or blank, `None` (reported) for anything else.
pub(crate) fn read_agent_json(agent: &str, path: &Path) -> Option<serde_json::Value> {
    let content = read_agent_config(agent, path)?;
    if content.trim().is_empty() {
        return Some(serde_json::json!({}));
    }
    let why = match lean_ctx::core::jsonc::parse_jsonc(&content) {
        Ok(doc) if doc.is_object() => return Some(doc),
        Ok(_) => "the top level is not a JSON object".to_string(),
        Err(e) => format!("not valid JSON ({e})"),
    };
    report_not_updated(agent, path, &why);
    None
}

/// Writes an agent config, made from the text `base` that the caller read (`""`
/// when it is missing), atomically with a backup. `false` (reported) when the
/// file no longer holds `base` or the write failed; print success only on `true`.
pub(crate) fn write_agent_config(agent: &str, path: &Path, base: &str, content: &str) -> bool {
    let base = (!base.is_empty() || path.exists()).then_some(base);
    match lean_ctx::config_io::write_edited(path, base, content) {
        Ok(()) => true,
        Err(e) => {
            report_not_updated(agent, path, &e);
            false
        }
    }
}

/// [`write_agent_config`] for a JSON document; `before` is what
/// [`read_agent_json`] returned.
pub(crate) fn write_agent_json(
    agent: &str,
    path: &Path,
    before: &serde_json::Value,
    doc: &serde_json::Value,
) -> bool {
    let Some(current) = read_agent_config(agent, path) else {
        return false;
    };
    let unchanged = if current.trim().is_empty() {
        *before == serde_json::json!({})
    } else {
        lean_ctx::core::jsonc::parse_jsonc(&current).ok().as_ref() == Some(before)
    };
    if !unchanged {
        report_not_updated(agent, path, "another program changed it meanwhile");
        return false;
    }
    match serde_json::to_string_pretty(doc) {
        Ok(content) => write_agent_config(agent, path, &current, &(content + "\n")),
        Err(e) => {
            report_not_updated(agent, path, &e.to_string());
            false
        }
    }
}

/// [`write_agent_config`] for TOML edited as text. Refuses a result that does
/// not parse: the user's file was already broken. The result is checked, not
/// the original, so removing a duplicate lean-ctx table still heals a config.
pub(crate) fn write_agent_toml(agent: &str, path: &Path, base: &str, content: &str) -> bool {
    if let Err(e) = content.parse::<toml_edit::DocumentMut>() {
        report_not_updated(agent, path, &format!("not valid TOML ({})", e.message()));
        return false;
    }
    write_agent_config(agent, path, base, content)
}
