use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::AddonConfig;
use crate::radio_hub::{RadioRequestStatus, sanitize_for_radio};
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
    cli_path: String,
    model: String,
    effort: String,
    skip_permissions: bool,
}

impl AgyLaunchSpec {
    fn from_config(cfg: &AddonConfig) -> Self {
        Self {
            cli_path: cfg.agy_cli_path.clone(),
            model: cfg.agy_model.clone(),
            effort: cfg.agy_effort.clone(),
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
        let mut cmd = Command::new(&spec.cli_path);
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
                "Failed to launch Antigravity CLI '{}': {e}. Ensure `agy` is installed and signed in.",
                spec.cli_path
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
                cfg,
                state,
            } => {
                let desired_spec = AgyLaunchSpec::from_config(&cfg);
                let need_restart = match proc_opt.as_mut() {
                    None => true,
                    Some(p) => p.spec != desired_spec || !p.is_alive(),
                };
                if need_restart {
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

                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.active_agy_request_source = Some(source.clone());
                }

                let proc_ref = proc_opt.as_mut().unwrap();
                let turn_outcome = execute_stream_turn(proc_ref, &prompt, &state, turn_timeout);

                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.active_agy_request_source = None;
                }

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

                        // Fallback: if Antigravity replied in text without calling `reply_to_radio`,
                        // deliver its concise reply to F1 25 team radio automatically!
                        if !already_replied && !turn.response_text.trim().is_empty() {
                            let concise = sanitize_for_radio(&turn.response_text);
                            let _ = submit_external_radio_reply(
                                &state,
                                Some(&request_id),
                                "agy-cli",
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

struct AgyTurnResult {
    conversation_id: Option<String>,
    response_text: String,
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
    let lang_hint = if cfg.engineer_language == "en" {
        "Reply in concise English F1 race-engineer radio style (<= 220 bytes)."
    } else {
        "请用简明专业的中文 F1 比赛工程师电台口吻回复（<= 60 汉字，适合游戏内语音播报）。"
    };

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
        "2. If the driver asks for any in-race MFD / pit-stop action (e.g. Full Wets / Inter / Soft / Medium / Hard tyres, Box this lap, front wing up/down/balance, next pit tyre pressures, brake bias, differential, fuel mix), execute it immediately using `execute_mfd_command` or `reply_to_radio`."
    } else {
        "2. ADVISORY ONLY: Do NOT call `execute_mfd_command` and do NOT include MFD/pit-execution patches or `run_game_commands` in `reply_to_radio` — state recommendations verbally only."
    };

    format!(
        concat!(
            "[F1 25 In-Game Radio Call | request_id={req_id} | source={source}]\n",
            "Driver says: \"{question}\"\n",
            "Quick context: {sess_line} | {pos_line}{tyres_line}{tyre_sets_line}{fuel_ers_line}{damage_line}\n\n",
            "Instructions:\n",
            "1. Use MCP server `{mcp_srv}` tools (`get_telemetry_summary`, `get_hotlap_csv` if setup/corner diagnosis is needed) to inspect full telemetry, live tyres/hot PSI, remaining tyre sets, weather forecast, car damage/PU durability, fuel/ERS trends, and P-2..P+2 rival deltas.\n",
            "{action_rule}\n",
            "3. Call `reply_to_radio` with `request_id: \"{req_id}\"` to play your concise reply over F1 25 team radio. {lang_hint}"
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
        mcp_srv = cfg.agy_mcp_server_name,
        action_rule = action_rule,
        lang_hint = lang_hint,
    )
}

/// Probe whether the configured `agy` CLI binary is runnable and return its version string.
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
            "agy CLI reachable".to_string()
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
