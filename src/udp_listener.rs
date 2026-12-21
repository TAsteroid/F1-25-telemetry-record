use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::command_bridge::poll_pending_command_file;
use crate::exporter::export_telemetry;
use crate::protocol::decode_packet;
use crate::state::AppState;

/// Background UDP receiver (with optional packet forwarding & periodic command-file polling).
pub struct UdpWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl UdpWorker {
    pub fn start(state: Arc<Mutex<AppState>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("f1-udp-listener".to_string())
            .spawn(move || run_udp_loop(state, stop_flag))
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

fn run_udp_loop(state: Arc<Mutex<AppState>>, stop: Arc<AtomicBool>) {
    let mut active_port: Option<u16> = None;
    let mut socket: Option<UdpSocket> = None;
    let mut buf = [0u8; 4096];
    let mut last_cmd_poll = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Relaxed) {
        let (desired_port, forward_addr, watch_cmd_file) = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.config.udp_port,
                guard.config.udp_forward_addr.clone(),
                guard.config.watch_command_file,
            )
        };

        // Rebind if port changed or socket isn't bound yet.
        if active_port != Some(desired_port) || socket.is_none() {
            socket = None;
            active_port = Some(desired_port);
            match UdpSocket::bind(("0.0.0.0", desired_port)) {
                Ok(sock) => {
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
                    socket = Some(sock);
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.udp_bound_port = Some(desired_port);
                    guard.udp_error = None;
                    guard.bump_ui_version();
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.udp_bound_port = None;
                    guard.udp_error = Some(format!("Failed to bind UDP :{desired_port}: {err}"));
                    guard.bump_ui_version();
                    thread::sleep(Duration::from_millis(800));
                    continue;
                }
            }
        }

        // Poll `<export_dir>/commands/pending_setup.json` once per second if enabled.
        if watch_cmd_file && last_cmd_poll.elapsed() >= Duration::from_secs(1) {
            last_cmd_poll = Instant::now();
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(true) = poll_pending_command_file(&mut guard) {
                guard.bump_ui_version();
            }
        }

        let Some(sock) = socket.as_ref() else {
            continue;
        };

        match sock.recv_from(&mut buf) {
            Ok((len, _src)) => {
                if !forward_addr.is_empty() {
                    let _ = sock.send_to(&buf[..len], &forward_addr);
                }

                if let Some(decoded) = decode_packet(&buf[..len]) {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    let cfg = guard.config.clone();
                    let data_dir = guard.data_dir.clone();
                    let trigger = guard.tracker.ingest(decoded, &cfg);
                    if trigger.export_summary || trigger.export_hotlap {
                        match export_telemetry(
                            &mut guard.tracker,
                            &cfg,
                            &data_dir,
                            trigger.export_summary,
                            trigger.export_hotlap,
                            trigger.completed_lap,
                        ) {
                            Ok(report) => {
                                guard.last_export_path = Some(report.latest_summary_path);
                                guard.last_export_error = None;
                            }
                            Err(err) => {
                                guard.last_export_error = Some(err);
                            }
                        }
                    }
                    if let Some(lap_num) = trigger.completed_lap {
                        let track = guard.tracker.current_track_display();
                        let total_laps = guard.tracker.completed_laps.len();
                        guard.radio_hub.broadcast_sse(
                            "lap_completed",
                            &serde_json::json!({
                                "lap_number": lap_num,
                                "track": track,
                                "total_completed_laps": total_laps
                            }),
                        );
                    }
                    guard.bump_ui_version();
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.udp_error = Some(format!("UDP recv error: {err}"));
                guard.bump_ui_version();
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}
