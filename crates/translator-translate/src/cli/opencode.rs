//! OpenCode CLI ACP client (`opencode acp`).

use std::{fs, path::Path, time::Duration};

use agent_client_protocol::v1::schema::NewSessionResponse;
use tokio_util::sync::CancellationToken;
use translator_core::ApiConfig;

use crate::{
    TranslateError,
    cli::{
        acp::{AcpConnectOptions, AcpSession, models_after_connect},
        make_isolated_cwd,
    },
};

const AUTH_HINT: &str = "OpenCode CLI is not authenticated. Run `opencode auth login`.";

/// Isolated config stays `ask` so tools stay advertised and ACP can reject.
/// Skill and execute are denied: that drops `<available_skills>` and the Code Mode catalog.
/// Title agent is disabled to skip `small_model`. Build prompt is `TRANSLATE.md`, not `AGENTS.md`.
/// `plugin` is the V1 key (OpenCode 2 maps it to `plugins`); `"-opencode.tools"` unloads that builtin.
const OPENCODE_JSON: &str = r#"{"tools":{"skill":false,"execute":false},"permission":{"*":"ask"},"plugin":["-opencode.tools"],"agent":{"build":{"prompt":"{file:./TRANSLATE.md}","permission":{"*":"ask","skill":"deny","execute":"deny"}},"plan":{"permission":{"*":"ask","skill":"deny","execute":"deny"}},"explore":{"permission":{"*":"ask","skill":"deny","execute":"deny"}},"general":{"permission":{"*":"ask","skill":"deny","execute":"deny"}},"title":{"disable":true}},"experimental":{"continue_loop_on_deny":true}}"#;

pub async fn connect(
    program: &Path,
    api: &ApiConfig,
    cwd: &Path,
    system: &str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<(AcpSession, NewSessionResponse), TranslateError> {
    fs::write(cwd.join("TRANSLATE.md"), system).map_err(|e| TranslateError::CliProtocol(format!("write isolated TRANSLATE.md: {e}")))?;
    fs::write(cwd.join("opencode.json"), OPENCODE_JSON)
        .map_err(|e| TranslateError::CliProtocol(format!("write isolated opencode.json: {e}")))?;
    let args = ["acp".into()];
    let extra_env = [("OPENCODE_DISABLE_CLAUDE_CODE", "1"), ("OPENCODE_PURE", "1")];
    let (mut session, created) = AcpSession::connect(
        program,
        AcpConnectOptions {
            args: &args,
            cwd,
            extra_env: &extra_env,
            meta: None,
            auth_hint: AUTH_HINT,
            fail_on_tool: false,
            prepend_system: None,
            cli_session_delete: Some((program.to_path_buf(), cwd.to_path_buf())),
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
        // Dropping the session would kill it and run the delete on this async worker.
        session.close().await;
        return Err(e);
    }

    Ok((session, created))
}

pub async fn list_models(program: &Path, cancel: &CancellationToken, timeout: Duration) -> Result<Vec<String>, TranslateError> {
    let cwd = make_isolated_cwd()?;
    let (session, created) = connect(program, &ApiConfig::default(), cwd.path(), "You are a translation engine.", cancel, timeout).await?;
    models_after_connect(session, created).await
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn isolated_config_is_json() {
        let v: Value = serde_json::from_str(OPENCODE_JSON).unwrap();
        assert_eq!(v["tools"]["skill"], false);
        assert_eq!(v["tools"]["execute"], false);
        assert_eq!(v["permission"]["*"], "ask");
        assert_eq!(v["plugin"], serde_json::json!(["-opencode.tools"]));
        assert_eq!(v["agent"]["build"]["prompt"], "{file:./TRANSLATE.md}");
        assert_eq!(v["agent"]["title"]["disable"], true);
        for name in ["build", "plan", "explore", "general"] {
            assert_eq!(v["agent"][name]["permission"]["*"], "ask");
            assert_eq!(v["agent"][name]["permission"]["skill"], "deny");
            assert_eq!(v["agent"][name]["permission"]["execute"], "deny");
        }
        assert_eq!(v["experimental"]["continue_loop_on_deny"], true);
    }
}
