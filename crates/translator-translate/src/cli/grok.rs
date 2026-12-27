//! Grok Build ACP client (`grok agent stdio`).

use std::{path::Path, time::Duration};

use agent_client_protocol::v1::schema::{Meta, NewSessionResponse};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use translator_core::ApiConfig;

use crate::{
    TranslateError,
    cli::{
        acp::{AcpConnectOptions, AcpSession, models_after_connect},
        make_isolated_cwd,
    },
};

const AUTH_HINT: &str = "Grok CLI is not authenticated. Run `grok login` or set XAI_API_KEY.";

pub fn spawn_args(model: &str, reasoning_effort: Option<&str>, system: &str) -> Vec<String> {
    // Global flags first: `grok [flags] agent stdio`. Flags after `agent` are rejected.
    let mut args = vec![
        "--no-subagents".into(),
        "--no-memory".into(),
        "--no-plan".into(),
        "--disable-web-search".into(),
        "--no-auto-update".into(),
        "--disallowed-tools".into(),
        "run_terminal_cmd,search_replace,web_search,web_fetch,read_file,grep,list_dir,Agent".into(),
        "--sandbox".into(),
        "read-only".into(),
        "--system-prompt-override".into(),
        system.to_string(),
    ];
    if !model.trim().is_empty() {
        args.push("--model".into());
        args.push(model.trim().into());
    }
    if let Some(effort) = reasoning_effort.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--effort".into());
        args.push(effort.into());
    }
    args.push("agent".into());
    args.push("stdio".into());
    args
}

pub async fn connect(
    program: &Path,
    api: &ApiConfig,
    cwd: &Path,
    system: &str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<(AcpSession, NewSessionResponse), TranslateError> {
    let mut meta = Meta::new();
    meta.insert("systemPromptOverride".into(), json!(system));
    meta.insert("yoloMode".into(), json!(false));

    let args = spawn_args(&api.model, api.reasoning_effort.as_deref(), system);
    let (mut session, created) = AcpSession::connect(
        program,
        AcpConnectOptions {
            args: &args,
            cwd,
            extra_env: &[],
            meta: Some(meta),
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
        .apply_session_options(opts, None, None, api.service_tier.as_deref(), cancel, timeout)
        .await
    {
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
    use super::*;

    #[test]
    fn spawn_args_are_global_then_agent_stdio() {
        let args = spawn_args(" grok-4.5 ", Some(" low "), "You are a translation engine.");
        let agent = args.iter().position(|a| a == "agent").expect("agent");
        assert_eq!(args.get(agent + 1).map(String::as_str), Some("stdio"));
        assert!(args[..agent].windows(2).any(|w| w[0] == "--model" && w[1] == "grok-4.5"));
        assert!(args[..agent].windows(2).any(|w| w[0] == "--effort" && w[1] == "low"));
        assert!(
            args[..agent]
                .windows(2)
                .any(|w| w[0] == "--system-prompt-override" && w[1] == "You are a translation engine.")
        );
        assert!(args[agent + 1..].iter().all(|a| !a.starts_with("--")));
        assert!(args.contains(&"--disallowed-tools".into()));
        assert!(args.iter().all(|a| !a.contains("always-approve") && !a.contains("yolo")));

        let empty = spawn_args("  ", Some("  "), "sys");
        assert!(empty.windows(2).all(|w| w[0] != "--model" && w[0] != "--effort"));
    }
}
