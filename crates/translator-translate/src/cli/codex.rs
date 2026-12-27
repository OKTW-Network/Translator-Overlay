//! Codex ACP adapter client (`codex-acp`).
//!
//! Uses the user's installed `codex-acp` (`@agentclientprotocol/codex-acp`) and native Codex login.
//! Isolation settings and instructions are passed via the single-line JSON `CODEX_CONFIG` env var
//! so Windows `.cmd` shims never receive multi-line CLI arguments.

use std::{path::Path, time::Duration};

use agent_client_protocol::v1::schema::NewSessionResponse;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use translator_core::ApiConfig;

use crate::{
    TranslateError,
    cli::{
        acp::{AcpConnectOptions, AcpSession, models_after_connect},
        make_isolated_cwd,
    },
};

const AUTH_HINT: &str =
    "Codex ACP (`codex-acp`) is not authenticated. Install `@agentclientprotocol/codex-acp` and sign in via Codex CLI.";

const ISOLATION_CONFIG: &[(&str, &str)] = &[
    ("project_doc_max_bytes", "0"),
    ("skills.include_instructions", "false"),
    ("skills.bundled.enabled", "false"),
    ("features.skip_host_skill_discovery", "true"),
    ("features.skill_search", "false"),
    ("features.skill_mcp_dependency_install", "false"),
    ("features.hooks", "false"),
    ("features.plugins", "false"),
    ("features.remote_plugin", "false"),
    ("features.apps", "false"),
    ("features.memories", "false"),
    ("features.memory_tool", "false"),
    ("memories.use_memories", "false"),
    ("memories.generate_memories", "false"),
    ("features.shell_tool", "false"),
    ("features.shell_snapshot", "false"),
    ("features.unified_exec", "false"),
    ("features.browser_use", "false"),
    ("features.computer_use", "false"),
    ("features.in_app_browser", "false"),
    ("features.code_mode", "false"),
    ("features.js_repl", "false"),
    ("features.image_generation", "false"),
    ("features.multi_agent", "false"),
    ("features.request_permissions_tool", "false"),
    ("features.standalone_web_search", "false"),
    ("features.tool_suggest", "false"),
    ("features.view_image", "false"),
    ("features.workspace_dependencies", "false"),
    ("features.sleep_tool", "false"),
    ("features.goals", "false"),
    ("tools.update_plan.enabled", "false"),
    ("tools.experimental_request_user_input.enabled", "false"),
    ("web_search", "\"disabled\""),
    ("include_apps_instructions", "false"),
    ("include_collaboration_mode_instructions", "false"),
    ("notify", "[]"),
];

fn insert_dotted_key(root: &mut Map<String, Value>, dotted: &str, value: Value) {
    let mut parts = dotted.split('.');
    let Some(first) = parts.next() else {
        return;
    };
    let mut current = root;
    let mut key = first;
    for next in parts {
        let entry = current.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Some(map) = entry.as_object_mut() else {
            return;
        };
        current = map;
        key = next;
    }
    current.insert(key.to_string(), value);
}

pub fn codex_config_json(system: &str, service_tier: Option<&str>) -> String {
    let mut map = Map::new();
    for (key, raw_value) in ISOLATION_CONFIG {
        let value: Value = serde_json::from_str(raw_value).expect("constant isolation value");
        insert_dotted_key(&mut map, key, value);
    }
    map.insert("approval_policy".into(), Value::from("never"));
    map.insert("sandbox_mode".into(), Value::from("read-only"));
    map.insert("ephemeral".into(), Value::from(true));
    map.insert("personality".into(), Value::from("none"));
    map.insert("base_instructions".into(), Value::from(system));
    map.insert("developer_instructions".into(), Value::from(""));
    if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert("service_tier".into(), Value::from(tier));
    }
    serde_json::to_string(&Value::Object(map)).expect("codex config json")
}

pub async fn connect(
    program: &Path,
    api: &ApiConfig,
    cwd: &Path,
    system: &str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<(AcpSession, NewSessionResponse), TranslateError> {
    let codex_config = codex_config_json(system, api.service_tier.as_deref());
    let extra_env = [("CODEX_CONFIG", codex_config.as_str())];
    let (mut session, created) = AcpSession::connect(
        program,
        AcpConnectOptions {
            args: &[],
            cwd,
            extra_env: &extra_env,
            meta: None,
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
    let (session, created) = connect(program, &ApiConfig::default(), cwd.path(), "You are a translation engine.", cancel, timeout).await?;
    models_after_connect(session, created).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_config_json_is_single_line_isolated_and_respects_service_tier() {
        let std_json = codex_config_json("line1\nline2", None);
        assert!(!std_json.contains('\n') && !std_json.contains('\r'));
        let v: Value = serde_json::from_str(&std_json).unwrap();
        assert_eq!(v["project_doc_max_bytes"], 0);
        assert_eq!(v["features"]["hooks"], false);
        assert_eq!(v["features"]["shell_tool"], false);
        assert_eq!(v["skills"]["include_instructions"], false);
        assert_eq!(v["skills"]["bundled"]["enabled"], false);
        assert_eq!(v["approval_policy"], "never");
        assert_eq!(v["sandbox_mode"], "read-only");
        assert_eq!(v["ephemeral"], true);
        assert_eq!(v["personality"], "none");
        assert_eq!(v["base_instructions"], "line1\nline2");
        assert_eq!(v["developer_instructions"], "");
        assert!(v.get("service_tier").is_none());

        let fast: Value = serde_json::from_str(&codex_config_json("sys", Some(" fast "))).unwrap();
        assert_eq!(fast["service_tier"], "fast");

        let blank: Value = serde_json::from_str(&codex_config_json("sys", Some("   "))).unwrap();
        assert!(blank.get("service_tier").is_none());
    }
}
