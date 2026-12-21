use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::command_bridge::{AiCommandRequest, CommandBridge};
use crate::mcp::handle_mcp_request;
use crate::state::AppState;

/// Localhost-only HTTP/1.1 server hosting both Streamable HTTP MCP (`/mcp`) and REST `/api/v1/*`.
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
            Ok((stream, _addr)) => {
                let st = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name("f1-mcp-conn".to_string())
                    .spawn(move || handle_connection(stream, st));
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

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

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
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    if content_length > 2 * 1024 * 1024 {
        return None;
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    Some(ParsedHttpRequest {
        method,
        path,
        query,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<AppState>>) {
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };

    if req.method == "OPTIONS" {
        send_response(&mut stream, "204 No Content", "text/plain", b"");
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
        ("GET", "/api/v1/health") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let payload = json!({
                "status": "ok",
                "udp_port": guard.udp_bound_port,
                "udp_error": guard.udp_error,
                "mcp_port": guard.mcp_bound_port,
                "packets_received": guard.tracker.packets_received,
                "completed_laps": guard.tracker.completed_laps.len(),
                "engine_bridge_connected": CommandBridge::is_engine_bridge_connected(&commands_dir),
                "export_dir": guard.config.effective_export_dir(&guard.data_dir)
            });
            send_json(&mut stream, "200 OK", &payload);
        }
        ("GET", "/api/v1/summary") => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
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
            let status = guard.command_bridge.status_export(&commands_dir);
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
            match guard
                .command_bridge
                .submit(cmd_req, current_setup.as_ref(), &commands_dir)
            {
                Ok(record) => {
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
        _ => {
            send_json(
                &mut stream,
                "404 Not Found",
                &json!({ "error": "Not found" }),
            );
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
