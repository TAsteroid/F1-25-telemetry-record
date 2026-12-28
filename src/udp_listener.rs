use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::command_bridge::poll_pending_command_file;
use crate::exporter::{prepare_export, write_prepared_export};
use crate::protocol::{decode_packet_with_options, peek_lap_data_key};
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
    let mut last_periodic_check = Instant::now() - Duration::from_secs(10);
    let mut last_ui_bump = Instant::now() - Duration::from_secs(10);
    let mut desired_port: u16 = 20777;
    let mut forward_addr = String::new();
    // Tracks the `(session_uid, lap_num)` for which full-grid rival/teammate deltas were already parsed.
    let mut last_grid_lap_key: Option<(u64, u8)> = None;

    while !stop.load(Ordering::Relaxed) {
        // Refresh UDP port/forward settings and poll command file once per second (not per packet).
        if last_periodic_check.elapsed() >= Duration::from_secs(1) {
            last_periodic_check = Instant::now();
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            desired_port = guard.config.udp_port;
            forward_addr = guard.config.udp_forward_addr.clone();
            if guard.config.watch_command_file
                && let Ok(true) = poll_pending_command_file(&mut guard)
            {
                guard.bump_ui_version();
                last_ui_bump = Instant::now();
            }
        }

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
                    last_ui_bump = Instant::now();
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.udp_bound_port = None;
                    guard.udp_error = Some(format!("Failed to bind UDP :{desired_port}: {err}"));
                    guard.bump_ui_version();
                    last_ui_bump = Instant::now();
                    thread::sleep(Duration::from_millis(800));
                    continue;
                }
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

                // Only parse all 22/24 cars in PacketLapData once per lap; mid-lap 60Hz frames
                // parse solely the player's 57 bytes with zero grid allocations or sorting.
                let lap_key = peek_lap_data_key(&buf[..len]);
                let include_lap_grid = match lap_key {
                    Some((uid, lap_num)) => {
                        lap_num > 0 && last_grid_lap_key != Some((uid, lap_num))
                    }
                    None => false,
                };

                if let Some(decoded) = decode_packet_with_options(&buf[..len], include_lap_grid) {
                    let (
                        prepared_export,
                        prepare_err,
                        completed_lap,
                        auto_trigger,
                        ended_session_task,
                        should_bump,
                    ) = {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        let mut trigger = {
                            let AppState {
                                tracker, config, ..
                            } = &mut *guard;
                            tracker.ingest(decoded, config)
                        };
                        // Store raw lap bytes *after* ingest so a new-session LapData packet
                        // doesn't get wiped by `reset_for_new_session`.
                        if lap_key.is_some() {
                            guard.tracker.store_raw_lap_packet(&buf[..len]);
                        }
                        if include_lap_grid
                            && let Some((uid, lap_num)) = lap_key
                            && guard.tracker.last_race_position_lap() == Some(lap_num)
                        {
                            last_grid_lap_key = Some((uid, lap_num));
                        } else if guard.tracker.last_race_position_lap().is_none() {
                            last_grid_lap_key = None;
                        }

                        if trigger.auto_strategy.is_some() {
                            guard.tracker.refresh_race_position_now();
                            trigger.export_summary = true;
                        }

                        let mut prepared = None;
                        let mut prep_err = None;
                        if trigger.export_summary || trigger.export_hotlap {
                            let AppState {
                                tracker,
                                config,
                                data_dir,
                                ..
                            } = &mut *guard;
                            match prepare_export(
                                tracker,
                                config,
                                data_dir,
                                trigger.export_summary,
                                trigger.export_hotlap,
                                trigger.completed_lap,
                            ) {
                                Ok(p) => prepared = Some(p),
                                Err(err) => prep_err = Some(err),
                            }
                        }

                        let ended_session_task = if guard.config.race_memory_enabled
                            && guard.config.race_memory_auto_capture
                        {
                            trigger.ended_session.map(|snap| {
                                (
                                    guard.config.effective_export_dir(&guard.data_dir),
                                    guard.config.effective_persona_id().to_string(),
                                    snap,
                                    guard.config.engineer_language == "en",
                                )
                            })
                        } else {
                            None
                        };

                        let immediate = trigger.export_summary
                            || trigger.export_hotlap
                            || trigger.completed_lap.is_some()
                            || trigger.auto_strategy.is_some()
                            || ended_session_task.is_some();
                        let bump =
                            immediate || last_ui_bump.elapsed() >= Duration::from_millis(200);
                        if bump && prepared.is_none() && prep_err.is_none() {
                            guard.bump_ui_version();
                            last_ui_bump = Instant::now();
                        }

                        (
                            prepared,
                            prep_err,
                            trigger.completed_lap,
                            trigger.auto_strategy,
                            ended_session_task,
                            bump,
                        )
                    };

                    // Perform disk I/O outside `AppState` lock to avoid blocking HTTP/UI threads.
                    let export_result = prepared_export.map(write_prepared_export);
                    if let Some((export_root, persona_id, snap, is_en)) = ended_session_task {
                        let _ = crate::memory::append_session_summary(
                            &export_root,
                            &persona_id,
                            &snap,
                            is_en,
                        );
                    }

                    if export_result.is_some()
                        || prepare_err.is_some()
                        || completed_lap.is_some()
                        || auto_trigger.is_some()
                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(err) = prepare_err {
                            guard.last_export_error = Some(err);
                        } else if let Some(res) = export_result {
                            match res {
                                Ok(report) => {
                                    guard.last_export_path = Some(report.latest_summary_path);
                                    guard.last_export_error = None;
                                }
                                Err(err) => {
                                    guard.last_export_error = Some(err);
                                }
                            }
                        }
                        if let Some(lap_num) = completed_lap {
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
                        if let Some(ref auto_trig) = auto_trigger {
                            guard.radio_hub.broadcast_sse(
                                "auto_strategy_trigger",
                                &serde_json::json!({
                                    "source": auto_trig.source_tag(),
                                    "trigger": auto_trig,
                                }),
                            );
                        }
                        if should_bump {
                            guard.bump_ui_version();
                            last_ui_bump = Instant::now();
                        }
                    }

                    if let Some(auto_trig) = auto_trigger {
                        let _ =
                            crate::radio_service::submit_auto_strategy_briefing(&state, auto_trig);
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.udp_error = Some(format!("UDP recv error: {err}"));
                guard.bump_ui_version();
                last_ui_bump = Instant::now();
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}
