use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::command_bridge::{AiCommandRequest, CarSetupPatch, CommandBridge, PitStrategyPatch};
use crate::exporter::export_telemetry;
use crate::protocol::types::is_race_session;
use crate::radio_hub::{LiveGameActions, RadioRequestStatus};
use crate::radio_service::{execute_mfd_strategy_command, submit_external_radio_reply};
use crate::state::AppState;

const SUPPORTED_PROTOCOL_VERSIONS: [&str; 2] = ["2025-03-26", "2024-11-05"];
const SERVER_NAME: &str = "f1-25-ai-engineer-telemetry";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Handle a single MCP JSON-RPC 2.0 message against live `AppState`.
/// Returns `None` for notifications (which require no JSON-RPC reply).
pub fn handle_mcp_request(msg: &Value, state: &Arc<Mutex<AppState>>) -> Option<Value> {
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = msg.get("id").cloned();

    // JSON-RPC notifications omit `id` (or are `notifications/*`).
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_payload()),
        "tools/call" => handle_tool_call(&params, state),
        "resources/list" => Ok(resources_list_payload()),
        "resources/read" => handle_resource_read(&params, state),
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0]);
    let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        SUPPORTED_PROTOCOL_VERSIONS[0]
    };

    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false }
        },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": SERVER_VERSION
        },
        "instructions": "F1 25 / F1 26 AI Race Engineer telemetry & team radio MCP server. Use get_telemetry_summary for track conditions, weather forecast with rain %, safety car status, live_tyres (compound, age, wear, surface/inner temps, live hot pressure_psi), tyre_sets (remaining fresh/used sets & lifespan), active CarSetupData, stint/pit events, and recent lap summaries. Use get_hotlap_csv for the 5-10Hz corner-by-corner trace (including hot tyre pressures). Use get_radio_requests to read spoken driver calls from F1 25's in-game radio/MFD, and reply_to_radio to speak concise engineering answers back into F1 25's team radio (with optional car_setup_patch / pit_strategy_patch / run_game_command)."
    })
}

pub fn tools_list_payload() -> Value {
    json!({
        "tools": [
            {
                "name": "get_telemetry_summary",
                "description": "Get the active F1 25 / F1 26 session environment (track, current weather, upcoming weather forecast with rain percentages, safety car/VSC status, SC/VSC/red flag period counts, game pit stop window, temperatures), live race_position (current position, delta to leader, signed time deltas + laps_delta/result_status/driver name/tyre compound/age/pit status for P-1/P-2, P+1/P+2, AND your teammate), live_tyres (current compound, age, wear, surface/inner temps, and dynamic hot pressure_psi), tyre_sets (fitted set, compact per-compound spare fresh/used counts, and remaining sets with lifespan & lap delta vs fitted), fuel_and_ers (mix, tank/capacity kg, remaining laps, ERS %/mode/harvest/deploy/limit), car_damage (tyre wear/damage/blisters, brake damage, 6 aero surfaces, DRS/ERS faults, gearbox + 6 PU wear & blown/seized), full CarSetupData, pit/setup change events, and recent laps summary (lap times, S1/S2/S3, position/deltas, wear & wear delta, max/avg core temp, fuel_used_kg, ERS deployed/harvested/net MJ, deploy mode %).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "recent_laps": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "description": "Optional override for how many recent completed laps to return."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "get_hotlap_csv",
                "description": "Get the downsampled (5-10Hz or 12-15m) single-lap CSV telemetry trace aligned by lap_distance_m with tyre/brake temps, dynamic hot tyre pressures (tyre_psi_*), wheel slip ratio & angle, suspension position, aero heights, driver inputs, and lateral/longitudinal G-forces.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lap_number": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 255,
                            "description": "Optional specific completed lap number to retrieve; omit to get the currently selected hotlap.csv."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "list_recorded_laps",
                "description": "List all completed laps captured in the current session with lap times, S1/S2/S3, validity, compound, wear delta, and peak tyre core temperatures.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "select_hotlap",
                "description": "Select a specific recorded lap number and export it immediately as latest/hotlap.csv.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lap_number": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 255,
                            "description": "Completed lap number to export as hotlap.csv."
                        }
                    },
                    "required": ["lap_number"],
                    "additionalProperties": false
                }
            },
            {
                "name": "propose_setup_change",
                "description": "Validate and submit an AI Race Engineer car setup and/or pit-strategy adjustment to the Swofty Launcher AI Command Bridge. IMPORTANT EXECUTION BOUNDARY: (1) On-track MFD fields (brake bias, diff on/off, fuel mix) execute automatically while driving on track when native/ai_engineer_radio.dll is attached and apply_mode is not 'manual'. (2) Pit-stop fields (next pit tyre compound, next pit tyre pressures via queue_setup_step, box this lap, and Race-only next front wing adjust) apply at Race pit stops; pit-stop front-wing voice commands are skipped outside Race sessions (Practice/Qualifying/Time Trial). (3) Garage-only car_setup_patch sliders (front/rear wing, suspension, ARB, ride height, camber, toe, brake pressure, engine braking, garage tyre pressures, ballast, fuel load) CANNOT be auto-written into F1 25's Garage Car Setup screen — they are staged as MANUAL diffs in Swofty Launcher for the driver to apply in the garage. Never tell the driver garage sliders were auto-applied.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "reason": {
                            "type": "string",
                            "description": "Short engineering rationale explaining why these changes are proposed."
                        },
                        "apply_mode": {
                            "type": "string",
                            "enum": ["next_garage_or_pit", "pit_stop_only", "manual"],
                            "description": "When the adjustment is intended to take effect."
                        },
                        "car_setup_patch": {
                            "type": "object",
                            "description": "Partial car setup fields to stage (all optional). Garage-only fields (front_wing, rear_wing, front_camber, rear_camber, front_toe, rear_toe, front_suspension, rear_suspension, front_anti_roll_bar, rear_anti_roll_bar, front_ride_height, rear_ride_height, brake_pressure_pct, engine_braking_pct, tyre_pressure_psi {rl,rr,fl,fr}, ballast, fuel_load_kg) are MANUAL ONLY in F1 25's Garage Car Setup screen. On-track MFD fields (brake_bias_pct, on_throttle_diff_pct, off_throttle_diff_pct) also execute live on track unless apply_mode='manual'."
                        },
                        "pit_strategy_patch": {
                            "type": "object",
                            "description": "Optional live on-track MFD & Race pit-stop strategy patch (auto-executed in-game): brake_bias_pct (50-70), diff_on_throttle_pct (10-100), diff_off_throttle_pct (10-100), target_fuel_mix (Lean|Standard|Rich|Max), next_tyre_pressure_psi ({rl,rr,fl,fr} at pit stop), next_front_wing_value (0-50, Race pit stop only), next_front_wing_action (up|down|balance, Race pit stop only — skipped in Practice/Qualifying/Time Trial), target_tyre_compound (Soft|Medium|Hard|Inter|Wet), box_this_lap (bool), strategy_prompt_response (confirm|keep), target_ers_deploy_mode (advisory only: None|Medium|Hotlap|Overtake)."
                        }
                    },
                    "required": ["reason"],
                    "additionalProperties": true
                }
            },
            {
                "name": "execute_mfd_command",
                "description": "Directly execute live in-race F1 25 MFD and pit-stop controls via the attached Swofty Native DLL (offline single-player). Supports instant on-track MFD (brake bias, on/off-throttle differential, fuel mix), Race pit-stop setup (tyre compound Soft/Medium/Hard/Inter/Wet, Race-only front wing up/down/balance, next pit tyre pressures via Swofty queue_setup_step, box this lap), strategy prompt confirm/keep, arbitrary active F1 25 voice commands, and an optional spoken team-radio confirmation. Note: Garage Car Setup sliders cannot be edited via this tool, and pit-stop front-wing voice commands are skipped outside Race sessions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "reason": {
                            "type": "string",
                            "description": "Short rationale logged in AI Commands."
                        },
                        "target_tyre_compound": {
                            "type": "string",
                            "description": "Next pit-stop tyre compound: Soft, Medium, Hard, Inter, or Wet (Full Wets)."
                        },
                        "box_this_lap": {
                            "type": "boolean",
                            "description": "When true, calls Box This Lap in-game."
                        },
                        "next_front_wing_action": {
                            "type": "string",
                            "enum": ["up", "down", "balance"],
                            "description": "Adjust next Race pit-stop front wing via F1 25 MFD voice command (up = more downforce, down = less downforce, balance = reset). Race sessions only; skipped in Practice/Qualifying/Time Trial."
                        },
                        "next_front_wing_value": {
                            "type": "number",
                            "minimum": 0,
                            "maximum": 50,
                            "description": "Optional target numeric front wing for next Race pit stop; auto-derives up/down if next_front_wing_action is omitted. Race sessions only."
                        },
                        "next_tyre_pressure_psi": {
                            "type": "object",
                            "description": "Next pit-stop tyre pressures in PSI ({rl, rr, fl, fr}, 18-32), queued via Swofty Core queue_setup_step to apply automatically when the pit crew fits the tyres."
                        },
                        "brake_bias_pct": {
                            "type": "integer",
                            "minimum": 50,
                            "maximum": 70,
                            "description": "Instant live MFD brake bias percentage (50-70)."
                        },
                        "diff_on_throttle_pct": {
                            "type": "integer",
                            "minimum": 10,
                            "maximum": 100,
                            "description": "Instant live MFD on-throttle differential percentage (10-100)."
                        },
                        "diff_off_throttle_pct": {
                            "type": "integer",
                            "minimum": 10,
                            "maximum": 100,
                            "description": "Instant live MFD off-throttle differential percentage (10-100)."
                        },
                        "target_fuel_mix": {
                            "type": "string",
                            "enum": ["Lean", "Standard", "Rich", "Max"],
                            "description": "Instant live MFD fuel mix switch (subject to session availability)."
                        },
                        "strategy_prompt_response": {
                            "type": "string",
                            "enum": ["confirm", "keep"],
                            "description": "Respond to an active in-game engineer strategy change prompt."
                        },
                        "run_game_commands": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional additional stock F1 25 voice commands (see available_voice_commands in get_command_status)."
                        },
                        "radio_reply": {
                            "type": "string",
                            "description": "Optional concise spoken confirmation to play over F1 25 team radio (<= 240 UTF-8 bytes)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "get_command_status",
                "description": "Inspect queued/staged/applied AI setup & MFD commands, DLL execution results, live Swofty Native DLL capabilities (cars_live, fuel_mix, setup_queue), and active F1 25 voice commands.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "get_radio_requests",
                "description": "Fetch spoken driver radio questions and in-game MFD quick requests received from F1 25 (via Swofty native voice/MFD integration). Use this when the driver calls you over team radio.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "only_pending": {
                            "type": "boolean",
                            "description": "When true, return only unanswered pending radio requests."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "reply_to_radio",
                "description": "Send a concise race-engineer reply directly back to F1 25's in-game team radio (synthesizes TTS WAV audio automatically if enabled) and execute any included live MFD/Race pit-stop actions (brake bias, differential, fuel mix, tyre compound, box this lap, Race-only front wing adjust, next pit tyre pressures) or stock voice commands. IMPORTANT: Garage-only car_setup_patch fields (wings, suspension, ARB, ride height, camber, toe, brake pressure, engine braking, garage tyre pressures, ballast, fuel load) are staged as MANUAL diffs in Swofty Launcher and are NOT auto-written into F1 25's Garage Car Setup screen — clearly tell the driver to apply garage setup changes manually in the garage.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "request_id": {
                            "type": "string",
                            "description": "Optional radio request ID from get_radio_requests; omit to reply to the latest pending request or send a proactive radio call."
                        },
                        "radio_reply": {
                            "type": "string",
                            "description": "Spoken team radio message following the active engineer style (no newlines; full text goes to TTS while the in-game subtitle auto-truncates to 240 UTF-8 bytes). Accurately distinguish auto-executed on-track MFD/Race pit changes from manual-only garage setup advice."
                        },
                        "detailed_notes": {
                            "type": "string",
                            "description": "Optional detailed engineering breakdown shown in Swofty Launcher."
                        },
                        "car_setup_patch": {
                            "type": "object",
                            "description": "Optional partial CarSetupData changes to stage in AI Commands. Garage-only sliders (wings, ARB, suspension, ride height, camber, toe, brake pressure, engine braking, tyre pressures, ballast, fuel) are MANUAL ONLY in F1 25's Garage Car Setup screen; only brake_bias_pct / on_throttle_diff_pct / off_throttle_diff_pct execute live on track."
                        },
                        "pit_strategy_patch": {
                            "type": "object",
                            "description": "Optional live on-track MFD & Race pit strategy patch (auto-executed in-game): brake_bias_pct, diff_on_throttle_pct, diff_off_throttle_pct, target_fuel_mix, next_tyre_pressure_psi, next_front_wing_value (Race only), next_front_wing_action (up|down|balance, Race only), target_tyre_compound (Soft|Medium|Hard|Inter|Wet), box_this_lap, strategy_prompt_response."
                        },
                        "run_game_command": {
                            "type": "string",
                            "description": "Optional single F1 25 stock voice command (legacy; prefer run_game_commands)."
                        },
                        "run_game_commands": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional ordered list of F1 25 stock voice commands or canonical tokens (e.g. ['tyre:wet', 'wing:up', 'Box']). Note: wing:* commands are skipped outside Race sessions."
                        }
                    },
                    "required": ["radio_reply"],
                    "additionalProperties": false
                }
            },
            crate::memory::race_memory_tool_schema()
        ]
    })
}

pub fn resources_list_payload() -> Value {
    json!({
        "resources": [
            {
                "uri": "f1://telemetry/summary",
                "name": "Latest Session & Setup Summary",
                "description": "Current track/weather/forecast/safety car, CarSetupData, pit/setup history, and recent laps summary (summary.json).",
                "mimeType": "application/json"
            },
            {
                "uri": "f1://telemetry/hotlap",
                "name": "Latest Downsampled Hotlap Trace",
                "description": "Downsampled 5-10Hz corner-by-corner CSV telemetry trace (hotlap.csv).",
                "mimeType": "text/csv"
            },
            {
                "uri": "f1://commands/status",
                "name": "AI Command Bridge Status",
                "description": "Current queue of validated AI setup/strategy commands and engine bridge status.",
                "mimeType": "application/json"
            },
            {
                "uri": "f1://radio/requests",
                "name": "In-Game Driver Radio Requests",
                "description": "Spoken voice radio and MFD requests sent by the driver from inside F1 25.",
                "mimeType": "application/json"
            },
            {
                "uri": "f1://memory/index",
                "name": "Active Persona Race Memory Index",
                "description": "Directory index and entry counts for the active engineer persona's isolated local Markdown memory space.",
                "mimeType": "application/json"
            }
        ]
    })
}

fn handle_tool_call(params: &Value, state: &Arc<Mutex<AppState>>) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing tool name".to_string()))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "get_telemetry_summary" => {
            let recent_override = args
                .get("recent_laps")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.tracker.refresh_race_position_now();
            let summary = guard.tracker.build_summary(&guard.config, recent_override);
            let text =
                serde_json::to_string_pretty(&summary).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "get_hotlap_csv" => {
            let lap_num = parse_optional_u8(&args, "lap_number")?;
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let csv = match lap_num {
                Some(n) => guard.tracker.render_lap_csv(n),
                None => guard
                    .tracker
                    .render_hotlap_csv(guard.config.hotlap_selection),
            };
            match csv {
                Some(body) => Ok(json!({
                    "content": [{ "type": "text", "text": body }],
                    "isError": false
                })),
                None => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": "No completed lap trace is recorded yet. Complete at least one lap in F1 25 with UDP telemetry enabled."
                    }],
                    "isError": true
                })),
            }
        }
        "list_recorded_laps" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let laps: Vec<_> = guard
                .tracker
                .completed_laps
                .iter()
                .map(|l| &l.summary)
                .collect();
            let text = serde_json::to_string_pretty(&json!({
                "track": guard.tracker.current_track_display(),
                "total_completed_laps": laps.len(),
                "laps": laps
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "select_hotlap" => {
            let lap_num = parse_optional_u8(&args, "lap_number")?
                .ok_or((-32602, "Missing integer lap_number".to_string()))?;
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.tracker.get_lap_by_number(lap_num).is_none() {
                return Ok(json!({
                    "content": [{ "type": "text", "text": format!("Lap {lap_num} was not found in the current session.") }],
                    "isError": true
                }));
            }
            guard.tracker.selected_hotlap_override = Some(lap_num);
            let cfg = guard.config.clone();
            let data_dir = guard.data_dir.clone();
            let res = export_telemetry(&mut guard.tracker, &cfg, &data_dir, true, true, None);
            guard.bump_ui_version();
            match res {
                Ok(report) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": format!(
                            "Selected Lap {lap_num} as hotlap.csv and exported to {}.",
                            report.latest_summary_path.parent().unwrap_or(&report.export_root).display()
                        )
                    }],
                    "isError": false
                })),
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": format!("Failed to export hotlap: {err}") }],
                    "isError": true
                })),
            }
        }
        "propose_setup_change" => {
            let req: AiCommandRequest = serde_json::from_value(args)
                .map_err(|e| (-32602, format!("Invalid setup command arguments: {e}")))?;
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let current_setup = guard.tracker.car_setup.clone();
            let dll_connected = guard.radio_hub.is_dll_connected();
            let allow_live = !req.apply_mode.eq_ignore_ascii_case("manual");
            let player_idx = guard.tracker.player_car_index;
            let is_race = guard
                .tracker
                .session
                .as_ref()
                .map(|s| is_race_session(s.session_type_id));
            let record = guard
                .command_bridge
                .submit_with_bridge_hint(req, current_setup.as_ref(), &commands_dir, dll_connected)
                .map_err(|e| (-32603, e))?;
            let is_err = !record.validation_errors.is_empty();
            let mut queued_live_actions = None;
            let mut skipped_live_actions = Vec::new();
            if !is_err && allow_live {
                let mut live_actions = LiveGameActions::from_patches(
                    Some(&record.command_id),
                    record.car_setup_patch.as_ref(),
                    record.pit_strategy_patch.as_ref(),
                    current_setup.as_ref(),
                    &[],
                    true,
                );
                skipped_live_actions = live_actions.filter_for_session(is_race);
                if !live_actions.is_empty() {
                    queued_live_actions = Some(live_actions.clone());
                    guard
                        .radio_hub
                        .enqueue_live_actions(player_idx, live_actions);
                }
            }
            let manual_garage_setup_fields: Vec<&'static str> = record
                .car_setup_patch
                .as_ref()
                .map(CarSetupPatch::garage_only_field_names)
                .unwrap_or_default();
            let execution_note = build_setup_execution_note(
                queued_live_actions.is_some(),
                &manual_garage_setup_fields,
                &skipped_live_actions,
            );
            let engine_connected =
                dll_connected || CommandBridge::is_engine_bridge_connected(&commands_dir);
            guard.bump_ui_version();
            let text = serde_json::to_string_pretty(&json!({
                "engine_bridge_connected": engine_connected,
                "queued_for_in_game_execution": queued_live_actions.is_some(),
                "live_actions": queued_live_actions,
                "manual_garage_setup_fields": manual_garage_setup_fields,
                "skipped_live_actions": skipped_live_actions,
                "execution_note": execution_note,
                "command": record
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": is_err
            }))
        }
        "execute_mfd_command" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("MCP live MFD / pit strategy command")
                .to_string();
            let radio_reply = args
                .get("radio_reply")
                .and_then(Value::as_str)
                .map(str::to_string);
            let run_game_commands: Vec<String> = args
                .get("run_game_commands")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let next_tyre_pressure_psi = args
                .get("next_tyre_pressure_psi")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|e| (-32602, format!("Invalid next_tyre_pressure_psi: {e}")))?;

            let pit_patch = PitStrategyPatch {
                next_tyre_pressure_psi,
                next_front_wing_value: args
                    .get("next_front_wing_value")
                    .and_then(Value::as_f64)
                    .map(|v| v as f32),
                next_front_wing_action: args
                    .get("next_front_wing_action")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                target_tyre_compound: args
                    .get("target_tyre_compound")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                target_ers_deploy_mode: None,
                target_fuel_mix: args
                    .get("target_fuel_mix")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                brake_bias_pct: parse_optional_u8(&args, "brake_bias_pct")?,
                diff_on_throttle_pct: parse_optional_u8(&args, "diff_on_throttle_pct")?,
                diff_off_throttle_pct: parse_optional_u8(&args, "diff_off_throttle_pct")?,
                box_this_lap: args.get("box_this_lap").and_then(Value::as_bool),
                strategy_prompt_response: args
                    .get("strategy_prompt_response")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            let has_pit_fields = pit_patch.next_tyre_pressure_psi.is_some()
                || pit_patch.next_front_wing_value.is_some()
                || pit_patch.next_front_wing_action.is_some()
                || pit_patch.target_tyre_compound.is_some()
                || pit_patch.target_fuel_mix.is_some()
                || pit_patch.brake_bias_pct.is_some()
                || pit_patch.diff_on_throttle_pct.is_some()
                || pit_patch.diff_off_throttle_pct.is_some()
                || pit_patch.box_this_lap.is_some()
                || pit_patch.strategy_prompt_response.is_some();

            let (cmd_record, outbound) = execute_mfd_strategy_command(
                state,
                "mcp:execute_mfd_command",
                reason,
                if has_pit_fields {
                    Some(pit_patch)
                } else {
                    None
                },
                run_game_commands,
                radio_reply,
            )
            .map_err(|e| (-32602, e))?;

            let dll_connected = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.radio_hub.is_dll_connected()
            };
            let text = serde_json::to_string_pretty(&json!({
                "dll_connected": dll_connected,
                "queued_for_in_game_execution": true,
                "outbound": outbound,
                "command": cmd_record
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "get_command_status" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let dll_connected = guard.radio_hub.is_dll_connected();
            let status = guard
                .command_bridge
                .status_export_with_dll(&commands_dir, dll_connected);
            let hb = guard.radio_hub.dll_heartbeat.as_ref();
            let payload = json!({
                "status": status,
                "native_dll": {
                    "connected": dll_connected,
                    "dll_version": hb.map(|h| h.dll_version.as_str()).unwrap_or(""),
                    "voice_armed": hb.map(|h| h.voice_armed).unwrap_or(false),
                    "radio_available": hb.map(|h| h.radio_available).unwrap_or(false),
                    "mfd_available": hb.map(|h| h.mfd_available).unwrap_or(false),
                    "cars_live_available": hb.map(|h| h.cars_live_available).unwrap_or(false),
                    "fuel_mix_available": hb.map(|h| h.fuel_mix_available).unwrap_or(false),
                    "setup_queue_available": hb.map(|h| h.setup_queue_available).unwrap_or(false),
                    "available_voice_commands": guard.radio_hub.available_voice_commands()
                }
            });
            let text =
                serde_json::to_string_pretty(&payload).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "get_radio_requests" => {
            let only_pending = args
                .get("only_pending")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let items: Vec<_> = guard
                .radio_hub
                .requests
                .iter()
                .filter(|r| !only_pending || r.status == RadioRequestStatus::PendingMcp)
                .collect();
            let export_root = guard.config.effective_export_dir(&guard.data_dir);
            let effective_pid = guard.config.effective_persona_id().to_string();
            let (persona_display_name, style_instruction) = if guard.config.persona_cards_enabled {
                let loaded_persona = crate::memory::load_active_persona_text(
                    &export_root,
                    &effective_pid,
                    &guard.config.engineer_custom_style_prompt,
                );
                let instr = guard.config.engineer_style_instruction_with_persona(
                    loaded_persona
                        .from_file
                        .then_some(loaded_persona.text.as_str()),
                );
                (loaded_persona.display_name, instr)
            } else {
                (
                    "Default Engineer".to_string(),
                    guard.config.engineer_style_instruction(),
                )
            };
            let text = serde_json::to_string_pretty(&json!({
                "radio_dll_connected": guard.radio_hub.is_dll_connected(),
                "engineer_mode": guard.config.engineer_mode.as_str(),
                "engineer_language": guard.config.engineer_language,
                "engineer_style": guard.config.engineer_style.as_str(),
                "persona_cards_enabled": guard.config.persona_cards_enabled,
                "active_persona_id": effective_pid,
                "active_persona_name": persona_display_name,
                "engineer_custom_style_prompt": guard.config.engineer_custom_style_prompt,
                "style_instruction": style_instruction,
                "race_memory_enabled": guard.config.race_memory_enabled,
                "pending_count": guard.radio_hub.pending_count(),
                "available_voice_commands": guard.radio_hub.available_voice_commands(),
                "requests": items
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "reply_to_radio" => {
            let radio_reply = args
                .get("radio_reply")
                .and_then(Value::as_str)
                .ok_or((-32602, "Missing radio_reply string".to_string()))?
                .to_string();
            let request_id = args.get("request_id").and_then(Value::as_str);
            let detailed_notes = args
                .get("detailed_notes")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut run_game_commands: Vec<String> = args
                .get("run_game_commands")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(single) = args.get("run_game_command").and_then(Value::as_str)
                && !single.trim().is_empty()
            {
                run_game_commands.push(single.to_string());
            }
            let car_setup_patch: Option<CarSetupPatch> = args
                .get("car_setup_patch")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|e| (-32602, format!("Invalid car_setup_patch: {e}")))?;
            let pit_strategy_patch: Option<PitStrategyPatch> = args
                .get("pit_strategy_patch")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|e| (-32602, format!("Invalid pit_strategy_patch: {e}")))?;

            let manual_garage_setup_fields: Vec<&'static str> = car_setup_patch
                .as_ref()
                .map(CarSetupPatch::garage_only_field_names)
                .unwrap_or_default();

            let (outbound, linked_cmd_id) = submit_external_radio_reply(
                state,
                request_id,
                "mcp",
                radio_reply,
                detailed_notes,
                car_setup_patch,
                pit_strategy_patch,
                run_game_commands,
            )
            .map_err(|e| (-32602, e))?;

            let execution_note = build_setup_execution_note(
                !outbound.live_actions.is_empty(),
                &manual_garage_setup_fields,
                &[],
            );
            let text = serde_json::to_string_pretty(&json!({
                "queued_for_in_game_radio": true,
                "outbound": outbound,
                "linked_command_id": linked_cmd_id,
                "manual_garage_setup_fields": manual_garage_setup_fields,
                "execution_note": execution_note
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "race_memory" => {
            let (enabled, export_root, persona_id, current_track, is_en) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let track = guard
                    .tracker
                    .session
                    .as_ref()
                    .map(|_| guard.tracker.current_track_display());
                (
                    guard.config.race_memory_enabled,
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.effective_persona_id().to_string(),
                    track,
                    guard.config.engineer_language == "en",
                )
            };
            if !enabled {
                return Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": "Race memory is currently disabled in Settings (race_memory_enabled=false)."
                    }],
                    "isError": true
                }));
            }
            match crate::memory::execute_race_memory_tool(
                &export_root,
                &persona_id,
                current_track.as_deref(),
                &args,
                is_en,
            ) {
                Ok(val) => {
                    let text =
                        serde_json::to_string_pretty(&val).map_err(|e| (-32603, e.to_string()))?;
                    Ok(json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    }))
                }
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": err }],
                    "isError": true
                })),
            }
        }
        other => Err((-32602, format!("Unknown tool: {other}"))),
    }
}

fn build_setup_execution_note(
    has_live_actions: bool,
    manual_garage_fields: &[&str],
    skipped_live_actions: &[String],
) -> String {
    let mut parts = Vec::new();
    if has_live_actions {
        parts.push(
            "Live on-track MFD / Race pit-stop actions were queued for automatic in-game execution via ai_engineer_radio.dll."
                .to_string(),
        );
    }
    if !manual_garage_fields.is_empty() {
        parts.push(format!(
            "Garage-only Car Setup fields [{}] CANNOT be auto-written to F1 25's Garage Car Setup screen; they are staged in Swofty Launcher AI Commands for manual adjustment in the garage.",
            manual_garage_fields.join(", ")
        ));
    }
    if !skipped_live_actions.is_empty() {
        parts.push(skipped_live_actions.join(" "));
    }
    if parts.is_empty() {
        "No live in-game MFD or garage setup actions were queued.".to_string()
    } else {
        parts.join(" ")
    }
}

fn parse_optional_u8(args: &Value, key: &str) -> Result<Option<u8>, (i64, String)> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(n) = val.as_u64() else {
        return Err((
            -32602,
            format!("Parameter '{key}' must be an integer in 0..=255"),
        ));
    };
    u8::try_from(n).map(Some).map_err(|_| {
        (
            -32602,
            format!("Parameter '{key}'={n} is out of range 0..=255"),
        )
    })
}

fn handle_resource_read(
    params: &Value,
    state: &Arc<Mutex<AppState>>,
) -> Result<Value, (i64, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing resource uri".to_string()))?;

    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    match uri {
        "f1://telemetry/summary" => {
            guard.tracker.refresh_race_position_now();
            let summary = guard.tracker.build_summary(&guard.config, None);
            let text =
                serde_json::to_string_pretty(&summary).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }))
        }
        "f1://telemetry/hotlap" => {
            let text = guard
                .tracker
                .render_hotlap_csv(guard.config.hotlap_selection)
                .unwrap_or_default();
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "text/csv",
                    "text": text
                }]
            }))
        }
        "f1://commands/status" => {
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let status = guard
                .command_bridge
                .status_export_with_dll(&commands_dir, guard.radio_hub.is_dll_connected());
            let text =
                serde_json::to_string_pretty(&status).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }))
        }
        "f1://radio/requests" => {
            let text = serde_json::to_string_pretty(&json!({
                "radio_dll_connected": guard.radio_hub.is_dll_connected(),
                "requests": guard.radio_hub.requests
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }))
        }
        "f1://memory/index" => {
            let export_root = guard.config.effective_export_dir(&guard.data_dir);
            let persona_id = guard.config.effective_persona_id().to_string();
            let track = guard
                .tracker
                .session
                .as_ref()
                .map(|_| guard.tracker.current_track_display());
            let is_en = guard.config.engineer_language == "en";
            drop(guard);
            let idx = crate::memory::execute_race_memory_tool(
                &export_root,
                &persona_id,
                track.as_deref(),
                &json!({ "action": "index" }),
                is_en,
            )
            .map_err(|e| (-32603, e))?;
            let text = serde_json::to_string_pretty(&idx).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }))
        }
        _ => Err((-32002, format!("Resource not found: {uri}"))),
    }
}

/// Run as a standalone stdio MCP server (`f1-ai-engineer-helper --mcp --api-url ... --export-dir ...`).
/// Proxies requests to the live Swofty plugin HTTP `/mcp` endpoint, falling back to reading exported
/// files directly from `export_dir` if Swofty Launcher is not currently running.
pub fn run_stdio_mcp_bridge(api_url: &str, fallback_export_dir: Option<&Path>) {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // Try live Swofty plugin HTTP MCP endpoint first.
        match post_mcp_http(api_url, trimmed) {
            Ok(Some(reply_body)) => {
                let _ = writeln!(out, "{reply_body}");
                let _ = out.flush();
                continue;
            }
            Ok(None) => {
                // Notification accepted (HTTP 202), no stdout response.
                continue;
            }
            Err(_) => {
                // Fallback when Swofty Launcher is offline.
                if let Some(reply) = handle_offline_stdio_fallback(&msg, fallback_export_dir) {
                    let _ = writeln!(out, "{reply}");
                    let _ = out.flush();
                }
            }
        }
    }
}

fn post_mcp_http(api_url: &str, json_body: &str) -> Result<Option<String>, String> {
    let stripped = api_url
        .trim()
        .strip_prefix("http://")
        .unwrap_or(api_url.trim());
    let host_port = stripped.split('/').next().unwrap_or("127.0.0.1:20779");

    let mut stream = TcpStream::connect(host_port).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&raw);
    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
        return Err("malformed HTTP response".to_string());
    };
    let status_line = headers.lines().next().unwrap_or_default();
    if status_line.contains(" 202 ") || body.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(body.trim().to_string()))
}

fn handle_offline_stdio_fallback(msg: &Value, export_dir: Option<&Path>) -> Option<Value> {
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = msg.get("id")?.clone();
    if method.starts_with("notifications/") {
        return None;
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_payload()),
        "resources/list" => Ok(resources_list_payload()),
        "tools/call" => handle_offline_tool_call(&params, export_dir),
        "resources/read" => handle_offline_resource_read(&params, export_dir),
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn handle_offline_tool_call(
    params: &Value,
    export_dir: Option<&Path>,
) -> Result<Value, (i64, String)> {
    let Some(dir) = export_dir else {
        return Ok(json!({
            "content": [{
                "type": "text",
                "text": "Swofty Launcher plugin is offline and no --export-dir fallback was configured."
            }],
            "isError": true
        }));
    };
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing tool name".to_string()))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "get_telemetry_summary" => {
            match std::fs::read_to_string(dir.join("latest").join("summary.json")) {
                Ok(text) => {
                    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }))
                }
                Err(e) => Ok(json!({
                    "content": [{ "type": "text", "text": format!("Offline fallback could not read latest/summary.json: {e}") }],
                    "isError": true
                })),
            }
        }
        "get_hotlap_csv" => match std::fs::read_to_string(dir.join("latest").join("hotlap.csv")) {
            Ok(text) => {
                Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }))
            }
            Err(e) => Ok(json!({
                "content": [{ "type": "text", "text": format!("Offline fallback could not read latest/hotlap.csv: {e}") }],
                "isError": true
            })),
        },
        "propose_setup_change" => {
            let req: AiCommandRequest = serde_json::from_value(args)
                .map_err(|e| (-32602, format!("Invalid command arguments: {e}")))?;
            let commands_dir = dir.join("commands");
            let mut bridge = CommandBridge::new();
            bridge.load_existing_queue(&commands_dir);
            let record = bridge
                .submit(req, None, &commands_dir)
                .map_err(|e| (-32603, e))?;
            let is_err = !record.validation_errors.is_empty();
            let text = serde_json::to_string_pretty(&json!({
                "offline_mode": true,
                "engine_bridge_connected": false,
                "command": record
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_err }))
        }
        "get_command_status" => {
            match std::fs::read_to_string(dir.join("commands").join("command_status.json")) {
                Ok(text) => {
                    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }))
                }
                Err(_) => Ok(json!({
                    "content": [{ "type": "text", "text": "{\"pending_count\":0,\"commands\":[],\"engine_bridge_connected\":false}" }],
                    "isError": false
                })),
            }
        }
        "race_memory" => {
            match crate::memory::execute_race_memory_tool(
                dir,
                crate::memory::DEFAULT_PERSONA_ID,
                None,
                &args,
                false,
            ) {
                Ok(val) => {
                    let text =
                        serde_json::to_string_pretty(&val).map_err(|e| (-32603, e.to_string()))?;
                    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }))
                }
                Err(err) => {
                    Ok(json!({ "content": [{ "type": "text", "text": err }], "isError": true }))
                }
            }
        }
        _ => Ok(json!({
            "content": [{
                "type": "text",
                "text": format!("Tool '{name}' requires Swofty Launcher to be running.")
            }],
            "isError": true
        })),
    }
}

fn handle_offline_resource_read(
    params: &Value,
    export_dir: Option<&Path>,
) -> Result<Value, (i64, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing resource uri".to_string()))?;
    let dir = export_dir.ok_or((
        -32002,
        "Plugin offline and no --export-dir provided".to_string(),
    ))?;

    if uri == "f1://memory/index" {
        let idx = crate::memory::execute_race_memory_tool(
            dir,
            crate::memory::DEFAULT_PERSONA_ID,
            None,
            &json!({ "action": "index" }),
            false,
        )
        .map_err(|e| (-32002, e))?;
        let text = serde_json::to_string_pretty(&idx).map_err(|e| (-32603, e.to_string()))?;
        return Ok(json!({
            "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }]
        }));
    }

    let (path, mime) = match uri {
        "f1://telemetry/summary" => (dir.join("latest").join("summary.json"), "application/json"),
        "f1://telemetry/hotlap" => (dir.join("latest").join("hotlap.csv"), "text/csv"),
        "f1://commands/status" => (
            dir.join("commands").join("command_status.json"),
            "application/json",
        ),
        _ => return Err((-32002, format!("Resource not found: {uri}"))),
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| (-32002, format!("Failed to read {}: {e}", path.display())))?;
    Ok(json!({
        "contents": [{ "uri": uri, "mimeType": mime, "text": text }]
    }))
}
