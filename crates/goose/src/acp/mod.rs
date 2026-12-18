mod common;
mod handoff;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use crate::conversation::TURN_CONTEXT_TAG;
#[cfg(feature = "acp-http")]
mod mcp_app_proxy;
mod provider;
mod response_builder;
pub mod server;
pub mod server_factory;
pub(crate) mod tool_call_notifier;
#[cfg(feature = "acp-http")]
pub mod transport;

pub use common::{map_permission_response, PermissionDecision};
pub use goose_acp_types::{custom_notifications, custom_requests};
pub use provider::{
    extension_configs_to_mcp_servers, list_agent_sessions, AcpProvider, AcpProviderConfig,
    ACP_CURRENT_MODEL,
};

/// User-visible activity from an ACP session, translated from `session/update`
/// notifications so host UIs can follow a session even when this provider is
/// not running its own prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpSessionActivity {
    UserMessage(String),
    AgentMessage(String),
    AgentThought(String),
    ToolCall {
        id: String,
        title: String,
        input: Option<serde_json::Value>,
    },
    ToolCallFinished {
        id: String,
        title: Option<String>,
        is_error: bool,
        output: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpLiveNotification {
    pub activity: AcpSessionActivity,
    /// True while this provider is running its own `session/prompt`; agent
    /// updates are already delivered through the prompt stream.
    pub prompt_in_flight: bool,
}

pub type AcpLiveListener = Arc<dyn Fn(AcpLiveNotification) + Send + Sync>;

static LIVE_LISTENER: LazyLock<RwLock<Option<AcpLiveListener>>> =
    LazyLock::new(|| RwLock::new(None));

/// Install a process-wide listener for live ACP session updates. Hosts that
/// display one session (such as the CLI) use this to follow broadcasts from a
/// shared session while idle.
pub fn set_live_update_listener(listener: Option<AcpLiveListener>) {
    if let Ok(mut guard) = LIVE_LISTENER.write() {
        *guard = listener;
    }
}

pub(crate) fn live_update_listener() -> Option<AcpLiveListener> {
    LIVE_LISTENER.read().ok().and_then(|guard| guard.clone())
}

/// A slash command advertised by an ACP agent in `session/update` →
/// `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpCommand {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
}

/// A session the ACP agent reports in `session/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: std::path::PathBuf,
    /// ISO 8601 timestamp of the session's last activity.
    pub updated_at: Option<String>,
}

static AVAILABLE_COMMANDS: LazyLock<RwLock<HashMap<String, Vec<AcpCommand>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// The slash commands last advertised by the ACP agent for `session_id`.
///
/// Commands are kept per agent session and never cleared: a session may be
/// shared by several providers (a model switch reloads the same agent session),
/// and the agent re-advertises its commands whenever they change.
pub fn available_commands(session_id: &str) -> Vec<AcpCommand> {
    AVAILABLE_COMMANDS
        .read()
        .ok()
        .and_then(|commands| commands.get(session_id).cloned())
        .unwrap_or_default()
}

pub fn set_available_commands(session_id: &str, commands: Vec<AcpCommand>) {
    if let Ok(mut map) = AVAILABLE_COMMANDS.write() {
        map.insert(session_id.to_owned(), commands);
    }
}

/// Removes goose's `<turn-context>` blocks from text that is about to be sent
/// to an ACP agent or shown as its prompt. `None` means the text was only a
/// turn-context block.
pub(crate) fn strip_turn_context_blocks(text: &str) -> Option<String> {
    let open = format!("<{TURN_CONTEXT_TAG}>");
    let close = format!("</{TURN_CONTEXT_TAG}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut removed = false;
    while let Some((before, after_open)) = rest.split_once(&open) {
        let Some((_, after_close)) = after_open.split_once(&close) else {
            break;
        };
        out.push_str(before);
        rest = after_close;
        removed = true;
    }
    out.push_str(rest);
    if !removed {
        return Some(text.to_string());
    }
    let cleaned = out.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// `data.reason` on a prompt error raised because the agent's account is out of credits.
/// Set by the ACP server, read by the provider to tell a spent account apart from a
/// prompt the agent could not accept.
pub(crate) const CREDITS_EXHAUSTED_REASON: &str = "credits_exhausted";
pub(crate) const TURN_FAILED_REASON: &str = "turn_failed";

pub(crate) fn configured_model_for_provider(
    config: &crate::config::Config,
    provider_name: &str,
) -> String {
    if config.get_goose_provider().ok().as_deref() == Some(provider_name) {
        config
            .get_goose_model()
            .unwrap_or_else(|_| ACP_CURRENT_MODEL.to_string())
    } else {
        ACP_CURRENT_MODEL.to_string()
    }
}

pub(crate) fn is_auth_required(error: &anyhow::Error) -> bool {
    error.chain().any(|source| {
        source
            .downcast_ref::<agent_client_protocol::Error>()
            .is_some_and(|error| {
                error.code == agent_client_protocol::schema::v1::ErrorCode::AuthRequired
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_turn_context_keeps_text_after_an_unclosed_tag() {
        assert_eq!(
            strip_turn_context_blocks("see the <turn-context> tag in goose"),
            Some("see the <turn-context> tag in goose".to_string())
        );
        assert_eq!(
            strip_turn_context_blocks("a <turn-context>x</turn-context>b <turn-context> c"),
            Some("a b <turn-context> c".to_string())
        );
        assert_eq!(
            strip_turn_context_blocks("<turn-context>only</turn-context>"),
            None
        );
    }

    #[test]
    fn configured_model_is_not_reused_for_another_provider() {
        let directory = tempfile::tempdir().unwrap();
        let config =
            crate::config::Config::new(directory.path().join("config.yaml"), "test").unwrap();
        config.set_goose_provider("openai").unwrap();
        config.set_goose_model("gpt-5").unwrap();

        assert_eq!(
            configured_model_for_provider(&config, "copilot-acp"),
            ACP_CURRENT_MODEL
        );
    }

    #[test]
    fn configured_model_is_used_for_the_active_provider() {
        let directory = tempfile::tempdir().unwrap();
        let config =
            crate::config::Config::new(directory.path().join("config.yaml"), "test").unwrap();
        config.set_goose_provider("pi-acp").unwrap();
        config.set_goose_model("anthropic/claude-sonnet-4").unwrap();

        assert_eq!(
            configured_model_for_provider(&config, "pi-acp"),
            "anthropic/claude-sonnet-4"
        );
    }

    #[test]
    fn identifies_typed_auth_required_errors() {
        let error = anyhow::Error::new(agent_client_protocol::Error::auth_required());

        assert!(is_auth_required(&error));
    }

    #[test]
    fn does_not_classify_other_acp_errors_as_authentication() {
        let error = anyhow::Error::new(agent_client_protocol::Error::internal_error());

        assert!(!is_auth_required(&error));
    }
}
