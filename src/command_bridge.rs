use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::exporter::atomic_write_file;
use crate::protocol::types::CarSetupSnapshot;
use crate::state::AppState;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WheelPatch {
    pub rl: Option<f32>,
    pub rr: Option<f32>,
    pub fl: Option<f32>,
    pub fr: Option<f32>,
}

/// Partial patch against `PacketCarSetupData`. Only specified fields are validated and changed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CarSetupPatch {
    pub front_wing: Option<u8>,
    pub rear_wing: Option<u8>,
    pub on_throttle_diff_pct: Option<u8>,
    pub off_throttle_diff_pct: Option<u8>,
    pub front_camber: Option<f32>,
    pub rear_camber: Option<f32>,
    pub front_toe: Option<f32>,
    pub rear_toe: Option<f32>,
    pub front_suspension: Option<u8>,
    pub rear_suspension: Option<u8>,
    pub front_anti_roll_bar: Option<u8>,
    pub rear_anti_roll_bar: Option<u8>,
    pub front_ride_height: Option<u8>,
    pub rear_ride_height: Option<u8>,
    pub brake_pressure_pct: Option<u8>,
    pub brake_bias_pct: Option<u8>,
    pub engine_braking_pct: Option<u8>,
    pub tyre_pressure_psi: Option<WheelPatch>,
    pub ballast: Option<u8>,
    pub fuel_load_kg: Option<f32>,
}

impl CarSetupPatch {
    /// List garage-only fields that CANNOT be written into F1 25's Garage Car Setup screen automatically.
    pub fn garage_only_field_names(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.front_wing.is_some() {
            out.push("front_wing");
        }
        if self.rear_wing.is_some() {
            out.push("rear_wing");
        }
        if self.front_camber.is_some() {
            out.push("front_camber");
        }
        if self.rear_camber.is_some() {
            out.push("rear_camber");
        }
        if self.front_toe.is_some() {
            out.push("front_toe");
        }
        if self.rear_toe.is_some() {
            out.push("rear_toe");
        }
        if self.front_suspension.is_some() {
            out.push("front_suspension");
        }
        if self.rear_suspension.is_some() {
            out.push("rear_suspension");
        }
        if self.front_anti_roll_bar.is_some() {
            out.push("front_anti_roll_bar");
        }
        if self.rear_anti_roll_bar.is_some() {
            out.push("rear_anti_roll_bar");
        }
        if self.front_ride_height.is_some() {
            out.push("front_ride_height");
        }
        if self.rear_ride_height.is_some() {
            out.push("rear_ride_height");
        }
        if self.brake_pressure_pct.is_some() {
            out.push("brake_pressure_pct");
        }
        if self.engine_braking_pct.is_some() {
            out.push("engine_braking_pct");
        }
        if self.tyre_pressure_psi.is_some() {
            out.push("tyre_pressure_psi");
        }
        if self.ballast.is_some() {
            out.push("ballast");
        }
        if self.fuel_load_kg.is_some() {
            out.push("fuel_load_kg");
        }
        out
    }

    /// Returns true if any garage-only fields (not live-executable via MFD/pit APIs) are specified.
    pub fn has_garage_only_fields(&self) -> bool {
        !self.garage_only_field_names().is_empty()
    }
}

/// Execution category for a `SetupDiffItem` displayed in the Swofty AI Commands tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffCategory {
    /// Executed automatically in-game by `ai_engineer_radio.dll` (on-track MFD or pit-stop queue).
    LiveMfdOrPit,
    /// Must be adjusted manually by the player in F1 25's Garage Car Setup screen.
    GarageManual,
    /// Driver steering-wheel / advisory recommendation (e.g. ERS deploy mode).
    Advisory,
}

/// Classify a diff item into Live MFD/Pit (auto), Garage Setup (manual), or Advisory.
pub fn classify_diff_field(field: &str, apply_mode: &str) -> DiffCategory {
    if field == "pit.target_ers_deploy_mode" {
        return DiffCategory::Advisory;
    }
    if field.starts_with("mfd.") || field.starts_with("pit.") {
        return DiffCategory::LiveMfdOrPit;
    }
    if !apply_mode.eq_ignore_ascii_case("manual")
        && matches!(
            field,
            "brake_bias_pct" | "on_throttle_diff_pct" | "off_throttle_diff_pct"
        )
    {
        return DiffCategory::LiveMfdOrPit;
    }
    DiffCategory::GarageManual
}

/// Partial pit-stop and MFD strategy patch intended for in-race adjustments.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PitStrategyPatch {
    pub next_tyre_pressure_psi: Option<WheelPatch>,
    pub next_front_wing_value: Option<f32>,
    /// Explicit front-wing pit adjustment action: `"up"`, `"down"`, or `"balance"`.
    #[serde(default)]
    pub next_front_wing_action: Option<String>,
    pub target_tyre_compound: Option<String>,
    pub target_ers_deploy_mode: Option<String>,
    pub target_fuel_mix: Option<String>,
    /// Instant live MFD brake bias percentage (50..70).
    #[serde(default)]
    pub brake_bias_pct: Option<u8>,
    /// Instant live MFD on-throttle differential percentage (10..100).
    #[serde(default)]
    pub diff_on_throttle_pct: Option<u8>,
    /// Instant live MFD off-throttle differential percentage (10..100).
    #[serde(default)]
    pub diff_off_throttle_pct: Option<u8>,
    pub box_this_lap: Option<bool>,
    /// Respond to the game engineer's strategy change prompt: `"confirm"` or `"keep"`.
    #[serde(default)]
    pub strategy_prompt_response: Option<String>,
}

/// Incoming AI Race Engineer command (from MCP `propose_setup_change`, REST, or `pending_setup.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiCommandRequest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub command_id: Option<String>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub created_at_utc: Option<String>,
    #[serde(default = "default_apply_mode")]
    pub apply_mode: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub car_setup_patch: Option<CarSetupPatch>,
    #[serde(default)]
    pub pit_strategy_patch: Option<PitStrategyPatch>,
}

fn default_schema_version() -> u32 {
    1
}

fn default_source() -> String {
    "ai-race-engineer".to_string()
}

fn default_apply_mode() -> String {
    "next_garage_or_pit".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupDiffItem {
    pub field: String,
    pub current_value: String,
    pub proposed_value: String,
    pub delta: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    /// Validated and staged for manual application or future Swofty Native Engine DLL consumption.
    StagedManualOrDll,
    /// Validated and queued while the Swofty Native Engine DLL bridge is actively connected.
    QueuedForEngineBridge,
    /// Marked applied (by user confirmation in UI or by the Native Engine DLL).
    Applied,
    /// Rejected due to validation errors or user dismissal.
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedAiCommand {
    pub command_id: String,
    pub source: String,
    pub created_at_utc: String,
    pub received_at_utc: String,
    pub apply_mode: String,
    pub reason: String,
    pub status: CommandStatus,
    pub validation_errors: Vec<String>,
    pub diffs: Vec<SetupDiffItem>,
    #[serde(default)]
    pub execution_results: Vec<String>,
    pub car_setup_patch: Option<CarSetupPatch>,
    pub pit_strategy_patch: Option<PitStrategyPatch>,
}

/// Optional heartbeat written by a Phase 2 Swofty Native C++ Engine DLL to signal live write capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineBridgeHeartbeat {
    pub dll_version: String,
    pub updated_at_utc: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandBridgeStatusExport {
    pub schema_version: u32,
    pub updated_at_utc: String,
    pub engine_bridge_connected: bool,
    pub engine_bridge_note: String,
    pub pending_count: usize,
    pub commands: Vec<QueuedAiCommand>,
}

#[derive(Debug, Default)]
pub struct CommandBridge {
    pub commands: Vec<QueuedAiCommand>,
    last_pending_file_hash: Option<u64>,
    next_seq: u64,
}

impl CommandBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_existing_queue(&mut self, commands_dir: &Path) {
        let queue_path = commands_dir.join("command_queue.json");
        if let Ok(bytes) = std::fs::read(queue_path)
            && let Ok(existing) = serde_json::from_slice::<Vec<QueuedAiCommand>>(&bytes)
        {
            self.commands = existing;
            self.next_seq = self.commands.len() as u64;
        }
    }

    pub fn is_engine_bridge_connected(commands_dir: &Path) -> bool {
        let hb_path = commands_dir.join("engine_bridge_heartbeat.json");
        let Ok(bytes) = std::fs::read(hb_path) else {
            return false;
        };
        let Ok(hb) = serde_json::from_slice::<EngineBridgeHeartbeat>(&bytes) else {
            return false;
        };
        let Ok(ts) = DateTime::parse_from_rfc3339(&hb.updated_at_utc) else {
            return false;
        };
        let age = Utc::now().signed_duration_since(ts.with_timezone(&Utc));
        age.num_seconds().abs() <= 15
    }

    pub fn submit(
        &mut self,
        req: AiCommandRequest,
        current_setup: Option<&CarSetupSnapshot>,
        commands_dir: &Path,
    ) -> Result<QueuedAiCommand, String> {
        let engine_connected = Self::is_engine_bridge_connected(commands_dir);
        self.submit_with_bridge_hint(req, current_setup, commands_dir, engine_connected)
    }

    pub fn submit_with_bridge_hint(
        &mut self,
        req: AiCommandRequest,
        current_setup: Option<&CarSetupSnapshot>,
        commands_dir: &Path,
        dll_connected: bool,
    ) -> Result<QueuedAiCommand, String> {
        self.next_seq += 1;
        let now = Utc::now();
        let errors = validate_command(&req);
        let diffs = compute_diffs(&req, current_setup);
        let command_id = req
            .command_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("ai-{}-{:03}", now.format("%Y%m%d%H%M%S"), self.next_seq));
        let engine_connected = dll_connected || Self::is_engine_bridge_connected(commands_dir);

        let status = if !errors.is_empty() {
            CommandStatus::Rejected
        } else if engine_connected {
            CommandStatus::QueuedForEngineBridge
        } else {
            CommandStatus::StagedManualOrDll
        };

        let record = QueuedAiCommand {
            command_id,
            source: req.source,
            created_at_utc: req.created_at_utc.unwrap_or_else(|| now.to_rfc3339()),
            received_at_utc: now.to_rfc3339(),
            apply_mode: req.apply_mode,
            reason: req.reason,
            status,
            validation_errors: errors,
            diffs,
            execution_results: Vec::new(),
            car_setup_patch: req.car_setup_patch,
            pit_strategy_patch: req.pit_strategy_patch,
        };

        self.commands.push(record.clone());
        if self.commands.len() > 30 {
            let drain = self.commands.len() - 30;
            self.commands.drain(..drain);
        }

        self.persist(commands_dir)?;
        Ok(record)
    }

    /// Record execution feedback sent back by `native/ai_engineer_radio.dll`.
    /// Marks the command `Applied` when all live actions succeeded and no garage-only setup fields remain.
    pub fn record_execution_result(
        &mut self,
        command_id: &str,
        results: Vec<String>,
        all_ok: bool,
        commands_dir: &Path,
    ) -> Result<bool, String> {
        let mut found = false;
        for cmd in &mut self.commands {
            if cmd.command_id == command_id {
                cmd.execution_results.extend(results.clone());
                let has_garage_only = cmd
                    .car_setup_patch
                    .as_ref()
                    .is_some_and(CarSetupPatch::has_garage_only_fields);
                if all_ok && !has_garage_only {
                    cmd.status = CommandStatus::Applied;
                }
                found = true;
            }
        }
        if found {
            self.persist(commands_dir)?;
        }
        Ok(found)
    }

    pub fn mark_applied(&mut self, command_id: &str, commands_dir: &Path) -> Result<bool, String> {
        let mut changed = false;
        for cmd in &mut self.commands {
            if cmd.command_id == command_id {
                cmd.status = CommandStatus::Applied;
                changed = true;
            }
        }
        if changed {
            self.persist(commands_dir)?;
        }
        Ok(changed)
    }

    pub fn mark_all_applied(&mut self, commands_dir: &Path) -> Result<usize, String> {
        let mut count = 0;
        for cmd in &mut self.commands {
            if matches!(
                cmd.status,
                CommandStatus::StagedManualOrDll | CommandStatus::QueuedForEngineBridge
            ) {
                cmd.status = CommandStatus::Applied;
                count += 1;
            }
        }
        if count > 0 {
            self.persist(commands_dir)?;
        }
        Ok(count)
    }

    pub fn clear(&mut self, commands_dir: &Path) -> Result<(), String> {
        self.commands.clear();
        self.last_pending_file_hash = None;
        self.persist(commands_dir)
    }

    pub fn status_export(&self, commands_dir: &Path) -> CommandBridgeStatusExport {
        self.status_export_with_dll(commands_dir, false)
    }

    pub fn status_export_with_dll(
        &self,
        commands_dir: &Path,
        dll_connected: bool,
    ) -> CommandBridgeStatusExport {
        let engine_connected = dll_connected || Self::is_engine_bridge_connected(commands_dir);
        let pending_count = self
            .commands
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    CommandStatus::StagedManualOrDll | CommandStatus::QueuedForEngineBridge
                )
            })
            .count();

        let note = if dll_connected {
            "Swofty Native DLL (ai_engineer_radio.dll) is connected and executing live MFD, pit tyre/wing/pressure, and radio commands.".to_string()
        } else if engine_connected {
            "Phase 2 Swofty Native Engine DLL bridge is connected and consuming command_queue.json."
                .to_string()
        } else {
            "Launcher-only mode (no Native Engine DLL attached). Validated commands are staged with exact diffs in the Swofty UI and written to commands/command_queue.json for manual apply or future Phase 2 DLL consumption.".to_string()
        };

        CommandBridgeStatusExport {
            schema_version: 1,
            updated_at_utc: Utc::now().to_rfc3339(),
            engine_bridge_connected: engine_connected,
            engine_bridge_note: note,
            pending_count,
            commands: self.commands.clone(),
        }
    }

    pub fn persist(&self, commands_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(commands_dir).map_err(|e| {
            format!(
                "failed to create commands dir {}: {e}",
                commands_dir.display()
            )
        })?;
        let queue_bytes = serde_json::to_vec_pretty(&self.commands).map_err(|e| e.to_string())?;
        atomic_write_file(&commands_dir.join("command_queue.json"), &queue_bytes)?;

        let status = self.status_export(commands_dir);
        let status_bytes = serde_json::to_vec_pretty(&status).map_err(|e| e.to_string())?;
        atomic_write_file(&commands_dir.join("command_status.json"), &status_bytes)?;
        Ok(())
    }
}

/// Poll `<export_dir>/commands/pending_setup.json`. Returns `Ok(true)` if a new command was ingested.
pub fn poll_pending_command_file(state: &mut AppState) -> Result<bool, String> {
    let commands_dir = state.config.commands_dir(&state.data_dir);
    let pending_path = commands_dir.join("pending_setup.json");
    let Ok(bytes) = std::fs::read(&pending_path) else {
        return Ok(false);
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(false);
    }

    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let content_hash = hasher.finish();
    if state.command_bridge.last_pending_file_hash == Some(content_hash) {
        return Ok(false);
    }
    state.command_bridge.last_pending_file_hash = Some(content_hash);

    let req: AiCommandRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(err) => {
            let bad = AiCommandRequest {
                schema_version: 1,
                command_id: None,
                source: "pending_setup.json".to_string(),
                created_at_utc: None,
                apply_mode: "manual".to_string(),
                reason: format!("Invalid JSON in pending_setup.json: {err}"),
                car_setup_patch: None,
                pit_strategy_patch: None,
            };
            let _ =
                state
                    .command_bridge
                    .submit(bad, state.tracker.car_setup.as_ref(), &commands_dir);
            return Ok(true);
        }
    };

    let dll_connected = state.radio_hub.is_dll_connected();
    let current_setup = state.tracker.car_setup.clone();
    let player_idx = state.tracker.player_car_index;
    let is_race = state
        .tracker
        .session
        .as_ref()
        .map(|s| crate::protocol::types::is_race_session(s.session_type_id));
    let allow_live = !req.apply_mode.eq_ignore_ascii_case("manual");
    let record = state.command_bridge.submit_with_bridge_hint(
        req,
        current_setup.as_ref(),
        &commands_dir,
        dll_connected,
    )?;
    if record.validation_errors.is_empty() && allow_live {
        let mut live_actions = crate::radio_hub::LiveGameActions::from_patches(
            Some(&record.command_id),
            record.car_setup_patch.as_ref(),
            record.pit_strategy_patch.as_ref(),
            current_setup.as_ref(),
            &[],
            true,
        );
        let _ = live_actions.filter_for_session(is_race);
        if !live_actions.is_empty() {
            state
                .radio_hub
                .enqueue_live_actions(player_idx, live_actions);
        }
    }
    Ok(true)
}

pub fn validate_command(req: &AiCommandRequest) -> Vec<String> {
    let mut errors = Vec::new();
    if req.car_setup_patch.is_none() && req.pit_strategy_patch.is_none() {
        errors.push(
            "Command must contain at least one of car_setup_patch or pit_strategy_patch."
                .to_string(),
        );
    }

    if let Some(s) = &req.car_setup_patch {
        check_u8("front_wing", s.front_wing, 0, 50, &mut errors);
        check_u8("rear_wing", s.rear_wing, 0, 50, &mut errors);
        check_u8(
            "on_throttle_diff_pct",
            s.on_throttle_diff_pct,
            10,
            100,
            &mut errors,
        );
        check_u8(
            "off_throttle_diff_pct",
            s.off_throttle_diff_pct,
            10,
            100,
            &mut errors,
        );
        check_f32("front_camber", s.front_camber, -4.5, 0.0, &mut errors);
        check_f32("rear_camber", s.rear_camber, -3.0, 0.0, &mut errors);
        check_f32("front_toe", s.front_toe, -0.5, 0.5, &mut errors);
        check_f32("rear_toe", s.rear_toe, -0.5, 0.5, &mut errors);
        check_u8("front_suspension", s.front_suspension, 1, 41, &mut errors);
        check_u8("rear_suspension", s.rear_suspension, 1, 41, &mut errors);
        check_u8(
            "front_anti_roll_bar",
            s.front_anti_roll_bar,
            1,
            41,
            &mut errors,
        );
        check_u8(
            "rear_anti_roll_bar",
            s.rear_anti_roll_bar,
            1,
            41,
            &mut errors,
        );
        check_u8("front_ride_height", s.front_ride_height, 1, 60, &mut errors);
        check_u8("rear_ride_height", s.rear_ride_height, 1, 60, &mut errors);
        check_u8(
            "brake_pressure_pct",
            s.brake_pressure_pct,
            80,
            100,
            &mut errors,
        );
        check_u8("brake_bias_pct", s.brake_bias_pct, 50, 70, &mut errors);
        check_u8(
            "engine_braking_pct",
            s.engine_braking_pct,
            50,
            100,
            &mut errors,
        );
        check_u8("ballast", s.ballast, 0, 50, &mut errors);
        check_f32("fuel_load_kg", s.fuel_load_kg, 0.0, 115.0, &mut errors);
        if let Some(tp) = &s.tyre_pressure_psi {
            check_wheel_psi("tyre_pressure_psi", tp, &mut errors);
        }
    }

    if let Some(p) = &req.pit_strategy_patch {
        if let Some(tp) = &p.next_tyre_pressure_psi {
            check_wheel_psi("next_tyre_pressure_psi", tp, &mut errors);
        }
        check_f32(
            "next_front_wing_value",
            p.next_front_wing_value,
            0.0,
            50.0,
            &mut errors,
        );
        if let Some(action) = &p.next_front_wing_action
            && crate::radio_hub::normalize_wing_action_token(action).is_none()
        {
            errors.push(format!(
                "next_front_wing_action '{action}' must be one of up, down, balance (or increase, decrease, more, less, balanced, reset, default, +, -)"
            ));
        }
        if let Some(comp) = &p.target_tyre_compound
            && crate::radio_hub::normalize_tyre_compound_token(comp).is_none()
        {
            errors.push(format!(
                "target_tyre_compound '{comp}' must be one of Soft, Medium, Hard, Inter, Wet"
            ));
        }
        check_u8("pit.brake_bias_pct", p.brake_bias_pct, 50, 70, &mut errors);
        check_u8(
            "pit.diff_on_throttle_pct",
            p.diff_on_throttle_pct,
            10,
            100,
            &mut errors,
        );
        check_u8(
            "pit.diff_off_throttle_pct",
            p.diff_off_throttle_pct,
            10,
            100,
            &mut errors,
        );
        if let Some(mode) = &p.target_ers_deploy_mode {
            let lower = mode.to_ascii_lowercase();
            if !matches!(lower.as_str(), "none" | "medium" | "hotlap" | "overtake") {
                errors.push(format!(
                    "target_ers_deploy_mode '{mode}' must be one of None, Medium, Hotlap, Overtake"
                ));
            }
        }
        if let Some(mix) = &p.target_fuel_mix {
            let lower = mix.trim().to_ascii_lowercase();
            if !matches!(lower.as_str(), "lean" | "standard" | "rich" | "max") {
                errors.push(format!(
                    "target_fuel_mix '{mix}' must be one of Lean, Standard, Rich, Max"
                ));
            }
        }
        if let Some(resp) = &p.strategy_prompt_response {
            let lower = resp.trim().to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "confirm" | "keep" | "confirm_change" | "keep_current"
            ) {
                errors.push(format!(
                    "strategy_prompt_response '{resp}' must be one of confirm, keep"
                ));
            }
        }
    }

    errors
}

fn check_u8(name: &str, val: Option<u8>, min: u8, max: u8, errors: &mut Vec<String>) {
    if let Some(v) = val
        && (v < min || v > max)
    {
        errors.push(format!("{name}={v} out of valid range [{min}, {max}]"));
    }
}

fn check_f32(name: &str, val: Option<f32>, min: f32, max: f32, errors: &mut Vec<String>) {
    if let Some(v) = val
        && (!v.is_finite() || v < min || v > max)
    {
        errors.push(format!("{name}={v} out of valid range [{min}, {max}]"));
    }
}

fn check_wheel_psi(prefix: &str, tp: &WheelPatch, errors: &mut Vec<String>) {
    check_f32(&format!("{prefix}.rl"), tp.rl, 18.0, 32.0, errors);
    check_f32(&format!("{prefix}.rr"), tp.rr, 18.0, 32.0, errors);
    check_f32(&format!("{prefix}.fl"), tp.fl, 18.0, 32.0, errors);
    check_f32(&format!("{prefix}.fr"), tp.fr, 18.0, 32.0, errors);
}

pub fn compute_diffs(
    req: &AiCommandRequest,
    current: Option<&CarSetupSnapshot>,
) -> Vec<SetupDiffItem> {
    let mut diffs = Vec::new();
    let pit_has_bb = req
        .pit_strategy_patch
        .as_ref()
        .is_some_and(|p| p.brake_bias_pct.is_some());
    let pit_has_diff_on = req
        .pit_strategy_patch
        .as_ref()
        .is_some_and(|p| p.diff_on_throttle_pct.is_some());
    let pit_has_diff_off = req
        .pit_strategy_patch
        .as_ref()
        .is_some_and(|p| p.diff_off_throttle_pct.is_some());

    if let Some(s) = &req.car_setup_patch {
        push_u8_diff(
            &mut diffs,
            "front_wing",
            current.map(|c| c.front_wing),
            s.front_wing,
        );
        push_u8_diff(
            &mut diffs,
            "rear_wing",
            current.map(|c| c.rear_wing),
            s.rear_wing,
        );
        if !pit_has_diff_on {
            push_u8_diff(
                &mut diffs,
                "on_throttle_diff_pct",
                current.map(|c| c.on_throttle_diff_pct),
                s.on_throttle_diff_pct,
            );
        }
        if !pit_has_diff_off {
            push_u8_diff(
                &mut diffs,
                "off_throttle_diff_pct",
                current.map(|c| c.off_throttle_diff_pct),
                s.off_throttle_diff_pct,
            );
        }
        push_f32_diff(
            &mut diffs,
            "front_camber",
            current.map(|c| c.front_camber),
            s.front_camber,
            2,
        );
        push_f32_diff(
            &mut diffs,
            "rear_camber",
            current.map(|c| c.rear_camber),
            s.rear_camber,
            2,
        );
        push_f32_diff(
            &mut diffs,
            "front_toe",
            current.map(|c| c.front_toe),
            s.front_toe,
            2,
        );
        push_f32_diff(
            &mut diffs,
            "rear_toe",
            current.map(|c| c.rear_toe),
            s.rear_toe,
            2,
        );
        push_u8_diff(
            &mut diffs,
            "front_suspension",
            current.map(|c| c.front_suspension),
            s.front_suspension,
        );
        push_u8_diff(
            &mut diffs,
            "rear_suspension",
            current.map(|c| c.rear_suspension),
            s.rear_suspension,
        );
        push_u8_diff(
            &mut diffs,
            "front_anti_roll_bar",
            current.map(|c| c.front_anti_roll_bar),
            s.front_anti_roll_bar,
        );
        push_u8_diff(
            &mut diffs,
            "rear_anti_roll_bar",
            current.map(|c| c.rear_anti_roll_bar),
            s.rear_anti_roll_bar,
        );
        push_u8_diff(
            &mut diffs,
            "front_ride_height",
            current.map(|c| c.front_ride_height),
            s.front_ride_height,
        );
        push_u8_diff(
            &mut diffs,
            "rear_ride_height",
            current.map(|c| c.rear_ride_height),
            s.rear_ride_height,
        );
        push_u8_diff(
            &mut diffs,
            "brake_pressure_pct",
            current.map(|c| c.brake_pressure_pct),
            s.brake_pressure_pct,
        );
        if !pit_has_bb {
            push_u8_diff(
                &mut diffs,
                "brake_bias_pct",
                current.map(|c| c.brake_bias_pct),
                s.brake_bias_pct,
            );
        }
        push_u8_diff(
            &mut diffs,
            "engine_braking_pct",
            current.map(|c| c.engine_braking_pct),
            s.engine_braking_pct,
        );
        if let Some(tp) = &s.tyre_pressure_psi {
            push_f32_diff(
                &mut diffs,
                "tyre_pressure_psi.rl",
                current.map(|c| c.tyre_pressure_psi.rl),
                tp.rl,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "tyre_pressure_psi.rr",
                current.map(|c| c.tyre_pressure_psi.rr),
                tp.rr,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "tyre_pressure_psi.fl",
                current.map(|c| c.tyre_pressure_psi.fl),
                tp.fl,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "tyre_pressure_psi.fr",
                current.map(|c| c.tyre_pressure_psi.fr),
                tp.fr,
                1,
            );
        }
        push_u8_diff(&mut diffs, "ballast", current.map(|c| c.ballast), s.ballast);
        push_f32_diff(
            &mut diffs,
            "fuel_load_kg",
            current.map(|c| c.fuel_load_kg),
            s.fuel_load_kg,
            1,
        );
    }

    if let Some(p) = &req.pit_strategy_patch {
        if let Some(tp) = &p.next_tyre_pressure_psi {
            push_f32_diff(
                &mut diffs,
                "pit.next_tyre_pressure_psi.rl",
                current.map(|c| c.tyre_pressure_psi.rl),
                tp.rl,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "pit.next_tyre_pressure_psi.rr",
                current.map(|c| c.tyre_pressure_psi.rr),
                tp.rr,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "pit.next_tyre_pressure_psi.fl",
                current.map(|c| c.tyre_pressure_psi.fl),
                tp.fl,
                1,
            );
            push_f32_diff(
                &mut diffs,
                "pit.next_tyre_pressure_psi.fr",
                current.map(|c| c.tyre_pressure_psi.fr),
                tp.fr,
                1,
            );
        }
        push_f32_diff(
            &mut diffs,
            "pit.next_front_wing_value",
            current.map(|c| c.next_front_wing_value),
            p.next_front_wing_value,
            1,
        );
        if let Some(action) = &p.next_front_wing_action {
            diffs.push(SetupDiffItem {
                field: "pit.next_front_wing_action".to_string(),
                current_value: "-".to_string(),
                proposed_value: action.clone(),
                delta: "mfd".to_string(),
            });
        }
        push_u8_diff(
            &mut diffs,
            "mfd.brake_bias_pct",
            current.map(|c| c.brake_bias_pct),
            p.brake_bias_pct,
        );
        push_u8_diff(
            &mut diffs,
            "mfd.diff_on_throttle_pct",
            current.map(|c| c.on_throttle_diff_pct),
            p.diff_on_throttle_pct,
        );
        push_u8_diff(
            &mut diffs,
            "mfd.diff_off_throttle_pct",
            current.map(|c| c.off_throttle_diff_pct),
            p.diff_off_throttle_pct,
        );
        if let Some(c) = &p.target_tyre_compound {
            diffs.push(SetupDiffItem {
                field: "pit.target_tyre_compound".to_string(),
                current_value: "-".to_string(),
                proposed_value: c.clone(),
                delta: "set".to_string(),
            });
        }
        if let Some(m) = &p.target_ers_deploy_mode {
            diffs.push(SetupDiffItem {
                field: "pit.target_ers_deploy_mode".to_string(),
                current_value: "-".to_string(),
                proposed_value: m.clone(),
                delta: "set".to_string(),
            });
        }
        if let Some(f) = &p.target_fuel_mix {
            diffs.push(SetupDiffItem {
                field: "mfd.target_fuel_mix".to_string(),
                current_value: "-".to_string(),
                proposed_value: f.clone(),
                delta: "set".to_string(),
            });
        }
        if let Some(box_now) = p.box_this_lap {
            diffs.push(SetupDiffItem {
                field: "pit.box_this_lap".to_string(),
                current_value: "-".to_string(),
                proposed_value: box_now.to_string(),
                delta: "set".to_string(),
            });
        }
        if let Some(resp) = &p.strategy_prompt_response {
            diffs.push(SetupDiffItem {
                field: "pit.strategy_prompt_response".to_string(),
                current_value: "-".to_string(),
                proposed_value: resp.clone(),
                delta: "voice".to_string(),
            });
        }
    }

    diffs
}

fn push_u8_diff(
    diffs: &mut Vec<SetupDiffItem>,
    field: &str,
    current: Option<u8>,
    proposed: Option<u8>,
) {
    let Some(prop) = proposed else {
        return;
    };
    let (cur_str, delta_str) = match current {
        Some(cur) => {
            let d = prop as i16 - cur as i16;
            let sign = if d > 0 { "+" } else { "" };
            (cur.to_string(), format!("{sign}{d}"))
        }
        None => ("unknown".to_string(), "set".to_string()),
    };
    diffs.push(SetupDiffItem {
        field: field.to_string(),
        current_value: cur_str,
        proposed_value: prop.to_string(),
        delta: delta_str,
    });
}

fn push_f32_diff(
    diffs: &mut Vec<SetupDiffItem>,
    field: &str,
    current: Option<f32>,
    proposed: Option<f32>,
    decimals: usize,
) {
    let Some(prop) = proposed else {
        return;
    };
    let (cur_str, delta_str) = match current {
        Some(cur) => {
            let d = prop - cur;
            let sign = if d > 0.0 { "+" } else { "" };
            (format!("{cur:.decimals$}"), format!("{sign}{d:.decimals$}"))
        }
        None => ("unknown".to_string(), "set".to_string()),
    };
    diffs.push(SetupDiffItem {
        field: field.to_string(),
        current_value: cur_str,
        proposed_value: format!("{prop:.decimals$}"),
        delta: delta_str,
    });
}
