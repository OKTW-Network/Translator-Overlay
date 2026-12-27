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
/// Used by the model picker when `session/new` advertises no models.
const FALLBACK_MODELS: [&str; 4] = ["sonnet", "haiku", "opus", "fable"];

fn session_meta(system: &str) -> Meta {
    let mut meta = Meta::new();
    meta.insert("systemPrompt".into(), json!(system));
    meta.insert(
        "claudeCode".into(),
        json!({
            "options": {
                "systemPrompt": system,
                "tools": [],
                "settingSources": [],
                "persistSession": false,
                "permissionMode": "dontAsk",
                "allowDangerouslySkipPermissions": false
            }
        }),
    );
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
    let (mut session, created) = AcpSession::connect(
        program,
        AcpConnectOptions {
            args: &[],
            cwd,
            extra_env: &extra_env,
            meta: Some(session_meta(system)),
            auth_hint: AUTH_HINT,
            fail_on_tool: true,
            prepend_system: None,
            cli_session_delete: None,
            cancel,
            idle_timeout: timeout,
        },
    )
    .await?;

    let opts = created.config_options.as_deref().unwrap_or(&[]);
    if let Err(e) = session
        .apply_session_options(
            opts,
            Some(&api.model),
            api.reasoning_effort.as_deref(),
            api.service_tier.as_deref(),
            cancel,
            timeout,
        )
        .await
    {
        session.close().await;
        return Err(e);
    }
    Ok((session, created))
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
        let meta = session_meta("translate only");
        assert_eq!(meta["systemPrompt"], "translate only");
        let opts = &meta["claudeCode"]["options"];
        assert_eq!(opts["systemPrompt"], "translate only");
        assert_eq!(opts["tools"], json!([]));
        assert_eq!(opts["settingSources"], json!([]));
        assert_eq!(opts["persistSession"], false);
        assert_eq!(opts["permissionMode"], "dontAsk");
        assert_eq!(opts["allowDangerouslySkipPermissions"], false);
    }
}
