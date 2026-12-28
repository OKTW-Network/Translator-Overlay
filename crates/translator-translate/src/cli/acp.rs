//! Shared ACP client runtime built on `agent-client-protocol` v5 over a child process stdio.

use std::{
    collections::{HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, Error, ErrorCode, UntypedMessage, is_connection_terminated, is_incoming_transport_closed,
    on_receive_notification, on_receive_request,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            CancelNotification, ClientCapabilities, CloseSessionRequest, ContentBlock, Implementation, InitializeRequest, Meta,
            NewSessionRequest, NewSessionResponse, PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
            RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigOptionValue, SessionConfigSelectOptions, SessionId, SessionNotification, SessionUpdate,
            SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, TextContent,
        },
    },
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};
use translator_core::PipelineStatus;

use crate::TranslateError;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnEvent {
    TextChunk { message_id: Option<String>, text: String },
    ThoughtChunk,
    ToolActivity,
}

#[derive(Default)]
struct TurnState {
    text: String,
    message_id: Option<String>,
    saw_tool: bool,
    thinking: bool,
}

fn turn_event_from_update(update: &SessionUpdate) -> Option<TurnEvent> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(TurnEvent::TextChunk {
                message_id: chunk.message_id.as_ref().map(|id| id.0.as_ref().to_string()),
                text: text.text.clone(),
            }),
            _ => None,
        },
        SessionUpdate::AgentThoughtChunk(_) => Some(TurnEvent::ThoughtChunk),
        SessionUpdate::ToolCall(_) | SessionUpdate::ToolCallUpdate(_) => Some(TurnEvent::ToolActivity),
        _ => None,
    }
}

/// Parse Grok's legacy `x.ai/session/update` notification, accepting both structured
/// ACP `SessionUpdate` objects and flat `content: "..."` strings.
fn parse_xai_update(params: &Value) -> Option<TurnEvent> {
    let update = params.get("update").unwrap_or(params);
    if let Ok(parsed) = serde_json::from_value::<SessionUpdate>(update.clone()) {
        return turn_event_from_update(&parsed);
    }
    match update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("") {
        "agent_message_chunk" => update
            .pointer("/content/text")
            .or_else(|| update.get("content"))
            .and_then(Value::as_str)
            .map(|s| TurnEvent::TextChunk {
                message_id: update.get("messageId").and_then(Value::as_str).map(String::from),
                text: s.to_string(),
            }),
        "agent_thought_chunk" => Some(TurnEvent::ThoughtChunk),
        "tool_call" | "tool_call_update" => Some(TurnEvent::ToolActivity),
        _ => None,
    }
}

pub fn is_auth_failure(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("auth_required")
        || m.contains("providerautherror")
        || m.contains("authentication")
        || m.contains("unauthor")
        || m.contains("not authenticated")
        || (m.contains("login") && (m.contains("required") || m.contains("needed") || m.contains("run")))
}

pub fn map_auth_failure(err: TranslateError, hint: &str) -> TranslateError {
    match err {
        TranslateError::CliProtocol(msg) if is_auth_failure(&msg) => TranslateError::CliProtocol(format!("{hint} ({msg})")),
        other => other,
    }
}

/// Split a custom ACP `cli_args` string on ASCII whitespace, honoring single and double quotes.
/// Backslashes are preserved literally for Windows paths; only `\"` escapes inside double quotes.
pub fn split_cli_args(raw: &str) -> Result<Vec<String>, TranslateError> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => match ch {
                '"' => quote = None,
                '\\' if chars.peek() == Some(&'"') => {
                    chars.next();
                    cur.push('"');
                }
                _ => cur.push(ch),
            },
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    cur.push(ch);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        return Err(TranslateError::CliProtocol("unclosed quote in ACP CLI arguments".into()));
    }
    if in_token {
        args.push(cur);
    }
    Ok(args)
}

fn select_option_values(options: &SessionConfigSelectOptions) -> Vec<String> {
    match options {
        SessionConfigSelectOptions::Ungrouped(opts) => opts.iter().map(|o| o.value.0.as_ref().to_string()).collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|g| g.options.iter().map(|o| o.value.0.as_ref().to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn models_from_session_new(response: &NewSessionResponse) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let Some(opts) = response.config_options.as_deref() else {
        return ids;
    };
    for opt in opts {
        let is_model = opt.id.0.as_ref() == "model" || opt.category == Some(SessionConfigOptionCategory::Model);
        if !is_model {
            continue;
        }
        let SessionConfigKind::Select(sel) = &opt.kind else {
            continue;
        };
        for raw in select_option_values(&sel.options) {
            let id = raw.trim();
            if !id.is_empty() && seen.insert(id.to_string()) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

pub async fn models_after_connect(mut session: AcpSession, created: NewSessionResponse) -> Result<Vec<String>, TranslateError> {
    let ids = models_from_session_new(&created);
    session.close().await;
    if ids.is_empty() {
        return Err(TranslateError::CliProtocol("ACP session advertised no models".into()));
    }
    Ok(ids)
}

fn find_option<'a>(
    options: &'a [SessionConfigOption],
    category: SessionConfigOptionCategory,
    ids: &[&str],
) -> Option<&'a SessionConfigOption> {
    options
        .iter()
        .find(|opt| opt.category.as_ref() == Some(&category))
        .or_else(|| options.iter().find(|opt| ids.contains(&opt.id.0.as_ref())))
}

fn resolve_select_value(requested: &str, options: &SessionConfigSelectOptions, aliases: &[(&str, &[&str])]) -> Option<String> {
    let target = requested.trim();
    if target.is_empty() {
        return None;
    }
    let values = select_option_values(options);
    if let Some(exact) = values.iter().find(|v| v.eq_ignore_ascii_case(target)) {
        return Some(exact.clone());
    }
    let lower = target.to_ascii_lowercase();
    for (from, candidates) in aliases {
        if lower == *from {
            for candidate in *candidates {
                if let Some(found) = values.iter().find(|v| v.eq_ignore_ascii_case(candidate)) {
                    return Some(found.clone());
                }
            }
        }
    }
    None
}

fn resolve_service_tier_value(requested: &str, kind: &SessionConfigKind) -> Option<SessionConfigOptionValue> {
    const TIER_ALIASES: &[(&str, &[&str])] = &[
        ("priority", &["fast", "priority", "on"]),
        ("fast", &["priority", "fast", "on"]),
        ("on", &["fast", "priority", "on"]),
        ("standard", &["off", "standard", "default"]),
        ("default", &["off", "standard", "default"]),
        ("off", &["standard", "default", "off"]),
    ];
    match kind {
        SessionConfigKind::Select(sel) => {
            resolve_select_value(requested, &sel.options, TIER_ALIASES).map(SessionConfigOptionValue::value_id)
        }
        SessionConfigKind::Boolean(_) => match requested.trim().to_ascii_lowercase().as_str() {
            "fast" | "priority" | "on" | "true" => Some(SessionConfigOptionValue::boolean(true)),
            "standard" | "default" | "off" | "false" => Some(SessionConfigOptionValue::boolean(false)),
            _ => None,
        },
        _ => None,
    }
}

fn deny_permission(request: &RequestPermissionRequest) -> RequestPermissionResponse {
    let option_id = [PermissionOptionKind::RejectOnce, PermissionOptionKind::RejectAlways]
        .iter()
        .find_map(|kind| request.options.iter().find(|o| o.kind == *kind).map(|o| o.option_id.clone()));
    let outcome = match option_id {
        Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
        None => RequestPermissionOutcome::Cancelled,
    };
    RequestPermissionResponse::new(outcome)
}

pub struct AcpConnectOptions<'a> {
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub extra_env: &'a [(&'a str, &'a str)],
    pub meta: Option<Meta>,
    pub auth_hint: &'static str,
    pub startup_hint: Option<&'static str>,
    pub required_mode: Option<&'static str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub service_tier: Option<&'a str>,
    pub fail_on_tool: bool,
    pub prepend_system: Option<String>,
    pub cli_session_delete: Option<(PathBuf, PathBuf)>,
    pub cancel: &'a CancellationToken,
    pub idle_timeout: Duration,
}

pub struct AcpSession {
    child: Option<Child>,
    cx: ConnectionTo<Agent>,
    session_id: SessionId,
    turn_tx: Arc<Mutex<Option<mpsc::UnboundedSender<TurnEvent>>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    driver: Option<JoinHandle<()>>,
    stderr_tail: StderrTail,
    auth_hint: &'static str,
    fail_on_tool: bool,
    /// Standard ACP agents without a system-prompt channel receive instructions once on turn 1.
    prepend_system: Option<String>,
    /// OpenCode: `session/close` detaches; `{bin} session delete {id}` after the child exits.
    cli_session_delete: Option<(PathBuf, PathBuf)>,
}

impl AcpSession {
    /// Spawn an ACP agent process, run `initialize` + `session/new`, enforce any required mode,
    /// and apply configured session options. Kills the child on failure and maps auth errors.
    pub async fn connect(program: &Path, opts: AcpConnectOptions<'_>) -> Result<(Self, NewSessionResponse), TranslateError> {
        let mut env = vec![("GROK_DISABLE_AUTOUPDATER", "1")];
        env.extend_from_slice(opts.extra_env);
        let StdioChild {
            child,
            stdin,
            stdout,
            stderr_tail,
        } = spawn_stdio(program, opts.args, opts.cwd, &env)?;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        Self::connect_transport(transport, Some(child), stderr_tail, opts).await
    }

    async fn connect_transport(
        transport: impl ConnectTo<Client> + 'static,
        mut child: Option<Child>,
        stderr_tail: StderrTail,
        opts: AcpConnectOptions<'_>,
    ) -> Result<(Self, NewSessionResponse), TranslateError> {
        let turn_tx: Arc<Mutex<Option<mpsc::UnboundedSender<TurnEvent>>>> = Arc::new(Mutex::new(None));
        let tx_std = Arc::clone(&turn_tx);
        let tx_xai = Arc::clone(&turn_tx);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let driver = tokio::spawn(async move {
            let result = Client
                .v1()
                .name("translator-overlay")
                .on_receive_notification(
                    async move |notification: SessionNotification, _cx| {
                        if let Some(ev) = turn_event_from_update(&notification.update)
                            && let Some(tx) = tx_std.lock().as_ref()
                        {
                            let _ = tx.send(ev);
                        }
                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_receive_notification(
                    async move |notification: UntypedMessage, _cx| {
                        if notification.method == "x.ai/session/update"
                            && let Some(ev) = parse_xai_update(&notification.params)
                            && let Some(tx) = tx_xai.lock().as_ref()
                        {
                            let _ = tx.send(ev);
                        }
                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, _cx| responder.respond(deny_permission(&request)),
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: UntypedMessage, responder, _cx| {
                        tracing::warn!(method = %request.method, "denying CLI server request");
                        responder.respond_with_error(Error::method_not_found())
                    },
                    on_receive_request!(),
                )
                .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                    let _ = ready_tx.send(cx);
                    let _ = shutdown_rx.await;
                    Ok(())
                })
                .await;
            if let Err(e) = result {
                tracing::debug!(target: "translator_translate::cli", error = %e, "ACP connection exited");
            }
        });

        let cx = match ready_rx.await {
            Ok(cx) => cx,
            Err(_) => {
                driver.abort();
                if let Some(child) = child.as_mut() {
                    kill_and_wait(child).await;
                }
                let mut msg = with_stderr("CLI closed stdout".to_string(), &stderr_tail);
                if let Some(hint) = opts.startup_hint {
                    msg = format!("{msg} ({hint})");
                }
                return Err(TranslateError::CliExit(msg));
            }
        };

        let opened = async {
            let init = InitializeRequest::new(ProtocolVersion::V1)
                .client_info(Implementation::new("translator-overlay", env!("CARGO_PKG_VERSION")))
                .client_capabilities(ClientCapabilities::default());
            await_rpc(cx.send_request(init).block_task(), opts.cancel, opts.idle_timeout, &stderr_tail, opts.auth_hint, opts.startup_hint)
                .await?;

            let req = NewSessionRequest::new(opts.cwd.to_path_buf()).meta(opts.meta);
            await_rpc(cx.send_request(req).block_task(), opts.cancel, opts.idle_timeout, &stderr_tail, opts.auth_hint, opts.startup_hint)
                .await
        }
        .await;

        let created = match opened {
            Ok(created) => created,
            Err(e) => {
                drop(shutdown_tx);
                driver.abort();
                if let Some(child) = child.as_mut() {
                    kill_and_wait(child).await;
                }
                return Err(e);
            }
        };

        let session_id = created.session_id.clone();
        let mut session = Self {
            child,
            cx,
            session_id,
            turn_tx,
            shutdown_tx: Some(shutdown_tx),
            driver: Some(driver),
            stderr_tail,
            auth_hint: opts.auth_hint,
            fail_on_tool: opts.fail_on_tool,
            prepend_system: opts.prepend_system,
            cli_session_delete: opts.cli_session_delete,
        };
        let config_options = created.config_options.as_deref().unwrap_or(&[]);
        if let Some(mode) = opts.required_mode
            && let Err(e) = session.enforce_mode(config_options, mode, opts.cancel, opts.idle_timeout).await
        {
            session.close().await;
            return Err(e);
        }
        if let Err(e) = session
            .apply_session_options(config_options, opts.model, opts.reasoning_effort, opts.service_tier, opts.cancel, opts.idle_timeout)
            .await
        {
            session.close().await;
            return Err(e);
        }
        Ok((session, created))
    }

    async fn enforce_mode(
        &mut self,
        config_options: &[SessionConfigOption],
        mode: &str,
        cancel: &CancellationToken,
        idle_timeout: Duration,
    ) -> Result<(), TranslateError> {
        let result = match find_option(config_options, SessionConfigOptionCategory::Mode, &["mode"]) {
            Some(opt) => {
                let opt_id = opt.id.0.as_ref().to_string();
                self.set_config_option(&opt_id, SessionConfigOptionValue::value_id(mode.to_string()), cancel, idle_timeout)
                    .await
            }
            None => {
                let req = SetSessionModeRequest::new(self.session_id.clone(), mode.to_string());
                await_rpc(self.cx.send_request(req).block_task(), cancel, idle_timeout, &self.stderr_tail, self.auth_hint, None)
                    .await
                    .map(|_| ())
            }
        };
        result.map_err(|e| match e {
            TranslateError::Cancelled | TranslateError::CliExit(_) => e,
            other => TranslateError::CliProtocol(format!("Cannot enforce ACP `{mode}` mode: {other}")),
        })
    }

    async fn apply_session_options(
        &mut self,
        config_options: &[SessionConfigOption],
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        service_tier: Option<&str>,
        cancel: &CancellationToken,
        idle_timeout: Duration,
    ) -> Result<(), TranslateError> {
        if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
            let opt_id = find_option(config_options, SessionConfigOptionCategory::Model, &["model"])
                .map_or("model", |opt| opt.id.0.as_ref())
                .to_string();
            self.set_config_option(&opt_id, SessionConfigOptionValue::value_id(model.to_string()), cancel, idle_timeout)
                .await?;
        }

        if let Some(effort) = reasoning_effort.map(str::trim).filter(|s| !s.is_empty()) {
            let (opt_id, value) = match find_option(config_options, SessionConfigOptionCategory::ThoughtLevel, &[
                "thought_level",
                "reasoning_effort",
                "effort",
            ]) {
                Some(opt) => {
                    let resolved = match &opt.kind {
                        SessionConfigKind::Select(sel) => {
                            resolve_select_value(effort, &sel.options, &[]).unwrap_or_else(|| effort.to_string())
                        }
                        _ => effort.to_string(),
                    };
                    (opt.id.0.as_ref().to_string(), SessionConfigOptionValue::value_id(resolved))
                }
                None => ("effort".to_string(), SessionConfigOptionValue::value_id(effort.to_string())),
            };
            if let Err(e) = self.set_config_option(&opt_id, value, cancel, idle_timeout).await {
                tracing::warn!(error = %e, option = %opt_id, "ACP effort option rejected; using default");
            }
        }

        if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
            match find_option(config_options, SessionConfigOptionCategory::Speed, &["speed", "fast", "service_tier", "serviceTier"]) {
                Some(opt) => match resolve_service_tier_value(tier, &opt.kind) {
                    Some(value) => {
                        let opt_id = opt.id.0.as_ref().to_string();
                        if let Err(e) = self.set_config_option(&opt_id, value, cancel, idle_timeout).await {
                            tracing::warn!(error = %e, option = %opt_id, service_tier = tier, "ACP service_tier option rejected");
                        }
                    }
                    None => tracing::warn!(
                        option = %opt.id,
                        service_tier = tier,
                        "ACP service_tier value does not match advertised options; skipping"
                    ),
                },
                None => tracing::debug!(service_tier = tier, "ACP session advertises no speed/service_tier option; skipping"),
            }
        }

        Ok(())
    }

    pub async fn close(&mut self) {
        let req = CloseSessionRequest::new(self.session_id.clone());
        let _ = timeout(Duration::from_secs(2), self.cx.send_request(req).block_task()).await;
        self.shutdown_tx.take();
        if let Some(driver) = self.driver.take() {
            let _ = timeout(Duration::from_secs(1), driver).await;
        }
        if let Some(child) = self.child.as_mut() {
            wait_or_kill(child).await;
        }
        if let Some((program, cwd)) = self.cli_session_delete.take() {
            let session_id = self.session_id.0.as_ref().to_string();
            let _ = tokio::task::spawn_blocking(move || best_effort_cli_session_delete(&program, &cwd, &session_id)).await;
        }
    }

    pub async fn cancel_turn(&mut self) {
        let _ = self.cx.send_notification(CancelNotification::new(self.session_id.clone()));
    }

    pub fn kill(&mut self) {
        self.shutdown_tx.take();
        if let Some(driver) = self.driver.take() {
            driver.abort();
        }
        if let Some(child) = self.child.as_mut() {
            kill_blocking(child);
        }
        if let Some((program, cwd)) = self.cli_session_delete.take() {
            best_effort_cli_session_delete(&program, &cwd, self.session_id.0.as_ref());
        }
    }

    pub async fn prompt(
        &mut self,
        user: &str,
        cancel: &CancellationToken,
        idle_timeout: Duration,
        on_status: &mut impl FnMut(Option<PipelineStatus>),
        on_text: &mut impl FnMut(&str),
    ) -> Result<String, TranslateError> {
        let content = match self.prepend_system.take() {
            Some(system) if !system.trim().is_empty() => format!("{system}\n\n{user}"),
            _ => user.to_string(),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        *self.turn_tx.lock() = Some(tx);

        let mut state = TurnState::default();
        let prompt_req = PromptRequest::new(self.session_id.clone(), vec![ContentBlock::Text(TextContent::new(content))]);
        let prompt_fut = self.cx.send_request(prompt_req).block_task();
        tokio::pin!(prompt_fut);

        let rpc_result = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break Err(TranslateError::Cancelled),
                res = &mut prompt_fut => break res.map_err(|e| map_rpc_error(e, &self.stderr_tail, self.auth_hint, None)),
                Some(ev) = rx.recv() => apply_turn_event(ev, &mut state, on_status, on_text),
                () = tokio::time::sleep(idle_timeout) => break Err(TranslateError::CliProtocol("CLI turn timed out".into())),
            }
        };
        *self.turn_tx.lock() = None;

        while let Ok(ev) = rx.try_recv() {
            apply_turn_event(ev, &mut state, on_status, on_text);
        }
        if state.thinking {
            on_status(None);
        }

        let response = rpc_result?;
        match response.stop_reason {
            StopReason::EndTurn => {}
            StopReason::Cancelled => return Err(TranslateError::Cancelled),
            other => return Err(TranslateError::CliProtocol(format!("CLI turn did not finish cleanly ({other:?})"))),
        }
        if self.fail_on_tool && state.saw_tool {
            return Err(TranslateError::CliProtocol("CLI session invoked a tool".into()));
        }
        if state.text.trim().is_empty() {
            return Err(TranslateError::CliProtocol("CLI session produced no assistant text".into()));
        }
        Ok(state.text)
    }

    pub async fn set_config_option(
        &mut self,
        config_id: &str,
        value: SessionConfigOptionValue,
        cancel: &CancellationToken,
        idle_timeout: Duration,
    ) -> Result<(), TranslateError> {
        let req = SetSessionConfigOptionRequest::new(self.session_id.clone(), config_id.to_string(), value);
        await_rpc(self.cx.send_request(req).block_task(), cancel, idle_timeout, &self.stderr_tail, self.auth_hint, None).await?;
        Ok(())
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        self.kill();
    }
}

fn with_stderr(message: String, stderr_tail: &StderrTail) -> String {
    let tail = stderr_tail.joined();
    if tail.is_empty() { message } else { format!("{message}: {tail}") }
}

fn map_rpc_error(err: Error, stderr_tail: &StderrTail, auth_hint: &str, startup_hint: Option<&str>) -> TranslateError {
    if is_incoming_transport_closed(&err) || is_connection_terminated(&err) {
        let mut msg = with_stderr(err.message, stderr_tail);
        if let Some(hint) = startup_hint {
            msg = format!("{msg} ({hint})");
        }
        TranslateError::CliExit(msg)
    } else if err.code == ErrorCode::AUTH_REQUIRED {
        TranslateError::CliProtocol(format!("{auth_hint} ({})", err.message))
    } else {
        map_auth_failure(TranslateError::CliProtocol(err.message), auth_hint)
    }
}

fn apply_turn_event(
    ev: TurnEvent,
    state: &mut TurnState,
    on_status: &mut impl FnMut(Option<PipelineStatus>),
    on_text: &mut impl FnMut(&str),
) {
    match ev {
        TurnEvent::ThoughtChunk => {
            if !state.thinking {
                state.thinking = true;
                on_status(Some(PipelineStatus::Thinking { tokens: None }));
            }
        }
        TurnEvent::TextChunk { message_id, text: chunk } => {
            if state.thinking {
                state.thinking = false;
                on_status(None);
            }
            if let Some(id) = message_id
                && state.message_id.as_deref() != Some(id.as_str())
            {
                if state.message_id.is_some() {
                    state.text.clear();
                }
                state.message_id = Some(id);
            }
            if !chunk.is_empty() {
                state.text.push_str(&chunk);
                on_text(&state.text);
            }
        }
        TurnEvent::ToolActivity => state.saw_tool = true,
    }
}

async fn await_rpc<T>(
    fut: impl std::future::Future<Output = Result<T, Error>>,
    cancel: &CancellationToken,
    idle_timeout: Duration,
    stderr_tail: &StderrTail,
    auth_hint: &str,
    startup_hint: Option<&str>,
) -> Result<T, TranslateError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TranslateError::Cancelled),
        () = tokio::time::sleep(idle_timeout) => {
            let msg = match startup_hint {
                Some(hint) => format!("CLI turn timed out ({hint})"),
                None => "CLI turn timed out".to_string(),
            };
            Err(TranslateError::CliProtocol(msg))
        }
        res = fut => res.map_err(|e| map_rpc_error(e, stderr_tail, auth_hint, startup_hint)),
    }
}

/// `CREATE_NO_WINDOW`: keep CLI children from opening console windows.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Kill `child` and wait up to 2 s for it to exit.
pub(crate) async fn kill_and_wait(child: &mut Child) {
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

/// Wait up to 2 s for a graceful exit, then kill.
pub(crate) async fn wait_or_kill(child: &mut Child) {
    if !matches!(timeout(Duration::from_secs(2), child.wait()).await, Ok(Ok(_))) {
        kill_and_wait(child).await;
    }
}

/// Kill `child` and poll up to 2 s for it to exit, without needing an async context.
pub(crate) fn kill_blocking(child: &mut Child) {
    let _ = child.start_kill();
    let deadline = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

const STDERR_TAIL_LINES: usize = 20;

/// Last few non-empty stderr lines, for error messages when the child dies.
#[derive(Clone, Default)]
pub struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    fn push(&self, line: String) {
        let mut lines = self.0.lock();
        if lines.len() == STDERR_TAIL_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn joined(&self) -> String {
        let lines = self.0.lock();
        lines.iter().map(String::as_str).collect::<Vec<_>>().join(" | ")
    }
}

pub struct StdioChild {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr_tail: StderrTail,
}

/// Spawn `program` with piped stdio and no console window. Stderr is drained to `tracing::debug`.
pub fn spawn_stdio(program: &Path, args: &[String], cwd: &Path, env: &[(&str, &str)]) -> Result<StdioChild, TranslateError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            TranslateError::CliNotFound(program.display().to_string())
        } else {
            TranslateError::CliProtocol(format!("spawn {}: {e}", program.display()))
        }
    })?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| TranslateError::CliProtocol("child stdin missing".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TranslateError::CliProtocol("child stdout missing".into()))?;

    let stderr_tail = StderrTail::default();
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    tracing::debug!(target: "translator_translate::cli", "{line}");
                    tail.push(line);
                }
            }
        });
    }

    Ok(StdioChild {
        child,
        stdin,
        stdout,
        stderr_tail,
    })
}

/// `{program} session delete {session_id}` — OpenCode persists ACP sessions in its DB.
fn best_effort_cli_session_delete(program: &Path, cwd: &Path, session_id: &str) {
    let mut cmd = std::process::Command::new(program);
    cmd.args(["session", "delete", session_id])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
    let mut child = match cmd.spawn() {
        Err(e) => {
            tracing::warn!(error = %e, "CLI session delete failed");
            return;
        }
        Ok(c) => c,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(e) => {
                tracing::warn!(error = %e, "CLI session delete failed");
                return;
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::warn!("CLI session delete timed out");
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        tracing::warn!(code = ?status.code(), stderr = %stderr.trim(), "CLI session delete failed");
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        CloseSessionResponse, ContentChunk, InitializeResponse, PermissionOption, PermissionOptionId, PromptResponse, SessionConfigBoolean,
        SessionConfigSelect, SessionConfigSelectGroup, SessionConfigSelectOption, SetSessionConfigOptionResponse, ToolCall, ToolCallId,
        ToolCallUpdate, ToolCallUpdateFields,
    };
    use serde_json::json;

    use super::*;

    fn test_opts(cancel: &CancellationToken) -> AcpConnectOptions<'_> {
        AcpConnectOptions {
            args: &[],
            cwd: Path::new("."),
            extra_env: &[],
            meta: None,
            auth_hint: "please sign in",
            startup_hint: None,
            required_mode: None,
            model: None,
            reasoning_effort: None,
            service_tier: None,
            fail_on_tool: true,
            prepend_system: None,
            cli_session_delete: None,
            cancel,
            idle_timeout: Duration::from_secs(2),
        }
    }

    #[test]
    fn split_cli_args_handles_quotes_and_windows_paths() {
        assert_eq!(split_cli_args("").unwrap(), Vec::<String>::new());
        assert_eq!(split_cli_args("  --acp   --verbose ").unwrap(), ["--acp", "--verbose"]);
        assert_eq!(split_cli_args(r#"--dir "C:\Program Files\Agent" --tag 'a b' --q "say \"hi\"""#).unwrap(), [
            "--dir",
            r"C:\Program Files\Agent",
            "--tag",
            "a b",
            "--q",
            r#"say "hi""#
        ]);
        assert!(split_cli_args("--unclosed \"abc").is_err());
        assert!(split_cli_args("--unclosed 'abc").is_err());
    }

    #[test]
    fn deny_permission_prefers_reject_once_then_always_then_cancelled() {
        let make = |options| {
            RequestPermissionRequest::new(
                SessionId::new("s1"),
                ToolCallUpdate::new(ToolCallId::new("tc1"), ToolCallUpdateFields::new()),
                options,
            )
        };
        let both = make(vec![
            PermissionOption::new(PermissionOptionId::new("allow"), "Allow", PermissionOptionKind::AllowOnce),
            PermissionOption::new(PermissionOptionId::new("reject-always"), "Always", PermissionOptionKind::RejectAlways),
            PermissionOption::new(PermissionOptionId::new("reject-once"), "Once", PermissionOptionKind::RejectOnce),
        ]);
        assert!(matches!(
            deny_permission(&both).outcome,
            RequestPermissionOutcome::Selected(sel) if sel.option_id.0.as_ref() == "reject-once"
        ));
        let always_only = make(vec![PermissionOption::new(
            PermissionOptionId::new("reject-always"),
            "Always",
            PermissionOptionKind::RejectAlways,
        )]);
        assert!(matches!(
            deny_permission(&always_only).outcome,
            RequestPermissionOutcome::Selected(sel) if sel.option_id.0.as_ref() == "reject-always"
        ));
        let empty = make(Vec::new());
        assert!(matches!(deny_permission(&empty).outcome, RequestPermissionOutcome::Cancelled));
    }

    #[test]
    fn models_from_session_new_reads_flat_and_grouped_options() {
        let flat = NewSessionResponse::new("s1").config_options(vec![
            SessionConfigOption::select("mode", "Mode", "ask", vec![SessionConfigSelectOption::new("ask", "Ask")])
                .category(SessionConfigOptionCategory::Mode),
            SessionConfigOption::select("model", "Model", "grok-4.6", vec![
                SessionConfigSelectOption::new("grok-4.6", "Grok 4.6"),
                SessionConfigSelectOption::new(" grok-4.5 ", "Grok 4.5"),
                SessionConfigSelectOption::new("grok-4.6", "dup"),
            ])
            .category(SessionConfigOptionCategory::Model),
        ]);
        assert_eq!(models_from_session_new(&flat), ["grok-4.6", "grok-4.5"]);

        let grouped =
            NewSessionResponse::new("s1").config_options(vec![SessionConfigOption::select("model", "Model", "opencode/gpt-5", vec![
                SessionConfigSelectGroup::new("recommended", "Recommended", vec![
                    SessionConfigSelectOption::new("opencode/gpt-5", "GPT-5"),
                    SessionConfigSelectOption::new("anthropic/claude-sonnet-4-5", "Sonnet"),
                ]),
            ])]);
        assert_eq!(models_from_session_new(&grouped), ["opencode/gpt-5", "anthropic/claude-sonnet-4-5"]);
        assert!(models_from_session_new(&NewSessionResponse::new("s1")).is_empty());
    }

    #[test]
    fn resolve_service_tier_value_handles_exact_aliases_and_bool() {
        let speed = SessionConfigKind::Select(SessionConfigSelect::new("off", vec![
            SessionConfigSelectOption::new("off", "Standard"),
            SessionConfigSelectOption::new("fast", "Fast"),
        ]));
        assert_eq!(resolve_service_tier_value("priority", &speed), Some(SessionConfigOptionValue::value_id("fast")));
        assert_eq!(resolve_service_tier_value("fast", &speed), Some(SessionConfigOptionValue::value_id("fast")));
        assert_eq!(resolve_service_tier_value("standard", &speed), Some(SessionConfigOptionValue::value_id("off")));
        assert_eq!(resolve_service_tier_value("flex", &speed), None);

        let on_off = SessionConfigKind::Select(SessionConfigSelect::new("off", vec![
            SessionConfigSelectOption::new("off", "Off"),
            SessionConfigSelectOption::new("on", "On"),
        ]));
        assert_eq!(resolve_service_tier_value("priority", &on_off), Some(SessionConfigOptionValue::value_id("on")));
        assert_eq!(resolve_service_tier_value("fast", &on_off), Some(SessionConfigOptionValue::value_id("on")));
        assert_eq!(resolve_service_tier_value("on", &on_off), Some(SessionConfigOptionValue::value_id("on")));
        assert_eq!(resolve_service_tier_value("standard", &on_off), Some(SessionConfigOptionValue::value_id("off")));

        let toggle = SessionConfigKind::Boolean(SessionConfigBoolean::new(false));
        assert_eq!(resolve_service_tier_value("priority", &toggle), Some(SessionConfigOptionValue::boolean(true)));
        assert_eq!(resolve_service_tier_value("off", &toggle), Some(SessionConfigOptionValue::boolean(false)));
        assert_eq!(resolve_service_tier_value("flex", &toggle), None);
    }

    #[test]
    fn parse_xai_update_and_stderr_tail() {
        assert_eq!(
            parse_xai_update(&json!({"update":{"sessionUpdate":"agent_message_chunk","content":"flat"}})),
            Some(TurnEvent::TextChunk {
                message_id: None,
                text: "flat".into(),
            })
        );
        let obj = json!({
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "m1",
                "content": { "type": "text", "text": "obj" }
            }
        });
        assert_eq!(
            parse_xai_update(&obj),
            Some(TurnEvent::TextChunk {
                message_id: Some("m1".into()),
                text: "obj".into(),
            })
        );
        assert_eq!(
            parse_xai_update(&json!({"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hmm"}}})),
            Some(TurnEvent::ThoughtChunk)
        );
        assert_eq!(
            parse_xai_update(&json!({"update":{"sessionUpdate":"tool_call","toolCallId":"1","title":"Bash"}})),
            Some(TurnEvent::ToolActivity)
        );
        assert_eq!(parse_xai_update(&json!({"update":{"sessionUpdate":"unknown"}})), None);

        let tail = StderrTail::default();
        for i in 0..25 {
            tail.push(format!("line-{i}"));
        }
        let joined = tail.joined();
        assert!(joined.starts_with("line-5 | "), "{joined}");
        assert!(joined.ends_with("line-24"), "{joined}");
    }

    #[tokio::test]
    async fn session_prompt_streams_resets_on_message_id_and_prepends_system_once() {
        let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&prompts);
        let agent = Agent
            .v1()
            .on_receive_request(
                async move |req: InitializeRequest, responder, _cx| responder.respond(InitializeResponse::new(req.protocol_version)),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest, responder, _cx| responder.respond(NewSessionResponse::new("s1")),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: PromptRequest, responder, cx| {
                    let user_text = match req.prompt.first() {
                        Some(ContentBlock::Text(text)) => text.text.clone(),
                        _ => String::new(),
                    };
                    seen.lock().push(user_text);
                    cx.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new("thinking")))),
                    ))?;
                    cx.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(
                            ContentChunk::new(ContentBlock::Text(TextContent::new("commentary"))).message_id("m1"),
                        ),
                    ))?;
                    cx.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(
                            ContentChunk::new(ContentBlock::Text(TextContent::new("final "))).message_id("m2"),
                        ),
                    ))?;
                    cx.send_notification(SessionNotification::new(
                        req.session_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new("text"))).message_id("m2")),
                    ))?;
                    responder.respond(PromptResponse::new(StopReason::EndTurn))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest, responder, _cx| responder.respond(CloseSessionResponse::new()),
                on_receive_request!(),
            );

        let cancel = CancellationToken::new();
        let mut opts = test_opts(&cancel);
        opts.prepend_system = Some("SYS".into());
        let (mut session, _) = AcpSession::connect_transport(agent, None, StderrTail::default(), opts)
            .await
            .unwrap();

        let mut statuses = Vec::new();
        let out1 = session
            .prompt("turn1", &cancel, Duration::from_secs(2), &mut |st| statuses.push(st), &mut |_| {})
            .await
            .unwrap();
        let out2 = session
            .prompt("turn2", &cancel, Duration::from_secs(2), &mut |_| {}, &mut |_| {})
            .await
            .unwrap();
        session.close().await;

        assert_eq!(out1, "final text");
        assert_eq!(out2, "final text");
        assert_eq!(statuses, vec![Some(PipelineStatus::Thinking { tokens: None }), None]);
        assert_eq!(*prompts.lock(), vec!["SYS\n\nturn1", "turn2"]);
    }

    #[tokio::test]
    async fn session_prompt_rejects_non_end_turn_and_tool_activity() {
        let stop_case = Arc::new(Mutex::new(StopReason::MaxTokens));
        let stop_ref = Arc::clone(&stop_case);
        let emit_tool = Arc::new(Mutex::new(false));
        let tool_ref = Arc::clone(&emit_tool);
        let agent = Agent
            .v1()
            .on_receive_request(
                async move |req: InitializeRequest, responder, _cx| responder.respond(InitializeResponse::new(req.protocol_version)),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest, responder, _cx| responder.respond(NewSessionResponse::new("s1")),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: PromptRequest, responder, cx| {
                    if *tool_ref.lock() {
                        cx.send_notification(SessionNotification::new(
                            req.session_id.clone(),
                            SessionUpdate::ToolCall(ToolCall::new(ToolCallId::new("tc1"), "Shell")),
                        ))?;
                    }
                    cx.send_notification(SessionNotification::new(
                        req.session_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new("partial")))),
                    ))?;
                    let reason = *stop_ref.lock();
                    responder.respond(PromptResponse::new(reason))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest, responder, _cx| responder.respond(CloseSessionResponse::new()),
                on_receive_request!(),
            );

        let cancel = CancellationToken::new();
        let (mut session, _) = AcpSession::connect_transport(agent, None, StderrTail::default(), test_opts(&cancel))
            .await
            .unwrap();

        let err = session
            .prompt("x", &cancel, Duration::from_secs(2), &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, TranslateError::CliProtocol(m) if m.contains("MaxTokens")));

        *stop_case.lock() = StopReason::Refusal;
        let err = session
            .prompt("x", &cancel, Duration::from_secs(2), &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, TranslateError::CliProtocol(m) if m.contains("Refusal")));

        *stop_case.lock() = StopReason::EndTurn;
        *emit_tool.lock() = true;
        let err = session
            .prompt("x", &cancel, Duration::from_secs(2), &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, TranslateError::CliProtocol(m) if m.contains("tool")));

        session.close().await;
    }

    #[tokio::test]
    async fn session_prompt_maps_cancel_and_auth_errors() {
        let mode_auth = Arc::new(Mutex::new(false));
        let auth_ref = Arc::clone(&mode_auth);
        let agent = Agent
            .v1()
            .on_receive_request(
                async move |req: InitializeRequest, responder, _cx| responder.respond(InitializeResponse::new(req.protocol_version)),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest, responder, _cx| responder.respond(NewSessionResponse::new("s1")),
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: PromptRequest, responder, cx| {
                    if *auth_ref.lock() {
                        responder.respond_with_error(Error::auth_required())
                    } else {
                        // Handlers block the dispatch loop; sleeping inline would stall the next prompt.
                        cx.spawn(async move {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            responder.respond(PromptResponse::new(StopReason::EndTurn))
                        })
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: CloseSessionRequest, responder, _cx| responder.respond(CloseSessionResponse::new()),
                on_receive_request!(),
            );

        let cancel = CancellationToken::new();
        let (mut session, _) = AcpSession::connect_transport(agent, None, StderrTail::default(), test_opts(&cancel))
            .await
            .unwrap();

        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let err = session
            .prompt("slow", &cancel, Duration::from_secs(5), &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.is_cancelled());

        let cancel2 = CancellationToken::new();
        *mode_auth.lock() = true;
        let err = session
            .prompt("auth", &cancel2, Duration::from_secs(2), &mut |_| {}, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, TranslateError::CliProtocol(m) if m.contains("please sign in")));

        session.close().await;
    }

    #[tokio::test]
    async fn session_connect_reports_startup_exit_stderr_and_enforces_required_mode() {
        let (client_io, server_io) = tokio::io::duplex(64);
        drop(server_io);
        let (read_half, write_half) = tokio::io::split(client_io);
        let stderr = StderrTail::default();
        stderr.push("bad flag".into());
        let cancel = CancellationToken::new();
        let mut opts = test_opts(&cancel);
        opts.startup_hint = Some("use adapter");
        let err = AcpSession::connect_transport(ByteStreams::new(write_half.compat_write(), read_half.compat()), None, stderr, opts)
            .await
            .err()
            .expect("closed transport should fail");
        assert!(matches!(err, TranslateError::CliExit(m) if m.contains("bad flag") && m.contains("use adapter")));

        let make_agent = |accept_mode: bool| {
            Agent
                .v1()
                .on_receive_request(
                    async move |req: InitializeRequest, responder, _cx| responder.respond(InitializeResponse::new(req.protocol_version)),
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, _cx| {
                        let resp = NewSessionResponse::new("s1").config_options(vec![
                            SessionConfigOption::select("mode", "Mode", "workspace-write", vec![
                                SessionConfigSelectOption::new("read-only", "Read Only"),
                                SessionConfigSelectOption::new("workspace-write", "Write"),
                            ])
                            .category(SessionConfigOptionCategory::Mode),
                        ]);
                        responder.respond(resp)
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: SetSessionConfigOptionRequest, responder, _cx| {
                        if accept_mode {
                            responder.respond(SetSessionConfigOptionResponse::new(Vec::new()))
                        } else {
                            responder.respond_with_error(Error::invalid_params())
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest, responder, _cx| responder.respond(CloseSessionResponse::new()),
                    on_receive_request!(),
                )
        };

        let mut req_opts = test_opts(&cancel);
        req_opts.required_mode = Some("read-only");
        let err = AcpSession::connect_transport(make_agent(false), None, StderrTail::default(), req_opts)
            .await
            .err()
            .expect("rejected mode should fail");
        assert!(matches!(err, TranslateError::CliProtocol(m) if m.contains("read-only")));

        let mut ok_opts = test_opts(&cancel);
        ok_opts.required_mode = Some("read-only");
        let (mut session, _) = AcpSession::connect_transport(make_agent(true), None, StderrTail::default(), ok_opts)
            .await
            .unwrap();
        session.close().await;
    }
}
