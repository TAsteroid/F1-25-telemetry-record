use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::command_bridge::{AiCommandRequest, CarSetupPatch, CommandBridge, PitStrategyPatch};
use crate::exporter::export_telemetry;
use crate::radio_hub::RadioRequestStatus;
use crate::radio_service::submit_external_radio_reply;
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
        "instructions": "F1 25 / F1 26 AI Race Engineer telemetry & team radio MCP server. Use get_telemetry_summary for track conditions, weather forecast with rain %, safety car status, active CarSetupData, stint/pit events, and recent lap summaries. Use get_hotlap_csv for the 5-10Hz corner-by-corner trace. Use get_radio_requests to read spoken driver calls from F1 25's in-game radio/MFD, and reply_to_radio to speak concise engineering answers back into F1 25's team radio (with optional car_setup_patch / pit_strategy_patch / run_game_command)."
    })
}

pub fn tools_list_payload() -> Value {
    json!({
        "tools": [
            {
                "name": "get_telemetry_summary",
                "description": "Get the active F1 25 / F1 26 session environment (track, current weather, upcoming weather forecast with rain percentages, safety car/VSC status, game pit stop window, temperatures), full CarSetupData, pit/setup change events, and recent 3-5 laps summary (lap times, S1/S2/S3, four-wheel wear & wear delta, max/avg tyre inner temp, fuel, ERS).",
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
                "description": "Get the downsampled (5-10Hz or 12-15m) single-lap CSV telemetry trace aligned by lap_distance_m with tyre/brake temps, wheel slip ratio & angle, suspension position, aero heights, driver inputs, and lateral/longitudinal G-forces.",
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
                "description": "Validate and submit an AI Race Engineer car setup and/or pit-strategy adjustment to the Swofty Launcher AI Command Bridge. Returns range validation, field-by-field diff against current CarSetupData, and engine bridge status.",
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
                            "description": "Partial car setup fields to modify (all optional): front_wing, rear_wing, on_throttle_diff_pct, off_throttle_diff_pct, front_camber, rear_camber, front_toe, rear_toe, front_suspension, rear_suspension, front_anti_roll_bar, rear_anti_roll_bar, front_ride_height, rear_ride_height, brake_pressure_pct, brake_bias_pct, engine_braking_pct, tyre_pressure_psi ({rl,rr,fl,fr}), ballast, fuel_load_kg."
                        },
                        "pit_strategy_patch": {
                            "type": "object",
                            "description": "Optional in-race pit/MFD strategy patch: next_tyre_pressure_psi ({rl,rr,fl,fr}), next_front_wing_value, target_tyre_compound, target_ers_deploy_mode (None|Medium|Hotlap|Overtake), target_fuel_mix, box_this_lap."
                        }
                    },
                    "required": ["reason"],
                    "additionalProperties": true
                }
            },
            {
                "name": "get_command_status",
                "description": "Inspect queued/staged/applied AI setup commands, exact diffs, and whether a Phase 2 Swofty Native Engine DLL bridge is connected.",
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
                "description": "Send a concise race-engineer reply directly back to F1 25's in-game team radio (synthesizes TTS WAV audio automatically if enabled) and optionally stage car_setup_patch / pit_strategy_patch or trigger a stock game command like 'Box'.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "request_id": {
                            "type": "string",
                            "description": "Optional radio request ID from get_radio_requests; omit to reply to the latest pending request or send a proactive radio call."
                        },
                        "radio_reply": {
                            "type": "string",
                            "description": "Concise spoken team radio message (<= 240 UTF-8 bytes, no newlines)."
                        },
                        "detailed_notes": {
                            "type": "string",
                            "description": "Optional detailed engineering breakdown shown in Swofty Launcher."
                        },
                        "car_setup_patch": {
                            "type": "object",
                            "description": "Optional partial CarSetupData changes to stage in AI Commands."
                        },
                        "pit_strategy_patch": {
                            "type": "object",
                            "description": "Optional pit-stop / ERS / compound strategy patch."
                        },
                        "run_game_command": {
                            "type": "string",
                            "description": "Optional F1 25 stock voice command to execute in-game (e.g. 'Box')."
                        }
                    },
                    "required": ["radio_reply"],
                    "additionalProperties": false
                }
            }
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
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let summary = guard.tracker.build_summary(&guard.config, recent_override);
            let text =
                serde_json::to_string_pretty(&summary).map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        "get_hotlap_csv" => {
            let lap_num = args
                .get("lap_number")
                .and_then(Value::as_u64)
                .map(|v| v as u8);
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
            let lap_num = args
                .get("lap_number")
                .and_then(Value::as_u64)
                .ok_or((-32602, "Missing integer lap_number".to_string()))?
                as u8;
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
            let record = guard
                .command_bridge
                .submit(req, current_setup.as_ref(), &commands_dir)
                .map_err(|e| (-32603, e))?;
            let is_err = !record.validation_errors.is_empty();
            let engine_connected = CommandBridge::is_engine_bridge_connected(&commands_dir);
            guard.bump_ui_version();
            let text = serde_json::to_string_pretty(&json!({
                "engine_bridge_connected": engine_connected,
                "command": record
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": is_err
            }))
        }
        "get_command_status" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let status = guard.command_bridge.status_export(&commands_dir);
            let text =
                serde_json::to_string_pretty(&status).map_err(|e| (-32603, e.to_string()))?;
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
            let text = serde_json::to_string_pretty(&json!({
                "radio_dll_connected": guard.radio_hub.is_dll_connected(),
                "engineer_mode": guard.config.engineer_mode.as_str(),
                "pending_count": guard.radio_hub.pending_count(),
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
            let run_game_command = args
                .get("run_game_command")
                .and_then(Value::as_str)
                .map(str::to_string);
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

            let (outbound, linked_cmd_id) = submit_external_radio_reply(
                state,
                request_id,
                "mcp",
                radio_reply,
                detailed_notes,
                car_setup_patch,
                pit_strategy_patch,
                run_game_command,
            )
            .map_err(|e| (-32602, e))?;

            let text = serde_json::to_string_pretty(&json!({
                "queued_for_in_game_radio": true,
                "outbound": outbound,
                "linked_command_id": linked_cmd_id
            }))
            .map_err(|e| (-32603, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }))
        }
        other => Err((-32602, format!("Unknown tool: {other}"))),
    }
}

fn handle_resource_read(
    params: &Value,
    state: &Arc<Mutex<AppState>>,
) -> Result<Value, (i64, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing resource uri".to_string()))?;

    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    match uri {
        "f1://telemetry/summary" => {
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
            let status = guard.command_bridge.status_export(&commands_dir);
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
