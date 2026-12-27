//! Claude Code ACP adapter client (`claude-agent-acp`).
//!
//! Uses the user's installed `claude-agent-acp` (`@agentclientprotocol/claude-agent-acp`) and
//! existing Claude Code login. Isolation settings and system prompt travel over ACP `_meta`
//! so Windows `.cmd` shims never receive multi-line CLI arguments.

use std::{path::Path, time::Duration};

use agent_client_protocol::v1::schema::{Meta, NewSessionResponse};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use translator_core::ApiConfig;

use crate::{
    TranslateError,
    cli::{
        acp::{AcpConnectOptions, AcpSession, models_from_session_new},
        make_isolated_cwd,
    },
};

const AUTH_HINT: &str =
    "Claude Code ACP (`claude-agent-acp`) is not logged in. Run `claude auth login` and install `@agentclientprotocol/claude-agent-acp`.";
const STARTUP_HINT: &str = "Claude now requires the `claude-agent-acp` adapter path, not `claude.exe`";
/// Used by the model picker when `session/new` advertises no models.
const FALLBACK_MODELS: [&str; 4] = ["sonnet", "haiku", "opus", "fable"];

fn disables_thinking(effort: Option<&str>) -> bool {
    effort
        .map(str::trim)
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "none" | "minimal" | "off"))
}

fn session_meta(system: &str, disable_thinking: bool) -> Meta {
    let mut options = json!({
        "systemPrompt": system,
        "tools": [],
        "settingSources": [],
        "persistSession": false,
    });
    if disable_thinking && let Some(obj) = options.as_object_mut() {
        obj.insert("thinking".into(), json!({ "type": "disabled" }));
    }
    let mut meta = Meta::new();
    meta.insert("systemPrompt".into(), json!(system));
    meta.insert("claudeCode".into(), json!({ "options": options }));
    meta
}

pub async fn connect(
    program: &Path,
    api: &ApiConfig,
    cwd: &Path,
    system: &str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<(AcpSession, NewSessionResponse), TranslateError> {
    let extra_env = [("DISABLE_AUTOUPDATER", "1")];
    let disable_thinking = disables_thinking(api.reasoning_effort.as_deref());
    let reasoning_effort = if disable_thinking { None } else { api.reasoning_effort.as_deref() };
    AcpSession::connect(program, AcpConnectOptions {
        args: &[],
        cwd,
        extra_env: &extra_env,
        meta: Some(session_meta(system, disable_thinking)),
        auth_hint: AUTH_HINT,
        startup_hint: Some(STARTUP_HINT),
        required_mode: None,
        model: Some(&api.model),
        reasoning_effort,
        service_tier: api.service_tier.as_deref(),
        fail_on_tool: true,
        prepend_system: None,
        cli_session_delete: None,
        cancel,
        idle_timeout: timeout,
    })
    .await
}

pub async fn list_models(program: &Path, cancel: &CancellationToken, timeout: Duration) -> Result<Vec<String>, TranslateError> {
    let cwd = make_isolated_cwd()?;
    let (mut session, created) =
        connect(program, &ApiConfig::default(), cwd.path(), "You are a translation engine.", cancel, timeout).await?;
    let ids = models_from_session_new(&created);
    session.close().await;
    Ok(if ids.is_empty() {
        FALLBACK_MODELS.iter().map(|s| (*s).to_string()).collect()
    } else {
        ids
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_meta_locks_down_tools_settings_and_persistence() {
        let meta = session_meta("translate only", false);
        assert_eq!(meta["systemPrompt"], "translate only");
        let opts = &meta["claudeCode"]["options"];
        assert_eq!(opts["systemPrompt"], "translate only");
        assert_eq!(opts["tools"], json!([]));
        assert_eq!(opts["settingSources"], json!([]));
        assert_eq!(opts["persistSession"], false);
        assert!(opts.get("permissionMode").is_none());
        assert!(opts.get("allowDangerouslySkipPermissions").is_none());
        assert!(opts.get("thinking").is_none());

        assert!(disables_thinking(Some("none")));
        assert!(disables_thinking(Some(" Minimal ")));
        assert!(disables_thinking(Some("OFF")));
        assert!(!disables_thinking(Some("low")));
        assert!(!disables_thinking(None));

        let no_think = session_meta("translate only", true);
        assert_eq!(no_think["claudeCode"]["options"]["thinking"], json!({ "type": "disabled" }));
    }

    #[tokio::test]
    #[ignore = "requires installed claude-agent-acp and Claude login"]
    async fn live_claude_acp_smoke() {
        let program =
            translator_core::resolve_cli_binary(translator_core::ModelProvider::ClaudeCli, "").expect("claude-agent-acp installed");
        let cwd = make_isolated_cwd().unwrap();
        let cancel = CancellationToken::new();
        let (mut session, _) =
            connect(&program, &ApiConfig::default(), cwd.path(), "Reply with OK only.", &cancel, Duration::from_secs(30))
                .await
                .unwrap();
        let reply = session
            .prompt("ping", &cancel, Duration::from_secs(30), &mut |_| {}, &mut |_| {})
            .await
            .unwrap();
        session.close().await;
        assert!(!reply.trim().is_empty());
    }
}
