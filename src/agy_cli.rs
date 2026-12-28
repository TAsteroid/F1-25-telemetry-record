use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{AddonConfig, CliProvider};
use crate::radio_hub::{RadioRequestStatus, sanitize_for_tts};
use crate::radio_service::submit_external_radio_reply;
use crate::state::AppState;
use crate::tracker::{SummaryExport, auto_strategy_source_priority};

const DEFAULT_AGY_TURN_TIMEOUT: Duration = Duration::from_secs(75);

/// Live runtime status of the persistent Antigravity CLI (`agy`) streaming session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgyCliStatus {
    pub active: bool,
    pub conversation_id: Option<String>,
    pub turns_completed: u64,
    pub last_cli_version: Option<String>,
    pub last_error: Option<String>,
}

enum AgyWorkerMsg {
    RunTurn {
        request_id: String,
        source: String,
        prompt: String,
        compact_prompt: Option<String>,
        style_hash: Option<u64>,
        cfg: Box<AddonConfig>,
        state: Arc<Mutex<AppState>>,
    },
    Reset {
        state: Arc<Mutex<AppState>>,
    },
    Shutdown,
}

/// Thread-safe handle to the background persistent Antigravity CLI (`agy`) worker.
/// Lazily spawns `agy --input-format stream-json --output-format stream-json` on first turn
/// so it consumes zero resources when Antigravity CLI mode is not used.
#[derive(Debug)]
pub struct AgyCliBridge {
    tx: Sender<AgyWorkerMsg>,
}

impl Default for AgyCliBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyCliBridge {
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_AGY_TURN_TIMEOUT)
    }

    pub fn with_timeout(turn_timeout: Duration) -> Self {
        let (tx, rx) = mpsc::channel::<AgyWorkerMsg>();
        let _ = thread::Builder::new()
            .name("f1-agy-cli-worker".to_string())
            .spawn(move || run_worker_loop(rx, turn_timeout));
        Self { tx }
    }

    /// Dispatch a driver radio / MFD / auto-strategy prompt to the warm persistent `agy` session.
    pub fn send_turn(
        &self,
        request_id: String,
        source: String,
        prompt: String,
        cfg: AddonConfig,
        state: Arc<Mutex<AppState>>,
    ) -> Result<(), String> {
        self.tx
            .send(AgyWorkerMsg::RunTurn {
                request_id,
                source,
                prompt,
                compact_prompt: None,
                style_hash: None,
                cfg: Box::new(cfg),
                state,
            })
            .map_err(|_| "Antigravity CLI worker channel is closed".to_string())
    }

    /// Dispatch a turn with first-turn / persona-change deduplication: the worker sends
    /// `full_prompt` on the first turn of a session or whenever `style_hash` changes, and
    /// `compact_prompt` on subsequent turns in the same warm conversation.
    #[allow(clippy::too_many_arguments)]
    pub fn send_turn_with_dedup(
        &self,
        request_id: String,
        source: String,
        full_prompt: String,
        compact_prompt: String,
        style_hash: u64,
        cfg: AddonConfig,
        state: Arc<Mutex<AppState>>,
    ) -> Result<(), String> {
        self.tx
            .send(AgyWorkerMsg::RunTurn {
                request_id,
                source,
                prompt: full_prompt,
                compact_prompt: Some(compact_prompt),
                style_hash: Some(style_hash),
                cfg: Box::new(cfg),
                state,
            })
            .map_err(|_| "Antigravity CLI worker channel is closed".to_string())
    }

    /// Close the current warm `agy` conversation so the next radio call starts a fresh thread.
    pub fn reset_session(&self, state: Arc<Mutex<AppState>>) {
        let _ = self.tx.send(AgyWorkerMsg::Reset { state });
    }
}

impl Drop for AgyCliBridge {
    fn drop(&mut self) {
        let _ = self.tx.send(AgyWorkerMsg::Shutdown);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgyLaunchSpec {
    provider: CliProvider,
    cli_path: String,
    model: String,
    effort: String,
    mcp_server_name: String,
    skip_permissions: bool,
}

impl AgyLaunchSpec {
    fn from_config(cfg: &AddonConfig) -> Self {
        Self {
            provider: cfg.cli_provider,
            cli_path: cfg.agy_cli_path.clone(),
            model: cfg.agy_model.clone(),
            effort: cfg.agy_effort.clone(),
            mcp_server_name: cfg.agy_mcp_server_name.clone(),
            skip_permissions: cfg.agy_skip_permissions,
        }
    }
}

struct ActiveAgyProcess {
    spec: AgyLaunchSpec,
    child: Child,
    stdin: ChildStdin,
    stdout_rx: mpsc::Receiver<Result<String, String>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
}

impl ActiveAgyProcess {
    fn spawn(spec: AgyLaunchSpec) -> Result<Self, String> {
        let resolved_path = detect_cli_binary(spec.provider, &spec.cli_path)
            .unwrap_or_else(|| spec.cli_path.clone());
        let mut cmd = Command::new(&resolved_path);
        cmd.args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ]);
        if !spec.model.is_empty() {
            cmd.args(["--model", &spec.model]);
        }
        if !spec.effort.is_empty() {
            cmd.args(["--effort", &spec.effort]);
        }
        if spec.skip_permissions {
            cmd.arg("--dangerously-skip-permissions");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW so the hidden CLI never steals focus from F1 25.
            cmd.creation_flags(0x0800_0000);
        }

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed to launch {} '{}': {e}. Ensure `{}` is installed and signed in.",
                spec.provider.label(),
                spec.cli_path,
                spec.provider.default_executable()
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open stdin pipe to Antigravity CLI".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open stdout pipe from Antigravity CLI".to_string())?;
        let stderr = child.stderr.take();
        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));

        let (stdout_tx, stdout_rx) = mpsc::channel::<Result<String, String>>();
        let _ = thread::Builder::new()
            .name("f1-agy-stdout".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if stdout_tx.send(Ok(line.clone())).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = stdout_tx
                                .send(Err(format!("Failed reading Antigravity CLI stdout: {e}")));
                            break;
                        }
                    }
                }
            });

        if let Some(err_stream) = stderr {
            let tail = Arc::clone(&stderr_tail);
            let _ = thread::Builder::new()
                .name("f1-agy-stderr".to_string())
                .spawn(move || {
                    let reader = BufReader::new(err_stream);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(mut buf) = tail.lock() {
                            buf.push(trimmed);
                            if buf.len() > 12 {
                                let drain = buf.len() - 12;
                                buf.drain(..drain);
                            }
                        }
                    }
                });
        }

        Ok(Self {
            spec,
            child,
            stdin,
            stdout_rx,
            stderr_tail,
        })
    }

    fn recent_stderr(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|v| v.join(" | "))
            .unwrap_or_default()
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn select_next_msg(
    pending: &mut VecDeque<AgyWorkerMsg>,
    rx: &mpsc::Receiver<AgyWorkerMsg>,
) -> Option<AgyWorkerMsg> {
    while let Ok(more) = rx.try_recv() {
        pending.push_back(more);
    }
    if pending.is_empty() {
        let first = rx.recv().ok()?;
        pending.push_back(first);
        while let Ok(more) = rx.try_recv() {
            pending.push_back(more);
        }
    }

    // Immediate control messages always win.
    if let Some(pos) = pending
        .iter()
        .position(|m| matches!(m, AgyWorkerMsg::Shutdown | AgyWorkerMsg::Reset { .. }))
    {
        return pending.remove(pos);
    }

    // Prioritize manual driver calls ahead of queued auto-strategy briefings and drop stale auto turns.
    let has_manual = pending.iter().any(|m| {
        matches!(
            m,
            AgyWorkerMsg::RunTurn { source, .. } if !source.starts_with("auto_strategy:")
        )
    });

    if has_manual {
        let mut kept = VecDeque::new();
        let mut selected = None;
        while let Some(msg) = pending.pop_front() {
            match msg {
                AgyWorkerMsg::RunTurn {
                    request_id,
                    source,
                    state,
                    ..
                } if source.starts_with("auto_strategy:") => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.mark_error(
                        &request_id,
                        "Skipped stale auto-strategy briefing due to driver radio call".to_string(),
                    );
                    guard.bump_ui_version();
                }
                other => {
                    if selected.is_none() {
                        selected = Some(other);
                    } else {
                        kept.push_back(other);
                    }
                }
            }
        }
        *pending = kept;
        return selected;
    }

    // Only auto-strategy briefings remain: keep the single highest-priority (newest on tie).
    let mut best_msg: Option<(u8, AgyWorkerMsg)> = None;
    while let Some(msg) = pending.pop_front() {
        if let AgyWorkerMsg::RunTurn {
            ref request_id,
            ref source,
            ref state,
            ..
        } = msg
        {
            let prio = auto_strategy_source_priority(source);
            if let Some((best_prio, old_msg)) = best_msg.take() {
                if prio >= best_prio {
                    if let AgyWorkerMsg::RunTurn {
                        request_id: old_id,
                        state: old_state,
                        ..
                    } = old_msg
                    {
                        let mut guard = old_state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.mark_error(
                            &old_id,
                            "Superseded by newer/higher-priority auto-strategy briefing"
                                .to_string(),
                        );
                        guard.bump_ui_version();
                    }
                    best_msg = Some((prio, msg));
                } else {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.mark_error(
                        request_id,
                        "Superseded by higher-priority auto-strategy briefing".to_string(),
                    );
                    guard.bump_ui_version();
                    best_msg = Some((best_prio, old_msg));
                }
            } else {
                best_msg = Some((prio, msg));
            }
        } else {
            return Some(msg);
        }
    }
    best_msg.map(|(_, m)| m)
}

fn run_worker_loop(rx: mpsc::Receiver<AgyWorkerMsg>, turn_timeout: Duration) {
    let mut proc_opt: Option<ActiveAgyProcess> = None;
    let mut headless_spec: Option<AgyLaunchSpec> = None;
    let mut headless_session_id: Option<String> = None;
    let mut last_sent_style_hash: Option<u64> = None;
    let mut pending = VecDeque::new();

    while let Some(msg) = select_next_msg(&mut pending, &rx) {
        match msg {
            AgyWorkerMsg::Shutdown => {
                if let Some(p) = proc_opt.take() {
                    p.shutdown();
                }
                break;
            }
            AgyWorkerMsg::Reset { state } => {
                if let Some(p) = proc_opt.take() {
                    p.shutdown();
                }
                headless_spec = None;
                headless_session_id = None;
                last_sent_style_hash = None;
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.radio_hub.agy_status.active = false;
                guard.radio_hub.agy_status.conversation_id = None;
                guard.radio_hub.agy_status.turns_completed = 0;
                guard.radio_hub.agy_status.last_error = None;
                guard.radio_hub.active_agy_request_source = None;
                guard.bump_ui_version();
            }
            AgyWorkerMsg::RunTurn {
                request_id,
                source,
                prompt,
                compact_prompt,
                style_hash,
                cfg,
                state,
            } => {
                let desired_spec = AgyLaunchSpec::from_config(&cfg);
                let provider = desired_spec.provider;

                let turn_outcome = if provider == CliProvider::Antigravity {
                    headless_spec = None;
                    headless_session_id = None;

                    let need_restart = match proc_opt.as_mut() {
                        None => true,
                        Some(p) => p.spec != desired_spec || !p.is_alive(),
                    };
                    if need_restart {
                        last_sent_style_hash = None;
                        if let Some(old) = proc_opt.take() {
                            old.shutdown();
                        }
                        match ActiveAgyProcess::spawn(desired_spec) {
                            Ok(new_proc) => {
                                proc_opt = Some(new_proc);
                                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.radio_hub.agy_status.active = true;
                                guard.radio_hub.agy_status.last_error = None;
                                guard.bump_ui_version();
                            }
                            Err(err) => {
                                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.radio_hub.agy_status.active = false;
                                guard.radio_hub.agy_status.last_error = Some(err.clone());
                                guard.radio_hub.mark_error(&request_id, err);
                                guard.bump_ui_version();
                                continue;
                            }
                        }
                    }

                    let use_compact = !need_restart
                        && style_hash.is_some()
                        && last_sent_style_hash == style_hash
                        && compact_prompt.is_some();
                    let active_prompt = if use_compact {
                        compact_prompt.as_deref().unwrap_or(&prompt)
                    } else {
                        &prompt
                    };

                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.active_agy_request_source = Some(source.clone());
                    }

                    let proc_ref = proc_opt.as_mut().unwrap();
                    let outcome =
                        execute_stream_turn(proc_ref, active_prompt, &state, turn_timeout);

                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.active_agy_request_source = None;
                    }
                    if outcome.is_ok() {
                        last_sent_style_hash = style_hash;
                    }
                    outcome
                } else {
                    // Non-Antigravity CLI providers (Claude Code, OpenAI Codex, Gemini CLI)
                    // run per-turn headless invocations with session ID resume across the race.
                    if let Some(old) = proc_opt.take() {
                        old.shutdown();
                    }
                    if headless_spec.as_ref() != Some(&desired_spec) {
                        headless_spec = Some(desired_spec.clone());
                        headless_session_id = None;
                        last_sent_style_hash = None;
                    }
                    let use_compact = headless_session_id.is_some()
                        && style_hash.is_some()
                        && last_sent_style_hash == style_hash
                        && compact_prompt.is_some();
                    let active_prompt = if use_compact {
                        compact_prompt.as_deref().unwrap_or(&prompt)
                    } else {
                        &prompt
                    };

                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.agy_status.active = true;
                        guard.radio_hub.agy_status.last_error = None;
                        guard.radio_hub.active_agy_request_source = Some(source.clone());
                        guard.bump_ui_version();
                    }

                    let outcome = execute_headless_cli_turn(
                        &desired_spec,
                        headless_session_id.as_deref(),
                        active_prompt,
                        turn_timeout,
                    );

                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.active_agy_request_source = None;
                    }
                    if let Ok(ref turn) = outcome {
                        if let Some(ref cid) = turn.conversation_id {
                            headless_session_id = Some(cid.clone());
                        }
                        if headless_session_id.is_some() {
                            last_sent_style_hash = style_hash;
                        }
                    }
                    outcome
                };

                match turn_outcome {
                    Ok(turn) => {
                        let already_replied = {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.radio_hub.agy_status.active = true;
                            guard.radio_hub.agy_status.last_error = None;
                            if let Some(cid) = turn.conversation_id {
                                guard.radio_hub.agy_status.conversation_id = Some(cid);
                            }
                            guard.radio_hub.agy_status.turns_completed += 1;
                            let replied = guard
                                .radio_hub
                                .requests
                                .iter()
                                .rev()
                                .find(|r| r.id == request_id)
                                .is_some_and(|r| r.status == RadioRequestStatus::Replied);
                            guard.bump_ui_version();
                            replied
                        };

                        // Fallback: if the CLI agent replied in text without calling `reply_to_radio`,
                        // deliver its concise reply to F1 25 team radio automatically!
                        if !already_replied && !turn.response_text.trim().is_empty() {
                            let concise = sanitize_for_tts(&turn.response_text, 260);
                            let _ = submit_external_radio_reply(
                                &state,
                                Some(&request_id),
                                provider.responder_tag(),
                                concise,
                                Some(turn.response_text),
                                None,
                                None,
                                Vec::new(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(dead) = proc_opt.take() {
                            dead.shutdown();
                        }
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.agy_status.active = false;
                        guard.radio_hub.agy_status.last_error = Some(err.clone());
                        guard.radio_hub.mark_error(&request_id, err);
                        guard.bump_ui_version();
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyTurnResult {
    pub conversation_id: Option<String>,
    pub response_text: String,
}

fn spawn_with_stdin_timeout(
    mut cmd: Command,
    stdin_payload: &str,
    turn_timeout: Duration,
    provider_label: &str,
) -> Result<(bool, String, String), String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch {provider_label}: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload.as_bytes());
        let _ = stdin.flush();
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_handle = thread::spawn(move || -> String {
        let mut out = String::new();
        if let Some(mut s) = stdout {
            let _ = std::io::Read::read_to_string(&mut s, &mut out);
        }
        out
    });
    let stderr_handle = thread::spawn(move || -> String {
        let mut err = String::new();
        if let Some(mut s) = stderr {
            let _ = std::io::Read::read_to_string(&mut s, &mut err);
        }
        err
    });

    let deadline = Instant::now() + turn_timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{provider_label} turn timed out after {}ms.",
                        turn_timeout.as_millis()
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("Failed waiting for {provider_label}: {e}"));
            }
        }
    };

    let out_str = stdout_handle.join().unwrap_or_default();
    let err_str = stderr_handle.join().unwrap_or_default();
    Ok((status.success(), out_str, err_str))
}

/// Parse `claude -p --output-format json` stdout into session ID and assistant response text.
pub fn parse_claude_json_output(raw: &str) -> Result<AgyTurnResult, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Claude Code CLI returned empty stdout.".to_string());
    }
    let val = serde_json::from_str::<Value>(trimmed).or_else(|_| {
        // Fallback: find the last valid JSON object line if extra logs appeared.
        trimmed
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .ok_or_else(|| "Claude Code CLI stdout was not valid JSON.".to_string())
    })?;

    if val["is_error"].as_bool().unwrap_or(false) {
        let msg = val["result"]
            .as_str()
            .or_else(|| val["error"].as_str())
            .unwrap_or("Claude Code CLI reported an error");
        return Err(msg.to_string());
    }
    let conversation_id = val["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let response_text = val["result"].as_str().unwrap_or_default().to_string();
    Ok(AgyTurnResult {
        conversation_id,
        response_text,
    })
}

/// Parse `codex exec --json` JSONL event stream into thread ID and final agent message.
pub fn parse_codex_jsonl_output(raw: &str) -> Result<AgyTurnResult, String> {
    let mut thread_id: Option<String> = None;
    let mut last_message = String::new();
    let mut last_error: Option<String> = None;

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        if let Some(tid) = ev["thread_id"]
            .as_str()
            .or_else(|| ev["session_id"].as_str())
            .filter(|s| !s.is_empty())
        {
            thread_id = Some(tid.to_string());
        }
        match ev["type"].as_str().unwrap_or_default() {
            "item.completed" => {
                let item = &ev["item"];
                if matches!(
                    item["type"].as_str().unwrap_or_default(),
                    "agent_message" | "assistant_message" | "message"
                ) && let Some(txt) = item["text"]
                    .as_str()
                    .or_else(|| item["content"].as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    last_message = txt.to_string();
                }
            }
            "turn.failed" | "error" => {
                let msg = ev["error"]["message"]
                    .as_str()
                    .or_else(|| ev["message"].as_str())
                    .or_else(|| ev["error"].as_str())
                    .unwrap_or("Codex CLI turn failed");
                last_error = Some(msg.to_string());
            }
            _ => {}
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Ok(AgyTurnResult {
        conversation_id: thread_id,
        response_text: last_message,
    })
}

/// Parse `gemini --output-format json` stdout into session ID and assistant response text.
pub fn parse_gemini_json_output(raw: &str) -> Result<AgyTurnResult, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Gemini CLI returned empty stdout.".to_string());
    }
    let val = serde_json::from_str::<Value>(trimmed).or_else(|_| {
        // Fallback: extract outermost JSON object if banner text preceded it.
        if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
            && end > start
            && let Ok(parsed) = serde_json::from_str::<Value>(&trimmed[start..=end])
        {
            return Ok(parsed);
        }
        Err("Gemini CLI stdout was not valid JSON.".to_string())
    })?;

    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let msg = err["message"]
            .as_str()
            .or_else(|| err.as_str())
            .unwrap_or("Gemini CLI returned an error");
        return Err(msg.to_string());
    }
    let conversation_id = val["session_id"]
        .as_str()
        .or_else(|| val["sessionId"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let response_text = val["response"]
        .as_str()
        .or_else(|| val["result"].as_str())
        .unwrap_or_default()
        .to_string();
    Ok(AgyTurnResult {
        conversation_id,
        response_text,
    })
}

fn execute_headless_cli_turn(
    spec: &AgyLaunchSpec,
    session_id: Option<&str>,
    prompt: &str,
    turn_timeout: Duration,
) -> Result<AgyTurnResult, String> {
    let resolved_path =
        detect_cli_binary(spec.provider, &spec.cli_path).unwrap_or_else(|| spec.cli_path.clone());
    let mut cmd = Command::new(&resolved_path);

    match spec.provider {
        CliProvider::ClaudeCode => {
            cmd.args(["-p", "--output-format", "json"]);
            if let Some(sid) = session_id {
                cmd.args(["--resume", sid]);
            }
            if !spec.model.is_empty() {
                cmd.args(["--model", &spec.model]);
            }
            if !spec.effort.is_empty() {
                cmd.args(["--effort", &spec.effort]);
            }
            if spec.skip_permissions {
                cmd.arg("--dangerously-skip-permissions");
            } else {
                let allowed = format!("mcp__{}__*", spec.mcp_server_name);
                cmd.args(["--allowedTools", &allowed]);
            }
        }
        CliProvider::Codex => {
            cmd.arg("exec");
            if let Some(sid) = session_id {
                cmd.args(["resume", sid]);
            }
            cmd.args(["--json", "--skip-git-repo-check"]);
            if !spec.model.is_empty() {
                cmd.args(["--model", &spec.model]);
            }
            if !spec.effort.is_empty() {
                cmd.args(["--effort", &spec.effort]);
            }
            if spec.skip_permissions {
                cmd.arg("--dangerously-bypass-approvals-and-sandbox");
            }
            cmd.arg("-");
        }
        CliProvider::GeminiCli => {
            cmd.args(["-p", "", "--output-format", "json"]);
            if let Some(sid) = session_id {
                cmd.args(["--resume", sid]);
            }
            if !spec.model.is_empty() {
                cmd.args(["--model", &spec.model]);
            }
            if spec.skip_permissions {
                cmd.arg("--yolo");
            }
        }
        CliProvider::Antigravity => {
            return Err("Antigravity uses persistent stream-json mode".to_string());
        }
    }

    let (ok, stdout, stderr) =
        spawn_with_stdin_timeout(cmd, prompt, turn_timeout, spec.provider.label())?;
    let parsed = match spec.provider {
        CliProvider::ClaudeCode => parse_claude_json_output(&stdout),
        CliProvider::Codex => parse_codex_jsonl_output(&stdout),
        CliProvider::GeminiCli => parse_gemini_json_output(&stdout),
        CliProvider::Antigravity => unreachable!(),
    };

    match parsed {
        Ok(res) if ok || !res.response_text.trim().is_empty() => Ok(res),
        Ok(_) => Err(format!(
            "{} exited non-zero: {}",
            spec.provider.label(),
            stderr.trim()
        )),
        Err(parse_err) => {
            let err_tail = stderr.trim();
            if err_tail.is_empty() {
                Err(parse_err)
            } else {
                Err(format!("{parse_err} (stderr: {err_tail})"))
            }
        }
    }
}

fn execute_stream_turn(
    proc_ref: &mut ActiveAgyProcess,
    prompt: &str,
    state: &Arc<Mutex<AppState>>,
    turn_timeout: Duration,
) -> Result<AgyTurnResult, String> {
    let payload = json!({
        "event": "user",
        "message": { "content": prompt }
    });
    let line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    writeln!(proc_ref.stdin, "{line}")
        .and_then(|_| proc_ref.stdin.flush())
        .map_err(|e| format!("Failed writing prompt to Antigravity CLI stdin: {e}"))?;

    let deadline = Instant::now() + turn_timeout;
    let mut conv_id: Option<String> = None;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!(
                "Antigravity CLI turn timed out after {}ms.",
                turn_timeout.as_millis()
            ));
        };
        let raw_line = match proc_ref.stdout_rx.recv_timeout(remaining) {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => return Err(e),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "Antigravity CLI turn timed out after {}ms.",
                    turn_timeout.as_millis()
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let stderr_msg = proc_ref.recent_stderr();
                return Err(if stderr_msg.is_empty() {
                    "Antigravity CLI closed stdout unexpectedly before emitting result.".to_string()
                } else {
                    format!("Antigravity CLI exited early: {stderr_msg}")
                });
            }
        };

        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if let Some(cid) = ev["conversation_id"].as_str()
            && !cid.is_empty()
        {
            conv_id = Some(cid.to_string());
        }

        match ev["event"].as_str().unwrap_or_default() {
            "init" => {
                if let Some(cid) = &conv_id {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.agy_status.conversation_id = Some(cid.clone());
                    guard.bump_ui_version();
                }
            }
            "result" => {
                let res = &ev["result"];
                if let Some(cid) = res["conversation_id"].as_str()
                    && !cid.is_empty()
                {
                    conv_id = Some(cid.to_string());
                }
                let status = res["status"].as_str().unwrap_or("ERROR");
                if status == "SUCCESS" {
                    let response_text = res["response"].as_str().unwrap_or_default().to_string();
                    return Ok(AgyTurnResult {
                        conversation_id: conv_id,
                        response_text,
                    });
                }
                let err_msg = res["error"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let tail = proc_ref.recent_stderr();
                        if tail.is_empty() {
                            format!("Antigravity CLI returned status={status}")
                        } else {
                            format!("Antigravity CLI status={status}: {tail}")
                        }
                    });
                return Err(err_msg);
            }
            _ => {}
        }
    }
}

/// Build a concise, MCP-aware prompt for Antigravity CLI when triggered by F1 25 radio / MFD / auto-strategy.
pub fn build_agy_radio_prompt(
    cfg: &AddonConfig,
    request_id: &str,
    source: &str,
    driver_question: &str,
    summary: &SummaryExport,
    allow_mfd_actions: bool,
) -> String {
    let style_hint = cfg.engineer_style_instruction();
    build_agy_radio_prompt_with_context(
        cfg,
        request_id,
        source,
        driver_question,
        summary,
        allow_mfd_actions,
        &style_hint,
        None,
    )
}

/// Build an MCP-aware CLI radio prompt with an explicit persona/style instruction (full persona on
/// first turn / persona change, or 1-line continuation reminder on subsequent warm turns) and an
/// optional compact hot memory index.
#[allow(clippy::too_many_arguments)]
pub fn build_agy_radio_prompt_with_context(
    cfg: &AddonConfig,
    request_id: &str,
    source: &str,
    driver_question: &str,
    summary: &SummaryExport,
    allow_mfd_actions: bool,
    style_hint: &str,
    hot_memory_context: Option<&str>,
) -> String {
    let pos_line = match &summary.race_position {
        Some(rp) => {
            let fmt_rival = |r: &crate::tracker::RivalGapEntry| -> String {
                let name = r
                    .driver_name
                    .as_deref()
                    .map(|n| format!(" {n}"))
                    .unwrap_or_default();
                let tm = if r.is_teammate { " [TM]" } else { "" };
                let lap_d = if r.laps_delta != 0 {
                    format!(", {:+}L", r.laps_delta)
                } else {
                    String::new()
                };
                format!(
                    "P{}{}{} ({:+.2}s{}, {} age {}L, {})",
                    r.position,
                    name,
                    tm,
                    r.delta_seconds,
                    lap_d,
                    r.visual_tyre_compound.as_deref().unwrap_or("?"),
                    r.tyres_age_laps.unwrap_or(0),
                    r.pit_status
                )
            };
            let ahead: Vec<String> = rp.cars_ahead.iter().map(fmt_rival).collect();
            let behind: Vec<String> = rp.cars_behind.iter().map(fmt_rival).collect();
            let teammate_part = match &rp.teammate {
                Some(tm) => format!(" | Teammate: {}", fmt_rival(tm)),
                None => String::new(),
            };
            format!(
                "Position: P{}/{} (Lap {}, Leader +{:.2}s, Penalties {}s) | Ahead: [{}] | Behind: [{}]{}",
                rp.current_position,
                rp.total_active_cars,
                rp.current_lap_num,
                rp.delta_to_leader_s,
                rp.penalties_s,
                ahead.join("; "),
                behind.join("; "),
                teammate_part
            )
        }
        None => "Position: N/A (not on grid yet)".to_string(),
    };

    let sess_line = match &summary.session {
        Some(s) => format!(
            "Track: {} ({}) | Weather: {} ({}°C track, SC: {})",
            s.track_name, s.session_type, s.weather, s.track_temperature_c, s.safety_car_status
        ),
        None => "Track: waiting for session".to_string(),
    };

    let tyres_line = match &summary.live_tyres {
        Some(lt) => {
            let mut parts = Vec::new();
            if let Some(vis) = &lt.visual_compound {
                let comp = match &lt.actual_compound {
                    Some(act) => format!("{vis}({act})"),
                    None => vis.clone(),
                };
                match lt.age_laps {
                    Some(age) => parts.push(format!("{comp} age {age}L")),
                    None => parts.push(comp),
                }
            }
            if let Some(w) = &lt.wear_pct {
                parts.push(format!(
                    "wear FL{:.0}/FR{:.0}/RL{:.0}/RR{:.0}%",
                    w.fl, w.fr, w.rl, w.rr
                ));
            }
            if let Some(t) = &lt.inner_temp_c {
                match &lt.surface_temp_c {
                    Some(s) => parts.push(format!(
                        "core {}/{}/{}/{}°C surf {}/{}/{}/{}°C",
                        t.fl, t.fr, t.rl, t.rr, s.fl, s.fr, s.rl, s.rr
                    )),
                    None => parts.push(format!("core {}/{}/{}/{}°C", t.fl, t.fr, t.rl, t.rr)),
                }
            }
            if let Some(p) = &lt.pressure_psi {
                parts.push(format!(
                    "hot PSI {:.1}/{:.1}/{:.1}/{:.1}",
                    p.fl, p.fr, p.rl, p.rr
                ));
            }
            if parts.is_empty() {
                String::new()
            } else {
                format!(" | Tyres: {}", parts.join(" "))
            }
        }
        None => String::new(),
    };

    let tyre_sets_line = match &summary.tyre_sets {
        Some(ts) => {
            let spares: Vec<String> = ts
                .available_summary
                .iter()
                .filter(|c| c.available_unfitted > 0)
                .map(|c| {
                    format!(
                        "{}({}) {}({}new)",
                        c.visual_compound,
                        c.actual_compound,
                        c.available_unfitted,
                        c.fresh_unfitted
                    )
                })
                .collect();
            if spares.is_empty() {
                " | Spare Sets: none".to_string()
            } else {
                format!(" | Spare Sets: {}", spares.join(", "))
            }
        }
        None => String::new(),
    };

    let fuel_ers_line = match &summary.fuel_and_ers {
        Some(fe) => format!(
            " | Fuel: {:.1}/{:.1}kg ({:+.2}L rem, {}) | ERS: {:.0}% ({}, Dep {:.2}MJ)",
            fe.fuel_in_tank_kg,
            fe.fuel_capacity_kg,
            fe.fuel_remaining_laps,
            fe.fuel_mix,
            fe.ers_store_pct,
            fe.ers_deploy_mode,
            fe.ers_deployed_this_lap_mj
        ),
        None => String::new(),
    };

    let damage_line = match &summary.car_damage {
        Some(d) => format!(
            " | Damage: FLW {}% FRW {}% RW {}% FLR {}% DIF {}% SPD {}% | Faults: DRS={} ERS={} Blown={} Seized={} | PU ICE {}% GBX {}%",
            d.aero.front_left_wing_pct,
            d.aero.front_right_wing_pct,
            d.aero.rear_wing_pct,
            d.aero.floor_pct,
            d.aero.diffuser_pct,
            d.aero.sidepod_pct,
            d.faults.drs_fault,
            d.faults.ers_fault,
            d.power_unit.engine_blown,
            d.power_unit.engine_seized,
            d.power_unit.ice_wear_pct,
            d.power_unit.gearbox_damage_pct
        ),
        None => String::new(),
    };

    let action_rule = if allow_mfd_actions {
        concat!(
            "2. Action boundaries (BE ACCURATE when speaking to the driver):\n",
            "   - AUTO-APPLIED ON TRACK via `reply_to_radio` (`pit_strategy_patch`) or `execute_mfd_command`: brake bias, on/off-throttle differential, fuel mix (note: returning to the garage in Practice/Qualifying shows the saved garage preset, not on-track MFD edits).\n",
            "   - AUTO-APPLIED AT RACE PIT STOP: next pit tyre compound, Box This Lap, next pit tyre pressures (`next_tyre_pressure_psi`), and front wing `up`/`down`/`balance` (Race sessions ONLY — Practice/Qualifying has no pit-stop wing voice command).\n",
            "   - MANUAL IN GARAGE ONLY (NEVER claim these were auto-applied in-game!): `front_wing`, `rear_wing`, anti-roll bars, ride height, camber, toe, suspension, brake pressure, engine braking. Pass them via `car_setup_patch` inside `reply_to_radio` so they appear in Swofty's AI Commands tab, and explicitly tell the driver to apply them manually in the Garage Car Setup screen."
        )
    } else {
        "2. ADVISORY ONLY: Do NOT call `execute_mfd_command` and do NOT include MFD/pit-execution patches or `run_game_commands` in `reply_to_radio` — state recommendations verbally only."
    };

    let memory_section = match hot_memory_context.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ctx) => format!("\n{ctx}\n"),
        None => String::new(),
    };
    let memory_tool_rule = if cfg.race_memory_enabled {
        " Use `race_memory` (`index`/`search`/`read`/`note`) ONLY when recalling prior sessions/preferences/setup baselines or saving a durable note the driver asked to remember."
    } else {
        ""
    };

    format!(
        concat!(
            "[F1 25 In-Game Radio Call | request_id={req_id} | source={source}]\n",
            "Driver says: \"{question}\"\n",
            "Quick context: {sess_line} | {pos_line}{tyres_line}{tyre_sets_line}{fuel_ers_line}{damage_line}{memory_section}\n",
            "Instructions:\n",
            "1. Use MCP server `{mcp_srv}` tools (`get_telemetry_summary`, `get_hotlap_csv` if setup/corner diagnosis is needed) to inspect full telemetry, live tyres/hot PSI, remaining tyre sets, weather forecast, car damage/PU durability, fuel/ERS trends, and P-2..P+2 rival deltas.{memory_tool_rule}\n",
            "{action_rule}\n",
            "3. Call `reply_to_radio` with `request_id: \"{req_id}\"` to play your reply over F1 25 team radio. {style_hint}"
        ),
        req_id = request_id,
        source = source,
        question = driver_question,
        sess_line = sess_line,
        pos_line = pos_line,
        tyres_line = tyres_line,
        tyre_sets_line = tyre_sets_line,
        fuel_ers_line = fuel_ers_line,
        damage_line = damage_line,
        memory_section = memory_section,
        mcp_srv = cfg.agy_mcp_server_name,
        memory_tool_rule = memory_tool_rule,
        action_rule = action_rule,
        style_hint = style_hint,
    )
}

/// A single model option returned by a CLI agent (e.g. `agy models`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliModelOption {
    /// CLI `--model` slug (e.g. `gemini-4-hydrogen-low`).
    pub id: String,
    /// Human-readable dropdown label (e.g. `Gemini Hydrogen (Low) [gemini-4-hydrogen-low]`).
    pub label: String,
}

/// Result of detecting and verifying a local CLI agent plus enumerating its available models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliProbeResult {
    pub provider: CliProvider,
    pub executable_path: String,
    pub version: String,
    pub models: Vec<CliModelOption>,
}

fn is_existing_file(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

fn search_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if is_existing_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Auto-detect the local installation path of a CLI agent binary.
/// Checks: (1) explicit configured path, (2) system `PATH`, (3) well-known OS install folders
/// (e.g. `%LOCALAPPDATA%\agy\bin\agy.exe`, `%APPDATA%\npm\claude.cmd`, `~/.local/bin/*`).
pub fn detect_cli_binary(provider: CliProvider, configured_path: &str) -> Option<String> {
    let trimmed = configured_path.trim();
    if !trimmed.is_empty() {
        let p = Path::new(trimmed);
        if p.components().count() > 1 && is_existing_file(p) {
            return Some(trimmed.to_string());
        }
    }

    let (exe_names, extra_candidates): (Vec<&str>, Vec<PathBuf>) = match provider {
        CliProvider::Antigravity => {
            #[cfg(windows)]
            let names = vec!["agy.exe", "agy.cmd", "agy.bat", "agy"];
            #[cfg(not(windows))]
            let names = vec!["agy"];

            let mut extras = Vec::new();
            #[cfg(windows)]
            {
                if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
                    let base = PathBuf::from(local_app);
                    extras.push(base.join("agy").join("bin").join("agy.exe"));
                    extras.push(base.join("Programs").join("agy").join("agy.exe"));
                    extras.push(base.join("Programs").join("Antigravity").join("agy.exe"));
                }
                if let Some(profile) = std::env::var_os("USERPROFILE") {
                    let base = PathBuf::from(profile);
                    extras.push(base.join(".local").join("bin").join("agy.exe"));
                    extras.push(base.join(".agy").join("bin").join("agy.exe"));
                }
            }
            #[cfg(not(windows))]
            {
                if let Some(home) = std::env::var_os("HOME") {
                    let base = PathBuf::from(home);
                    extras.push(base.join(".local").join("bin").join("agy"));
                    extras.push(base.join(".agy").join("bin").join("agy"));
                }
                extras.push(PathBuf::from("/usr/local/bin/agy"));
                extras.push(PathBuf::from("/opt/homebrew/bin/agy"));
            }
            (names, extras)
        }
        CliProvider::ClaudeCode => {
            #[cfg(windows)]
            let names = vec!["claude.exe", "claude.cmd", "claude.bat", "claude"];
            #[cfg(not(windows))]
            let names = vec!["claude"];

            let mut extras = Vec::new();
            #[cfg(windows)]
            {
                if let Some(profile) = std::env::var_os("USERPROFILE") {
                    let base = PathBuf::from(profile);
                    extras.push(base.join(".local").join("bin").join("claude.exe"));
                    extras.push(base.join(".claude").join("local").join("claude.exe"));
                }
                if let Some(appdata) = std::env::var_os("APPDATA") {
                    let base = PathBuf::from(appdata);
                    extras.push(base.join("npm").join("claude.cmd"));
                    extras.push(base.join("npm").join("claude.exe"));
                }
                if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
                    let base = PathBuf::from(local_app);
                    extras.push(base.join("Programs").join("claude").join("claude.exe"));
                }
            }
            #[cfg(not(windows))]
            {
                if let Some(home) = std::env::var_os("HOME") {
                    let base = PathBuf::from(home);
                    extras.push(base.join(".local").join("bin").join("claude"));
                    extras.push(base.join(".claude").join("local").join("claude"));
                }
                extras.push(PathBuf::from("/usr/local/bin/claude"));
                extras.push(PathBuf::from("/opt/homebrew/bin/claude"));
            }
            (names, extras)
        }
        CliProvider::Codex => {
            #[cfg(windows)]
            let names = vec!["codex.exe", "codex.cmd", "codex.bat", "codex"];
            #[cfg(not(windows))]
            let names = vec!["codex"];

            let mut extras = Vec::new();
            #[cfg(windows)]
            {
                if let Some(appdata) = std::env::var_os("APPDATA") {
                    let base = PathBuf::from(appdata);
                    extras.push(base.join("npm").join("codex.cmd"));
                    extras.push(base.join("npm").join("codex.exe"));
                }
                if let Some(profile) = std::env::var_os("USERPROFILE") {
                    let base = PathBuf::from(profile);
                    extras.push(base.join(".local").join("bin").join("codex.exe"));
                    extras.push(base.join(".cargo").join("bin").join("codex.exe"));
                }
            }
            #[cfg(not(windows))]
            {
                if let Some(home) = std::env::var_os("HOME") {
                    let base = PathBuf::from(home);
                    extras.push(base.join(".local").join("bin").join("codex"));
                    extras.push(base.join(".cargo").join("bin").join("codex"));
                }
                extras.push(PathBuf::from("/usr/local/bin/codex"));
                extras.push(PathBuf::from("/opt/homebrew/bin/codex"));
            }
            (names, extras)
        }
        CliProvider::GeminiCli => {
            #[cfg(windows)]
            let names = vec!["gemini.exe", "gemini.cmd", "gemini.bat", "gemini"];
            #[cfg(not(windows))]
            let names = vec!["gemini"];

            let mut extras = Vec::new();
            #[cfg(windows)]
            {
                if let Some(appdata) = std::env::var_os("APPDATA") {
                    let base = PathBuf::from(appdata);
                    extras.push(base.join("npm").join("gemini.cmd"));
                    extras.push(base.join("npm").join("gemini.exe"));
                }
                if let Some(profile) = std::env::var_os("USERPROFILE") {
                    let base = PathBuf::from(profile);
                    extras.push(base.join(".local").join("bin").join("gemini.exe"));
                }
            }
            #[cfg(not(windows))]
            {
                if let Some(home) = std::env::var_os("HOME") {
                    let base = PathBuf::from(home);
                    extras.push(base.join(".local").join("bin").join("gemini"));
                }
                extras.push(PathBuf::from("/usr/local/bin/gemini"));
                extras.push(PathBuf::from("/opt/homebrew/bin/gemini"));
            }
            (names, extras)
        }
    };

    if !trimmed.is_empty()
        && trimmed != provider.default_executable()
        && let Some(found) = search_in_path(&[trimmed])
    {
        return Some(found.display().to_string());
    }
    if let Some(found) = search_in_path(&exe_names) {
        return Some(found.display().to_string());
    }
    for cand in extra_candidates {
        if is_existing_file(&cand) {
            return Some(cand.display().to_string());
        }
    }
    None
}

fn strip_ansi_csi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse the output of `agy models` into deduplicated dropdown options.
/// Supports both tabular output (`slug   Display Name`) and JSON array output.
pub fn parse_agy_models_output(raw: &str) -> Vec<CliModelOption> {
    let cleaned = strip_ansi_csi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // JSON fallback if a CLI version emits JSON.
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        let arr = val
            .as_array()
            .or_else(|| val["models"].as_array())
            .or_else(|| val["data"].as_array());
        if let Some(items) = arr {
            for item in items {
                let id = item
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .or_else(|| item["slug"].as_str())
                    .or_else(|| item["name"].as_str())
                    .unwrap_or_default()
                    .trim();
                if id.is_empty() || !seen.insert(id.to_string()) {
                    continue;
                }
                let display = item["label"]
                    .as_str()
                    .or_else(|| item["display_name"].as_str())
                    .or_else(|| item["displayName"].as_str())
                    .unwrap_or_default()
                    .trim();
                let label = if display.is_empty() || display == id {
                    id.to_string()
                } else {
                    format!("{display} [{id}]")
                };
                out.push(CliModelOption {
                    id: id.to_string(),
                    label,
                });
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    for line in cleaned.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('-')
            || line.starts_with('=')
            || line.starts_with('#')
        {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let slug = parts.next().unwrap_or_default().trim();
        let display = parts.next().unwrap_or_default().trim();
        if slug.is_empty()
            || matches!(
                slug.to_ascii_lowercase().as_str(),
                "model" | "models" | "id" | "slug" | "name" | "available"
            )
            || !slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
            || !slug.chars().any(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        if !seen.insert(slug.to_string()) {
            continue;
        }
        let label = if display.is_empty() || display == slug {
            slug.to_string()
        } else {
            format!("{display} [{slug}]")
        };
        out.push(CliModelOption {
            id: slug.to_string(),
            label,
        });
    }
    out
}

/// Curated fast/balanced model presets for CLIs that do not expose a `models` subcommand.
pub fn curated_cli_models(provider: CliProvider) -> Vec<CliModelOption> {
    match provider {
        CliProvider::Antigravity => Vec::new(),
        CliProvider::ClaudeCode => vec![
            CliModelOption {
                id: "haiku".to_string(),
                label: "Claude Haiku (Fastest Pit-Wall Radio) [haiku]".to_string(),
            },
            CliModelOption {
                id: "sonnet".to_string(),
                label: "Claude Sonnet (Balanced Strategy) [sonnet]".to_string(),
            },
            CliModelOption {
                id: "opus".to_string(),
                label: "Claude Opus (Deep Analysis) [opus]".to_string(),
            },
        ],
        CliProvider::Codex => vec![
            CliModelOption {
                id: "gpt-5.3-codex".to_string(),
                label: "GPT-5.3 Codex [gpt-5.3-codex]".to_string(),
            },
            CliModelOption {
                id: "gpt-5.2-codex".to_string(),
                label: "GPT-5.2 Codex [gpt-5.2-codex]".to_string(),
            },
            CliModelOption {
                id: "o4-mini".to_string(),
                label: "o4-mini (Fast) [o4-mini]".to_string(),
            },
            CliModelOption {
                id: "o3".to_string(),
                label: "o3 (Deep Reasoning) [o3]".to_string(),
            },
        ],
        CliProvider::GeminiCli => vec![
            CliModelOption {
                id: "gemini-2.5-flash".to_string(),
                label: "Gemini 2.5 Flash (Fastest Pit-Wall Radio) [gemini-2.5-flash]".to_string(),
            },
            CliModelOption {
                id: "gemini-2.5-pro".to_string(),
                label: "Gemini 2.5 Pro (Balanced Strategy) [gemini-2.5-pro]".to_string(),
            },
            CliModelOption {
                id: "gemini-3-flash-preview".to_string(),
                label: "Gemini 3 Flash Preview [gemini-3-flash-preview]".to_string(),
            },
            CliModelOption {
                id: "gemini-3-pro-preview".to_string(),
                label: "Gemini 3 Pro Preview [gemini-3-pro-preview]".to_string(),
            },
        ],
    }
}

/// Probe whether a configured CLI binary is runnable and return its version string.
pub fn probe_agy_cli(cli_path: &str) -> Result<String, String> {
    let mut cmd = Command::new(cli_path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Cannot run `{cli_path}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(if stdout.is_empty() {
            "CLI reachable".to_string()
        } else {
            stdout
        })
    } else {
        Err(if stderr.is_empty() {
            format!("`{cli_path} --version` exited with {}", output.status)
        } else {
            stderr
        })
    }
}

/// Unified CLI adapter probe:
/// 1. Auto-detects the local binary installation path if needed;
/// 2. Verifies `--version`;
/// 3. Fetches available models (`agy models` for Antigravity, curated presets for Claude/Codex/Gemini).
pub fn probe_cli_and_models(
    provider: CliProvider,
    configured_path: &str,
) -> Result<CliProbeResult, String> {
    let fallback = if configured_path.trim().is_empty() {
        provider.default_executable().to_string()
    } else {
        configured_path.trim().to_string()
    };
    let executable_path = detect_cli_binary(provider, configured_path).unwrap_or(fallback);
    let version = probe_agy_cli(&executable_path)?;

    let models = match provider {
        CliProvider::Antigravity => {
            let mut cmd = Command::new(&executable_path);
            cmd.arg("models")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let output = cmd.output().map_err(|e| {
                format!("Detected `{executable_path}` ({version}), but failed to list models: {e}")
            })?;
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !output.status.success() {
                let reason = if stderr.is_empty() {
                    format!("exited with {}", output.status)
                } else {
                    stderr
                };
                return Err(format!(
                    "Detected `{executable_path}` ({version}), but `models` query failed ({reason}). Ensure you are signed in and network/proxy is reachable."
                ));
            }
            parse_agy_models_output(&stdout)
        }
        CliProvider::ClaudeCode | CliProvider::Codex | CliProvider::GeminiCli => {
            curated_cli_models(provider)
        }
    };

    Ok(CliProbeResult {
        provider,
        executable_path,
        version,
        models,
    })
}

/// Inspection / auto-registration result for a CLI agent's MCP server + scoped tool permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliMcpStatus {
    pub provider: CliProvider,
    pub server_name: String,
    pub expected_url: String,
    pub mcp_registered: bool,
    pub registered_url: Option<String>,
    pub url_matches: bool,
    pub permissions_allowed: bool,
    pub config_files: Vec<String>,
    pub summary: String,
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    }
}

fn read_json_object_or_empty(path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    if !path.exists() {
        return Ok(serde_json::Map::new());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "Invalid JSON in {} (please fix syntax first): {e}",
            path.display()
        )
    })?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} must contain a top-level JSON object.", path.display()))
}

fn write_json_object_atomic(
    path: &Path,
    obj: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(&Value::Object(obj.clone()))
        .map_err(|e| format!("JSON serialize error: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &body).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(path, &body)
                .map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn ensure_permission_rule(settings_obj: &mut serde_json::Map<String, Value>, rule: &str) {
    let perms = settings_obj
        .entry("permissions".to_string())
        .or_insert_with(|| json!({}));
    if !perms.is_object() {
        *perms = json!({});
    }
    let perms_map = perms.as_object_mut().unwrap();
    let allow = perms_map
        .entry("allow".to_string())
        .or_insert_with(|| json!([]));
    if !allow.is_array() {
        *allow = json!([]);
    }
    let arr = allow.as_array_mut().unwrap();
    if !arr.iter().any(|v| v.as_str() == Some(rule)) {
        arr.push(Value::String(rule.to_string()));
    }
}

fn has_permission_rule(settings_obj: &serde_json::Map<String, Value>, rule: &str) -> bool {
    settings_obj
        .get("permissions")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(rule)))
}

fn extract_mcp_url_from_entry(entry: &Value) -> Option<String> {
    entry["url"]
        .as_str()
        .or_else(|| entry["serverUrl"].as_str())
        .or_else(|| entry["httpUrl"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

fn find_codex_toml_mcp_url(raw: &str, server_name: &str) -> Option<String> {
    let target_bare = format!("[mcp_servers.{server_name}]");
    let target_quoted = format!("[mcp_servers.\"{server_name}\"]");
    let mut in_section = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed == target_bare || trimmed == target_quoted;
            continue;
        }
        if in_section
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == "url"
        {
            let cleaned = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn upsert_codex_toml_mcp_server(raw: &str, server_name: &str, url: &str) -> String {
    let target_bare = format!("[mcp_servers.{server_name}]");
    let target_quoted = format!("[mcp_servers.\"{server_name}\"]");
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut found_section = false;
    let mut replaced_url = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_section && !replaced_url {
                out_lines.push(format!("url = \"{url}\""));
                replaced_url = true;
            }
            in_section = trimmed == target_bare || trimmed == target_quoted;
            if in_section {
                found_section = true;
            }
            out_lines.push(line.to_string());
            continue;
        }
        if in_section
            && let Some((k, _)) = trimmed.split_once('=')
            && k.trim() == "url"
        {
            out_lines.push(format!("url = \"{url}\""));
            replaced_url = true;
            continue;
        }
        out_lines.push(line.to_string());
    }

    if in_section && !replaced_url {
        out_lines.push(format!("url = \"{url}\""));
    }

    if !found_section {
        if !out_lines.is_empty() && !out_lines.last().is_some_and(|l| l.trim().is_empty()) {
            out_lines.push(String::new());
        }
        out_lines.push(format!("[mcp_servers.\"{server_name}\"]"));
        out_lines.push(format!("url = \"{url}\""));
    }

    let mut result = out_lines.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// Inspect whether the selected CLI agent already has this addon's MCP server & scoped permissions configured.
pub fn check_cli_mcp_status(
    provider: CliProvider,
    server_name: &str,
    mcp_port: u16,
) -> CliMcpStatus {
    let Some(home) = user_home_dir() else {
        return CliMcpStatus {
            provider,
            server_name: server_name.to_string(),
            expected_url: format!("http://127.0.0.1:{mcp_port}/mcp"),
            mcp_registered: false,
            registered_url: None,
            url_matches: false,
            permissions_allowed: false,
            config_files: Vec::new(),
            summary: "Could not resolve user home directory".to_string(),
        };
    };
    check_cli_mcp_status_in_home(provider, server_name, mcp_port, &home)
}

/// Testable variant of `check_cli_mcp_status` operating on an explicit `home_dir`.
pub fn check_cli_mcp_status_in_home(
    provider: CliProvider,
    server_name: &str,
    mcp_port: u16,
    home_dir: &Path,
) -> CliMcpStatus {
    let expected_url = format!("http://127.0.0.1:{mcp_port}/mcp");
    let mut registered_url: Option<String> = None;
    let mut permissions_allowed = false;
    let mut config_files = Vec::new();

    match provider {
        CliProvider::Antigravity => {
            let mcp_path = home_dir
                .join(".gemini")
                .join("config")
                .join("mcp_config.json");
            let settings_path = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            config_files.push(mcp_path.display().to_string());
            config_files.push(settings_path.display().to_string());

            if let Ok(obj) = read_json_object_or_empty(&mcp_path)
                && let Some(entry) = obj.get("mcpServers").and_then(|s| s.get(server_name))
            {
                registered_url = extract_mcp_url_from_entry(entry);
            }
            let rule = format!("mcp({server_name}/*)");
            if let Ok(obj) = read_json_object_or_empty(&settings_path) {
                permissions_allowed = has_permission_rule(&obj, &rule);
            }
        }
        CliProvider::ClaudeCode => {
            let mcp_path = home_dir.join(".claude.json");
            let settings_path = home_dir.join(".claude").join("settings.json");
            config_files.push(mcp_path.display().to_string());
            config_files.push(settings_path.display().to_string());

            if let Ok(obj) = read_json_object_or_empty(&mcp_path)
                && let Some(entry) = obj.get("mcpServers").and_then(|s| s.get(server_name))
            {
                registered_url = extract_mcp_url_from_entry(entry);
            }
            let rule = format!("mcp__{server_name}__*");
            if let Ok(obj) = read_json_object_or_empty(&settings_path) {
                permissions_allowed = has_permission_rule(&obj, &rule);
            }
        }
        CliProvider::Codex => {
            let toml_path = home_dir.join(".codex").join("config.toml");
            config_files.push(toml_path.display().to_string());
            if let Ok(raw) = std::fs::read_to_string(&toml_path) {
                registered_url = find_codex_toml_mcp_url(&raw, server_name);
            }
            // Codex exec uses its configured approval/sandbox policy; no separate MCP allow rule file.
            permissions_allowed = registered_url.is_some();
        }
        CliProvider::GeminiCli => {
            let settings_path = home_dir.join(".gemini").join("settings.json");
            config_files.push(settings_path.display().to_string());
            if let Ok(obj) = read_json_object_or_empty(&settings_path)
                && let Some(entry) = obj.get("mcpServers").and_then(|s| s.get(server_name))
            {
                registered_url = extract_mcp_url_from_entry(entry);
                permissions_allowed = entry["trust"].as_bool().unwrap_or(false);
            }
        }
    }

    let mcp_registered = registered_url.is_some();
    let url_matches = registered_url
        .as_deref()
        .is_some_and(|u| u.trim_end_matches('/') == expected_url);

    let summary = if mcp_registered && url_matches && permissions_allowed {
        format!("Registered & Allowed ({expected_url})")
    } else if mcp_registered && !url_matches {
        format!(
            "Registered on different URL ({} != {expected_url}) — click Auto-Register MCP to update",
            registered_url.as_deref().unwrap_or("?")
        )
    } else if mcp_registered && !permissions_allowed {
        format!("Registered ({expected_url}), scoped permissions not yet added")
    } else {
        "Not registered yet — click Auto-Register MCP & Permissions".to_string()
    };

    CliMcpStatus {
        provider,
        server_name: server_name.to_string(),
        expected_url,
        mcp_registered,
        registered_url,
        url_matches,
        permissions_allowed,
        config_files,
        summary,
    }
}

fn try_run_cli_mcp_add(
    provider: CliProvider,
    cli_path: &str,
    server_name: &str,
    expected_url: &str,
) -> Result<(), String> {
    let resolved =
        detect_cli_binary(provider, cli_path).unwrap_or_else(|| cli_path.trim().to_string());
    if resolved.is_empty() {
        return Err("CLI path is empty".to_string());
    }
    let mut cmd = Command::new(&resolved);
    match provider {
        CliProvider::Antigravity => {
            cmd.args(["mcp", "add", server_name, expected_url]);
        }
        CliProvider::ClaudeCode => {
            cmd.args([
                "mcp",
                "add",
                "--transport",
                "http",
                "--scope",
                "user",
                server_name,
                expected_url,
            ]);
        }
        CliProvider::Codex => {
            cmd.args(["mcp", "add", server_name, "--url", expected_url]);
        }
        CliProvider::GeminiCli => {
            cmd.args([
                "mcp",
                "add",
                "--transport",
                "http",
                "--scope",
                "user",
                server_name,
                expected_url,
            ]);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Failed running `{resolved} mcp add`: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("`{resolved} mcp add` exited with {}", output.status)
        } else {
            stderr
        })
    }
}

/// One-click MCP server registration + scoped tool permission merge for the active CLI provider.
/// First tries the official `<cli> mcp add ...` command (silently without console flash),
/// then safely merges the provider's user config & scoped permission file without overwriting other settings.
pub fn register_cli_mcp_and_permissions(
    provider: CliProvider,
    cli_path: &str,
    server_name: &str,
    mcp_port: u16,
) -> Result<CliMcpStatus, String> {
    let home =
        user_home_dir().ok_or_else(|| "Could not resolve user home directory.".to_string())?;
    register_cli_mcp_and_permissions_in_home(provider, Some(cli_path), server_name, mcp_port, &home)
}

/// Testable variant of `register_cli_mcp_and_permissions` operating on an explicit `home_dir`.
pub fn register_cli_mcp_and_permissions_in_home(
    provider: CliProvider,
    cli_path: Option<&str>,
    server_name: &str,
    mcp_port: u16,
    home_dir: &Path,
) -> Result<CliMcpStatus, String> {
    let srv = server_name.trim();
    if srv.is_empty() {
        return Err("MCP Server ID cannot be empty.".to_string());
    }
    let expected_url = format!("http://127.0.0.1:{mcp_port}/mcp");

    // Step 1: Best-effort invoke the CLI's native `mcp add` when a real CLI path is provided.
    if let Some(exe) = cli_path
        && !exe.trim().is_empty()
    {
        let _ = try_run_cli_mcp_add(provider, exe, srv, &expected_url);
    }

    // Step 2: Guarantee clean user config + scoped permissions via non-destructive merge.
    match provider {
        CliProvider::Antigravity => {
            let mcp_path = home_dir
                .join(".gemini")
                .join("config")
                .join("mcp_config.json");
            let mut mcp_obj = read_json_object_or_empty(&mcp_path)?;
            let servers = mcp_obj
                .entry("mcpServers".to_string())
                .or_insert_with(|| json!({}));
            if !servers.is_object() {
                *servers = json!({});
            }
            let servers_map = servers.as_object_mut().unwrap();
            let current_ok = servers_map
                .get(srv)
                .and_then(extract_mcp_url_from_entry)
                .is_some_and(|u| u.trim_end_matches('/') == expected_url);
            if !current_ok {
                servers_map.insert(srv.to_string(), json!({ "serverUrl": expected_url }));
                write_json_object_atomic(&mcp_path, &mcp_obj)?;
            }

            let settings_path = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            let mut settings_obj = read_json_object_or_empty(&settings_path)?;
            ensure_permission_rule(&mut settings_obj, &format!("mcp({srv}/*)"));
            write_json_object_atomic(&settings_path, &settings_obj)?;
        }
        CliProvider::ClaudeCode => {
            let mcp_path = home_dir.join(".claude.json");
            let mut mcp_obj = read_json_object_or_empty(&mcp_path)?;
            let servers = mcp_obj
                .entry("mcpServers".to_string())
                .or_insert_with(|| json!({}));
            if !servers.is_object() {
                *servers = json!({});
            }
            let servers_map = servers.as_object_mut().unwrap();
            let current_ok = servers_map
                .get(srv)
                .and_then(extract_mcp_url_from_entry)
                .is_some_and(|u| u.trim_end_matches('/') == expected_url);
            if !current_ok {
                servers_map.insert(
                    srv.to_string(),
                    json!({ "type": "http", "url": expected_url }),
                );
                write_json_object_atomic(&mcp_path, &mcp_obj)?;
            }

            let settings_path = home_dir.join(".claude").join("settings.json");
            let mut settings_obj = read_json_object_or_empty(&settings_path)?;
            ensure_permission_rule(&mut settings_obj, &format!("mcp__{srv}__*"));
            write_json_object_atomic(&settings_path, &settings_obj)?;
        }
        CliProvider::Codex => {
            let toml_path = home_dir.join(".codex").join("config.toml");
            let existing = if toml_path.exists() {
                std::fs::read_to_string(&toml_path)
                    .map_err(|e| format!("Failed reading {}: {e}", toml_path.display()))?
            } else {
                String::new()
            };
            let updated = upsert_codex_toml_mcp_server(&existing, srv, &expected_url);
            if let Some(parent) = toml_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
            }
            std::fs::write(&toml_path, updated)
                .map_err(|e| format!("Failed writing {}: {e}", toml_path.display()))?;
        }
        CliProvider::GeminiCli => {
            let settings_path = home_dir.join(".gemini").join("settings.json");
            let mut settings_obj = read_json_object_or_empty(&settings_path)?;
            let servers = settings_obj
                .entry("mcpServers".to_string())
                .or_insert_with(|| json!({}));
            if !servers.is_object() {
                *servers = json!({});
            }
            let servers_map = servers.as_object_mut().unwrap();
            let entry = servers_map
                .entry(srv.to_string())
                .or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            let entry_map = entry.as_object_mut().unwrap();
            entry_map.insert("httpUrl".to_string(), Value::String(expected_url.clone()));
            entry_map.insert("trust".to_string(), Value::Bool(true));
            write_json_object_atomic(&settings_path, &settings_obj)?;
        }
    }

    Ok(check_cli_mcp_status_in_home(
        provider, srv, mcp_port, home_dir,
    ))
}
