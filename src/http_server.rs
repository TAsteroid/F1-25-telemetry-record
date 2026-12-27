use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::command_bridge::{AiCommandRequest, CarSetupPatch, CommandBridge, PitStrategyPatch};
use crate::config::SttProvider;
use crate::mcp::handle_mcp_request;
use crate::radio_hub::LiveGameActions;
use crate::radio_service::{
    submit_external_radio_reply, submit_radio_audio_question, submit_radio_question,
};
use crate::state::AppState;
use crate::voice_io::{
    start_mic_recording, stop_mic_and_transcribe_detailed, stop_mic_capture_wav,
};

const MAX_HTTP_CONNS: usize = 64;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Localhost-only HTTP/1.1 server hosting Streamable HTTP MCP (`/mcp`), SSE (`/api/v1/events`),
/// REST `/api/v1/*`, and the in-game Native Radio DLL bridge (`/api/v1/radio/*`).
pub struct HttpMcpServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HttpMcpServer {
    pub fn start(state: Arc<Mutex<AppState>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("f1-mcp-http-server".to_string())
            .spawn(move || run_http_loop(state, stop_flag))
            .ok();
        Self { stop, handle }
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_http_loop(state: Arc<Mutex<AppState>>, stop: Arc<AtomicBool>) {
    let mut active_port: Option<u16> = None;
    let mut listener: Option<TcpListener> = None;
    let active_conns = Arc::new(AtomicUsize::new(0));

    while !stop.load(Ordering::Relaxed) {
        let (enabled, desired_port) = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.config.mcp_http_enabled, guard.config.mcp_http_port)
        };

        if !enabled {
            if listener.is_some() || active_port.is_some() {
                listener = None;
                active_port = None;
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.mcp_bound_port = None;
                guard.mcp_error = None;
                guard.bump_ui_version();
            }
            thread::sleep(Duration::from_millis(250));
            continue;
        }

        if active_port != Some(desired_port) || listener.is_none() {
            listener = None;
            active_port = Some(desired_port);
            match TcpListener::bind(("127.0.0.1", desired_port)) {
                Ok(l) => {
                    let _ = l.set_nonblocking(true);
                    listener = Some(l);
                    write_port_hint(desired_port);
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.mcp_bound_port = Some(desired_port);
                    guard.mcp_error = None;
                    guard.bump_ui_version();
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.mcp_bound_port = None;
                    guard.mcp_error =
                        Some(format!("Failed to bind 127.0.0.1:{desired_port}: {err}"));
                    guard.bump_ui_version();
                    thread::sleep(Duration::from_millis(800));
                    continue;
                }
            }
        }

        let Some(ref l) = listener else {
            continue;
        };

        match l.accept() {
            Ok((mut stream, _addr)) => {
                if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_CONNS {
                    active_conns.fetch_sub(1, Ordering::AcqRel);
                    send_json(
                        &mut stream,
                        "503 Service Unavailable",
                        &json!({ "error": "Too many concurrent HTTP connections" }),
                    );
                    continue;
                }
                let conn_guard = ConnGuard(Arc::clone(&active_conns));
                let st = Arc::clone(&state);
                let stop_c = Arc::clone(&stop);
                let _ = thread::Builder::new()
                    .name("f1-mcp-conn".to_string())
                    .spawn(move || {
                        let _guard = conn_guard;
                        handle_connection(stream, st, stop_c);
                    });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Write `radio/api_port.txt` relative to the installed addon directory (`<addon>/bin/helper.exe`)
/// only when `swofty.json` is present there, avoiding polluting arbitrary working directories/tests.
fn write_port_hint(port: u16) {
    let Some(addon_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent()?.parent().map(std::path::Path::to_path_buf))
    else {
        return;
    };
    if !addon_dir.join("swofty.json").is_file() {
        return;
    }
    let dir = addon_dir.join("radio");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("api_port.txt"), port.to_string());
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end;

    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let full_target = parts.next()?;
    let (path, query) = full_target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (full_target.to_string(), String::new()));

    let mut content_length: usize = 0;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    if content_length > MAX_HTTP_BODY_BYTES {
        return None;
    }

    let body_start = header_end + 4;
    let body = if is_chunked {
        let mut raw = buf[body_start..].to_vec();
        loop {
            if let Some(decoded) = try_decode_chunked(&raw)? {
                break decoded;
            }
            if raw.len() > MAX_HTTP_BODY_BYTES {
                return None;
            }
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    } else {
        let mut fixed = buf[body_start..].to_vec();
        while fixed.len() < content_length {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            fixed.extend_from_slice(&chunk[..n]);
        }
        fixed.truncate(content_length);
        fixed
    };

    Some(ParsedHttpRequest {
        method,
        path,
        query,
        body,
    })
}

/// Returns:
/// - `Some(Some(decoded))` when full chunked payload including terminating `0\r\n...\r\n` arrived
/// - `Some(None)` when more bytes are still needed
/// - `None` when the chunk framing is malformed
fn try_decode_chunked(raw: &[u8]) -> Option<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Some(None);
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_crlf]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        pos += rel_crlf + 2;
        if size == 0 {
            if raw.len() >= pos + 2 && &raw[pos..pos + 2] == b"\r\n" {
                return Some(Some(out));
            }
            // Optional trailing headers terminated by `\r\n\r\n`.
            if raw[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(Some(out));
            }
            return Some(None);
        }
        if out.len().saturating_add(size) > MAX_HTTP_BODY_BYTES {
            return None;
        }
        if raw.len() < pos + size + 2 {
            return Some(None);
        }
        if &raw[pos + size..pos + size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[derive(Deserialize)]
struct RadioReplyBody {
    #[serde(default)]
    request_id: Option<String>,
    radio_reply: String,
    #[serde(default)]
    detailed_notes: Option<String>,
    #[serde(default)]
    car_setup_patch: Option<CarSetupPatch>,
    #[serde(default)]
    pit_strategy_patch: Option<PitStrategyPatch>,
    #[serde(default)]
    run_game_command: Option<String>,
    #[serde(default)]
    run_game_commands: Vec<String>,
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<AppState>>, stop: Arc<AtomicBool>) {
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };

    if req.method == "OPTIONS" {
        send_response(&mut stream, "204 No Content", "text/plain", b"");
        return;
    }

    if req.method == "GET"
        && let Some(clip_id) = req.path.strip_prefix("/api/v1/radio/clip/")
    {
        let clip = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.radio_hub.get_clip(clip_id).map(|b| b.to_vec())
        };
        match clip {
            Some(wav) => send_response(&mut stream, "200 OK", "audio/wav", &wav),
            None => send_json(
                &mut stream,
                "404 Not Found",
                &json!({ "error": "clip not found" }),
            ),
        }
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/mcp") => {
            let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Parse error: invalid JSON" }
                });
                send_json(&mut stream, "400 Bad Request", &err);
                return;
            };
            match handle_mcp_request(&msg, &state) {
                Some(reply) => send_json(&mut stream, "200 OK", &reply),
                None => send_response(&mut stream, "202 Accepted", "application/json", b""),
            }
        }
        ("GET", "/mcp") => {
            send_json(
                &mut stream,
                "405 Method Not Allowed",
                &json!({ "error": "Use POST /mcp for Streamable HTTP MCP JSON-RPC requests." }),
            );
        }
        ("GET", "/api/v1/events") => {
            serve_sse_stream(stream, state, stop);
        }
        ("GET", "/api/v1/health") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let dll_connected = guard.radio_hub.is_dll_connected();
            let payload = json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "udp_port": guard.udp_bound_port,
                "udp_error": guard.udp_error,
                "mcp_port": guard.mcp_bound_port,
                "engineer_mode": guard.config.engineer_mode.as_str(),
                "radio_dll_connected": dll_connected,
                "agy_cli": guard.radio_hub.agy_status,
                "packets_received": guard.tracker.packets_received,
                "completed_laps": guard.tracker.completed_laps.len(),
                "engine_bridge_connected": dll_connected || CommandBridge::is_engine_bridge_connected(&commands_dir),
                "export_dir": guard.config.effective_export_dir(&guard.data_dir)
            });
            send_json(&mut stream, "200 OK", &payload);
        }
        ("GET", "/api/v1/summary") => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.tracker.refresh_race_position_now();
            let summary = guard.tracker.build_summary(&guard.config, None);
            let body = serde_json::to_vec_pretty(&summary).unwrap_or_default();
            send_response(&mut stream, "200 OK", "application/json", &body);
        }
        ("GET", "/api/v1/hotlap") => {
            let lap_num = parse_query_u8(&req.query, "lap");
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let csv = match lap_num {
                Some(n) => guard.tracker.render_lap_csv(n),
                None => guard
                    .tracker
                    .render_hotlap_csv(guard.config.hotlap_selection),
            };
            match csv {
                Some(text) => send_response(
                    &mut stream,
                    "200 OK",
                    "text/csv; charset=utf-8",
                    text.as_bytes(),
                ),
                None => send_json(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "error": "No completed lap trace recorded yet." }),
                ),
            }
        }
        ("GET", "/api/v1/laps") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let laps: Vec<_> = guard
                .tracker
                .completed_laps
                .iter()
                .map(|l| &l.summary)
                .collect();
            send_json(&mut stream, "200 OK", &json!({ "laps": laps }));
        }
        ("GET", "/api/v1/commands/status") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let status = guard
                .command_bridge
                .status_export_with_dll(&commands_dir, guard.radio_hub.is_dll_connected());
            let body = serde_json::to_vec_pretty(&status).unwrap_or_default();
            send_response(&mut stream, "200 OK", "application/json", &body);
        }
        ("POST", "/api/v1/commands") => {
            let Ok(cmd_req) = serde_json::from_slice::<AiCommandRequest>(&req.body) else {
                send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": "Invalid JSON body for AI command." }),
                );
                return;
            };
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let current_setup = guard.tracker.car_setup.clone();
            let dll_connected = guard.radio_hub.is_dll_connected();
            let allow_live = !cmd_req.apply_mode.eq_ignore_ascii_case("manual");
            let player_idx = guard.tracker.player_car_index;
            let is_race = guard
                .tracker
                .session
                .as_ref()
                .map(|s| crate::protocol::types::is_race_session(s.session_type_id));
            match guard.command_bridge.submit_with_bridge_hint(
                cmd_req,
                current_setup.as_ref(),
                &commands_dir,
                dll_connected,
            ) {
                Ok(record) => {
                    if record.validation_errors.is_empty() && allow_live {
                        let mut live_actions = LiveGameActions::from_patches(
                            Some(&record.command_id),
                            record.car_setup_patch.as_ref(),
                            record.pit_strategy_patch.as_ref(),
                            current_setup.as_ref(),
                            &[],
                            true,
                        );
                        let _ = live_actions.filter_for_session(is_race);
                        if !live_actions.is_empty() {
                            guard
                                .radio_hub
                                .enqueue_live_actions(player_idx, live_actions);
                        }
                    }
                    guard.bump_ui_version();
                    let status = if record.validation_errors.is_empty() {
                        "200 OK"
                    } else {
                        "422 Unprocessable Entity"
                    };
                    let body = serde_json::to_vec_pretty(&record).unwrap_or_default();
                    send_response(&mut stream, status, "application/json", &body);
                }
                Err(err) => {
                    send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "error": err }),
                    );
                }
            }
        }
        ("POST", "/api/v1/radio/heartbeat") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let available_voice_commands: Vec<String> = body["available_voice_commands"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.radio_hub.record_heartbeat(
                body["dll_version"]
                    .as_str()
                    .unwrap_or(env!("CARGO_PKG_VERSION"))
                    .to_string(),
                body["voice_armed"].as_bool().unwrap_or(false),
                body["radio_available"].as_bool().unwrap_or(false),
                body["mfd_available"].as_bool().unwrap_or(false),
                body["cars_live_available"].as_bool().unwrap_or(false),
                body["fuel_mix_available"].as_bool().unwrap_or(false),
                body["setup_queue_available"].as_bool().unwrap_or(false),
                available_voice_commands,
            );
            let mute_stock = guard.config.mute_stock_engineer_radio;
            guard.bump_ui_version();
            send_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "mute_stock_engineer_radio": mute_stock
                }),
            );
        }
        ("POST", "/api/v1/radio/action_result") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let command_id = body["command_id"].as_str().unwrap_or_default().to_string();
            let all_ok = body["all_ok"].as_bool().unwrap_or(false);
            let results: Vec<String> = body["results"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if !command_id.is_empty() {
                let commands_dir = guard.config.commands_dir(&guard.data_dir);
                let _ = guard.command_bridge.record_execution_result(
                    &command_id,
                    results.clone(),
                    all_ok,
                    &commands_dir,
                );
            }
            guard.radio_hub.broadcast_sse(
                "mfd_action_result",
                &json!({
                    "command_id": command_id,
                    "all_ok": all_ok,
                    "results": results,
                }),
            );
            guard.bump_ui_version();
            send_json(&mut stream, "200 OK", &json!({ "ok": true }));
        }
        ("POST", "/api/v1/radio/listen") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let listening = body["listening"].as_bool().unwrap_or(false);
            let (cfg, cache_dir) = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.radio_hub.mic_listening = listening;
                guard.bump_ui_version();
                (guard.config.clone(), guard.cache_dir.clone())
            };

            if listening {
                let res = start_mic_recording(&cache_dir);
                match res {
                    Ok(()) => {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.last_mic_status =
                            Some("Listening (recording mic)...".to_string());
                        guard.radio_hub.last_stt_error = None;
                        guard.bump_ui_version();
                        drop(guard);
                        send_json(&mut stream, "200 OK", &json!({ "listening": true }));
                    }
                    Err(err) => {
                        eprintln!("Mic start error: {err}");
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.mic_listening = false;
                        guard.radio_hub.last_mic_status = None;
                        guard.radio_hub.last_stt_error = Some(err.clone());
                        guard.bump_ui_version();
                        drop(guard);
                        send_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "listening": false, "error": err }),
                        );
                    }
                }
            } else if cfg.stt_provider == SttProvider::NativeMultimodalAudio {
                match stop_mic_capture_wav(&cache_dir) {
                    Ok(clip) => {
                        if !clip.is_speech_like {
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.radio_hub.last_mic_status = Some(clip.capture_summary);
                            guard.radio_hub.last_heard_text = Some(String::new());
                            guard.radio_hub.last_stt_error = Some(
                                "Audio clip too quiet/short — skipped sending to multimodal API."
                                    .to_string(),
                            );
                            guard.bump_ui_version();
                            drop(guard);
                            send_json(
                                &mut stream,
                                "200 OK",
                                &json!({ "heard_text": "", "handled_directly": false }),
                            );
                        } else {
                            let summary = clip.capture_summary.clone();
                            match submit_radio_audio_question(
                                &state,
                                "voice",
                                clip.wav_bytes,
                                summary.clone(),
                            ) {
                                Ok(_) => {
                                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.radio_hub.last_mic_status = Some(summary);
                                    guard.radio_hub.last_stt_error = None;
                                    guard.bump_ui_version();
                                    drop(guard);
                                    send_json(
                                        &mut stream,
                                        "200 OK",
                                        &json!({
                                            "heard_text": "AI Radio Audio",
                                            "handled_directly": true
                                        }),
                                    );
                                }
                                Err(err) => {
                                    eprintln!("Native audio LLM error: {err}");
                                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.radio_hub.last_mic_status = Some(summary);
                                    guard.radio_hub.last_heard_text = Some(String::new());
                                    guard.radio_hub.last_stt_error = Some(err);
                                    guard.bump_ui_version();
                                    drop(guard);
                                    send_json(
                                        &mut stream,
                                        "200 OK",
                                        &json!({ "heard_text": "", "handled_directly": false }),
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("Mic capture error: {err}");
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.last_heard_text = Some(String::new());
                        guard.radio_hub.last_stt_error = Some(err);
                        guard.bump_ui_version();
                        drop(guard);
                        send_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "heard_text": "", "handled_directly": false }),
                        );
                    }
                }
            } else {
                let (heard_text, capture_summary, stt_error) =
                    match stop_mic_and_transcribe_detailed(&cfg, &cache_dir) {
                        Ok(res) => {
                            let err = if res.heard_text.is_empty() {
                                Some(format!(
                                    "STT ({}) returned empty text (no speech recognized).",
                                    cfg.stt_provider.as_str()
                                ))
                            } else {
                                None
                            };
                            (res.heard_text, Some(res.capture_summary), err)
                        }
                        Err(err) => {
                            eprintln!("STT error: {err}");
                            (String::new(), None, Some(err))
                        }
                    };
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.last_heard_text = Some(heard_text.clone());
                    if let Some(summary) = capture_summary {
                        guard.radio_hub.last_mic_status = Some(summary);
                    }
                    guard.radio_hub.last_stt_error = stt_error;
                    guard.bump_ui_version();
                }
                send_json(&mut stream, "200 OK", &json!({ "heard_text": heard_text }));
            }
        }
        ("POST", "/api/v1/radio/ask") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let text = body["text"].as_str().unwrap_or_default().trim().to_string();
            let source = body["source"].as_str().unwrap_or("api");
            if text.is_empty() {
                send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": "text is empty" }),
                );
                return;
            }
            let rec = submit_radio_question(&state, source, text);
            send_json(
                &mut stream,
                "200 OK",
                &serde_json::to_value(&rec).unwrap_or_default(),
            );
        }
        ("GET", "/api/v1/radio/requests") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            send_json(
                &mut stream,
                "200 OK",
                &json!({
                    "radio_dll_connected": guard.radio_hub.is_dll_connected(),
                    "engineer_mode": guard.config.engineer_mode.as_str(),
                    "agy_cli": guard.radio_hub.agy_status,
                    "available_voice_commands": guard.radio_hub.available_voice_commands(),
                    "requests": guard.radio_hub.requests
                }),
            );
        }
        ("POST", "/api/v1/agy/reset") => {
            {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.agy_bridge.reset_session(Arc::clone(&state));
            }
            send_json(&mut stream, "200 OK", &json!({ "ok": true }));
        }
        ("POST", "/api/v1/radio/reply") => {
            let Ok(mut body) = serde_json::from_slice::<RadioReplyBody>(&req.body) else {
                send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": "invalid JSON" }),
                );
                return;
            };
            if let Some(single) = body.run_game_command.take()
                && !single.trim().is_empty()
            {
                body.run_game_commands.push(single);
            }
            match submit_external_radio_reply(
                &state,
                body.request_id.as_deref(),
                "api",
                body.radio_reply,
                body.detailed_notes,
                body.car_setup_patch,
                body.pit_strategy_patch,
                body.run_game_commands,
            ) {
                Ok((outbound, cmd_id)) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({ "outbound": outbound, "linked_command_id": cmd_id }),
                ),
                Err(err) => send_json(&mut stream, "400 Bad Request", &json!({ "error": err })),
            }
        }
        ("GET", "/api/v1/radio/outbound") => {
            let (item, audio_gain) = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let gain = f32::from(guard.config.tts_volume_pct.clamp(20, 400)) / 100.0;
                (guard.radio_hub.pop_outbound(), gain)
            };
            match item {
                Some(o) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "has_item": true,
                        "id": o.id,
                        "text": o.text,
                        "vehicle": o.vehicle,
                        "has_audio": o.has_audio,
                        "audio_gain": audio_gain,
                        "run_game_command": o.run_game_command,
                        "live_actions": o.live_actions
                    }),
                ),
                None => send_json(&mut stream, "200 OK", &json!({ "has_item": false })),
            }
        }
        _ => {
            send_json(
                &mut stream,
                "404 Not Found",
                &json!({ "error": "Not found" }),
            );
        }
    }
}

fn serve_sse_stream(mut stream: TcpStream, state: Arc<Mutex<AppState>>, stop: Arc<AtomicBool>) {
    let header = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Access-Control-Allow-Origin: *\r\n",
        "Connection: keep-alive\r\n\r\n",
        "event: connected\ndata: {\"status\":\"ok\"}\n\n"
    );
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let (tx, rx) = mpsc::channel::<String>();
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.radio_hub.add_sse_subscriber(tx);
    }

    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(frame) => {
                if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn parse_query_u8(query: &str, key: &str) -> Option<u8> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.parse::<u8>().ok();
        }
    }
    None
}

fn send_json(stream: &mut TcpStream, status: &str, value: &Value) {
    let body = serde_json::to_vec(value).unwrap_or_default();
    send_response(stream, status, "application/json", &body);
}

fn send_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Accept, Mcp-Session-Id\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}
