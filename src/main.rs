use std::io::{BufRead, Lines, StdinLock, StdoutLock, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use f1_ai_engineer::config::AddonConfig;
use f1_ai_engineer::exporter::write_mcp_config_example;
use f1_ai_engineer::http_server::HttpMcpServer;
use f1_ai_engineer::mcp::run_stdio_mcp_bridge;
use f1_ai_engineer::state::AppState;
use f1_ai_engineer::swofty_ui::{UiController, build_profile_summary, handle_cli_command};
use f1_ai_engineer::udp_listener::UdpWorker;

const SWOFTY_LAUNCHER_API: u64 = 1;

struct Host {
    lines: Lines<StdinLock<'static>>,
    out: StdoutLock<'static>,
}

impl Host {
    fn send(&mut self, message: &Value) {
        let _ = writeln!(self.out, "{message}").and_then(|()| self.out.flush());
    }

    fn invalidate(&mut self, section: &str) {
        self.send(&json!({
            "method": "invalidate",
            "params": { "section": section }
        }));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Standalone stdio MCP mode (`f1-ai-engineer-helper --mcp [--api-url ...] [--export-dir ...]`).
    if args.iter().any(|a| a == "--mcp") {
        let mut api_url = "http://127.0.0.1:20779".to_string();
        let mut export_dir: Option<PathBuf> = None;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--api-url" if i + 1 < args.len() => {
                    api_url = args[i + 1].clone();
                    i += 2;
                }
                "--export-dir" if i + 1 < args.len() => {
                    export_dir = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                }
                _ => i += 1,
            }
        }
        run_stdio_mcp_bridge(&api_url, export_dir.as_deref());
        return;
    }

    run_swofty_launcher_plugin();
}

fn run_swofty_launcher_plugin() {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut host = Host {
        lines: stdin.lock().lines(),
        out: stdout.lock(),
    };

    let mut state: Option<Arc<Mutex<AppState>>> = None;
    let mut udp_worker: Option<UdpWorker> = None;
    let mut http_server: Option<HttpMcpServer> = None;
    let mut ui = UiController::default();

    while let Some(Ok(line)) = host.lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            eprintln!("ignored non-JSON line: {line}");
            continue;
        };

        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];

        // Notifications from Swofty Launcher have no `id`.
        let Some(id) = message["id"].as_u64() else {
            continue;
        };

        let result: Result<Value, String> = match method {
            "hello" => {
                let data_dir = PathBuf::from(params["data_dir"].as_str().unwrap_or("."));
                let cache_dir = PathBuf::from(params["cache_dir"].as_str().unwrap_or("."));
                let config = AddonConfig::load(&data_dir);
                let _ = write_mcp_config_example(&config, &data_dir);

                let app_state = Arc::new(Mutex::new(AppState::new(data_dir, cache_dir, config)));

                if let Some(prev) = udp_worker.take() {
                    prev.shutdown();
                }
                if let Some(prev) = http_server.take() {
                    prev.shutdown();
                }
                udp_worker = Some(UdpWorker::start(Arc::clone(&app_state)));
                http_server = Some(HttpMcpServer::start(Arc::clone(&app_state)));
                #[cfg(windows)]
                {
                    let voice_state = Arc::clone(&app_state);
                    let _ = std::thread::Builder::new()
                        .name("f1-tts-voice-scan".to_string())
                        .spawn(move || {
                            if let Ok(voices) = f1_ai_engineer::voice_io::list_local_tts_voices() {
                                let mut guard =
                                    voice_state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.local_tts_voices = voices;
                                guard.local_tts_voices_probed = true;
                                guard.bump_ui_version();
                            }
                        });
                }
                state = Some(app_state);

                Ok(json!({ "api": SWOFTY_LAUNCHER_API }))
            }
            "view" => match state.as_ref() {
                Some(st) => ui.build_view(st),
                None => Err("plugin not initialized yet".to_string()),
            },
            "event" => match state.as_ref() {
                Some(st) => ui.handle_event(st, &params["event"]),
                None => Err("plugin not initialized yet".to_string()),
            },
            "tick" => {
                if let Some(st) = state.as_ref() {
                    let current_ver = st
                        .lock()
                        .map(|g| g.ui_version_value())
                        .unwrap_or(ui.last_rendered_version);
                    if current_ver != ui.last_rendered_version || ui.check_language_changed(st) {
                        let section = params["section"].as_str().unwrap_or("telemetry");
                        host.invalidate(section);
                    }
                }
                Ok(Value::Null)
            }
            "command" => match state.as_ref() {
                Some(st) => {
                    let cmd_args: Vec<String> =
                        serde_json::from_value(params["args"].clone()).unwrap_or_default();
                    handle_cli_command(st, &cmd_args)
                }
                None => Err("plugin not initialized yet".to_string()),
            },
            "summary" => match state.as_ref() {
                Some(st) => Ok(build_profile_summary(st)),
                None => Ok(Value::Null),
            },
            other => Err(format!("unknown method: {other}")),
        };

        let reply = match result {
            Ok(res) => json!({ "id": id, "result": res }),
            Err(err) => json!({ "id": id, "error": err }),
        };
        host.send(&reply);
    }

    // Graceful shutdown when Swofty Launcher closes stdin.
    if let Some(w) = udp_worker.take() {
        w.shutdown();
    }
    if let Some(s) = http_server.take() {
        s.shutdown();
    }
}
