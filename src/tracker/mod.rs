pub mod downsample;
pub mod stats;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{AddonConfig, HotlapSelectionMode};
use crate::protocol::DecodedPacket;
use crate::protocol::types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusSnapshot, CarTelemetrySnapshot,
    GridCarLapSnapshot, GridCarStatusSnapshot, GridParticipantSnapshot, LapDataSnapshot,
    MAX_GRID_CARS, MotionExSnapshot, MotionSnapshot, NO_TEAM_ID, SessionSnapshot,
    WeatherForecastSample, actual_tyre_compound_name, forecast_accuracy_name, pit_status_name,
    safety_car_status_name, session_type_name, session_type_short, track_name,
    visual_tyre_compound_name, weather_name,
};
use crate::tracker::downsample::{LapTraceBuffer, TraceSample, render_trace_csv};
use crate::tracker::stats::{ActiveLapAccumulator, CompletedLap, LapSummaryRecord};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitStopWindowExport {
    pub ideal_lap: u8,
    pub latest_lap: u8,
    pub rejoin_position: u8,
}

/// Strategy-relevant gap and tyre info for a nearby rival car (P-2, P-1, P+1, P+2) or teammate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RivalGapEntry {
    /// Relative position to player: negative = ahead (e.g. -1, -2), positive = behind (e.g. +1, +2).
    pub relative_position: i8,
    pub position: u8,
    pub car_index: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub race_number: Option<u8>,
    #[serde(default)]
    pub is_teammate: bool,
    /// Signed time delta relative to player in seconds (negative = ahead, positive = behind).
    pub delta_seconds: f32,
    pub delta_ms: i64,
    pub current_lap_num: u8,
    pub last_lap_time_ms: u32,
    pub pit_status: String,
    pub num_pit_stops: u8,
    pub penalties_s: u8,
    pub visual_tyre_compound: Option<String>,
    pub actual_tyre_compound: Option<String>,
    pub tyres_age_laps: Option<u8>,
}

/// Real-time race position, surrounding rival gaps (2 cars ahead + 2 cars behind), and teammate gap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacePositionExport {
    pub current_position: u8,
    pub total_active_cars: u8,
    pub current_lap_num: u8,
    pub delta_to_leader_s: f32,
    pub delta_to_leader_ms: u32,
    pub delta_to_car_in_front_s: f32,
    pub delta_to_car_in_front_ms: u32,
    pub penalties_s: u8,
    pub num_pit_stops: u8,
    /// Up to 2 cars ahead: `[P-1, P-2]`.
    pub cars_ahead: Vec<RivalGapEntry>,
    /// Up to 2 cars behind: `[P+1, P+2]`.
    pub cars_behind: Vec<RivalGapEntry>,
    /// Teammate's live position, signed time delta, tyre state, and pit status (for double-stack & team strategy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teammate: Option<RivalGapEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfoExport {
    pub session_uid: String,
    pub track_id: i8,
    pub track_name: String,
    pub swofty_track_key: Option<String>,
    pub session_type_id: u8,
    pub session_type: String,
    pub track_length_m: u16,
    pub total_laps: u8,
    pub weather_id: u8,
    pub weather: String,
    pub track_temperature_c: i8,
    pub air_temperature_c: i8,
    pub safety_car_status_id: u8,
    pub safety_car_status: String,
    pub forecast_accuracy: String,
    pub weather_forecast: Vec<WeatherForecastSample>,
    pub pit_stop_window: Option<PitStopWindowExport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupPitEvent {
    pub timestamp_utc: String,
    pub lap: u8,
    pub reason: String,
    pub actual_tyre_compound: Option<String>,
    pub tyres_age_laps: Option<u8>,
    pub track_temperature_c: Option<i8>,
    pub car_setup: Option<CarSetupSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotlapCsvInfo {
    pub lap_number: u8,
    pub selection_mode: String,
    pub valid: bool,
    pub lap_time_ms: u32,
    pub lap_time_str: String,
    pub sampling_mode: String,
    pub sample_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryExport {
    pub schema_version: u32,
    pub exported_at_utc: String,
    pub udp_format: u16,
    pub session: Option<SessionInfoExport>,
    #[serde(default)]
    pub race_position: Option<RacePositionExport>,
    pub car_setup: Option<CarSetupSnapshot>,
    pub setup_and_pit_events: Vec<SetupPitEvent>,
    pub hotlap_csv_info: Option<HotlapCsvInfo>,
    pub total_completed_laps: usize,
    pub recent_laps_window: usize,
    pub recent_laps: Vec<LapSummaryRecord>,
}

/// Actions recommended by the tracker after ingesting a UDP packet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrackerTrigger {
    pub export_summary: bool,
    pub export_hotlap: bool,
    pub completed_lap: Option<u8>,
}

/// Stateful telemetry aggregator for the active F1 25 / F1 26 session.
#[derive(Debug)]
pub struct TelemetryTracker {
    pub session_uid: Option<u64>,
    pub session_folder_name: Option<String>,
    pub udp_format: u16,
    pub session: Option<SessionSnapshot>,
    pub swofty_track_key: Option<String>,
    pub car_setup: Option<CarSetupSnapshot>,
    pub setup_and_pit_events: Vec<SetupPitEvent>,
    pub completed_laps: Vec<CompletedLap>,
    pub selected_hotlap_override: Option<u8>,

    pub latest_lap: Option<LapDataSnapshot>,
    pub latest_participants: Vec<GridParticipantSnapshot>,
    pub latest_telemetry: Option<CarTelemetrySnapshot>,
    pub latest_motion: Option<MotionSnapshot>,
    pub latest_motion_ex: Option<MotionExSnapshot>,
    pub latest_status: Option<CarStatusSnapshot>,
    pub latest_damage: Option<CarDamageSnapshot>,
    /// Per-lap cached race position, P-2..P+2 rival deltas, and teammate delta (updated once per lap).
    pub cached_race_position: Option<RacePositionExport>,

    pub packets_received: u64,
    pub last_packet_utc: Option<DateTime<Utc>>,
    pub player_car_index: u8,

    active_lap: ActiveLapAccumulator,
    trace_buf: LapTraceBuffer,
    last_pit_status: Option<u8>,
    last_tyre_compound: Option<u8>,
    last_tyre_age: Option<u8>,
    initial_setup_exported: bool,
    last_race_pos_lap: Option<u8>,
    last_race_pos_player_lap: Option<LapDataSnapshot>,
    last_race_pos_grid_laps: Vec<GridCarLapSnapshot>,
    last_raw_lap_packet: [u8; 1536],
    last_raw_lap_len: usize,
    latest_grid_status: [GridCarStatusSnapshot; MAX_GRID_CARS],
    latest_grid_status_len: u8,
    grid_status_received: bool,
}

impl Default for TelemetryTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryTracker {
    pub fn new() -> Self {
        Self {
            session_uid: None,
            session_folder_name: None,
            udp_format: 2025,
            session: None,
            swofty_track_key: None,
            car_setup: None,
            setup_and_pit_events: Vec::new(),
            completed_laps: Vec::new(),
            selected_hotlap_override: None,
            latest_lap: None,
            latest_participants: Vec::new(),
            latest_telemetry: None,
            latest_motion: None,
            latest_motion_ex: None,
            latest_status: None,
            latest_damage: None,
            cached_race_position: None,
            packets_received: 0,
            last_packet_utc: None,
            player_car_index: 0,
            active_lap: ActiveLapAccumulator::default(),
            trace_buf: LapTraceBuffer::default(),
            last_pit_status: None,
            last_tyre_compound: None,
            last_tyre_age: None,
            initial_setup_exported: false,
            last_race_pos_lap: None,
            last_race_pos_player_lap: None,
            last_race_pos_grid_laps: Vec::new(),
            last_raw_lap_packet: [0u8; 1536],
            last_raw_lap_len: 0,
            latest_grid_status: [GridCarStatusSnapshot::default(); MAX_GRID_CARS],
            latest_grid_status_len: 0,
            grid_status_received: false,
        }
    }

    pub fn clear_session(&mut self) {
        let packets = self.packets_received;
        *self = Self::new();
        self.packets_received = packets;
    }

    pub fn current_track_display(&self) -> String {
        if let Some(key) = &self.swofty_track_key
            && !key.is_empty()
        {
            return key.clone();
        }
        self.session
            .as_ref()
            .map(|s| track_name(s.track_id).to_string())
            .unwrap_or_else(|| "Waiting for session".to_string())
    }

    pub fn active_session_folder(&mut self) -> String {
        if let Some(existing) = &self.session_folder_name {
            return existing.clone();
        }
        let ts = Utc::now().format("%Y-%m-%d_%H-%M-%S");
        let track = sanitize_filename(&self.current_track_display());
        let stype = self
            .session
            .as_ref()
            .map(|s| session_type_short(s.session_type_id))
            .unwrap_or("SESS");
        let folder = format!("{ts}_{track}_{stype}");
        self.session_folder_name = Some(folder.clone());
        folder
    }

    pub fn ingest(&mut self, packet: DecodedPacket, config: &AddonConfig) -> TrackerTrigger {
        self.packets_received += 1;
        self.last_packet_utc = Some(Utc::now());

        let hdr = match &packet {
            DecodedPacket::Motion(h, _)
            | DecodedPacket::Session(h, _)
            | DecodedPacket::LapData(h, _)
            | DecodedPacket::Participants(h, _)
            | DecodedPacket::CarSetup(h, _)
            | DecodedPacket::CarTelemetry(h, _)
            | DecodedPacket::CarStatus(h, _)
            | DecodedPacket::CarDamage(h, _)
            | DecodedPacket::MotionEx(h, _)
            | DecodedPacket::SwoftyTrack(h, _)
            | DecodedPacket::Ignored(h) => *h,
        };

        // Detect new session UID and reset per-session state cleanly.
        if hdr.session_uid != 0 {
            if let Some(prev_uid) = self.session_uid {
                if prev_uid != hdr.session_uid {
                    self.reset_for_new_session(hdr.session_uid, hdr.packet_format);
                }
            } else {
                self.session_uid = Some(hdr.session_uid);
            }
        }
        if hdr.packet_format == 2025 || hdr.packet_format == 2026 {
            self.udp_format = hdr.packet_format;
        }
        if hdr.player_car_index < 24 {
            self.player_car_index = hdr.player_car_index;
        }

        let mut trigger = TrackerTrigger::default();

        match packet {
            DecodedPacket::SwoftyTrack(_, t) => {
                if !t.track_key.is_empty() {
                    self.swofty_track_key = Some(t.track_key);
                }
            }
            DecodedPacket::Participants(_, p) => {
                if self.latest_participants != p.participants {
                    self.latest_participants = p.participants;
                    // One-time backfill if Participants arrived right after Lap 1's initial LapData.
                    if self.cached_race_position.is_some()
                        && let Some(snap_lap) = self.last_race_pos_player_lap
                    {
                        self.cached_race_position = self.compute_race_position(snap_lap);
                    }
                }
            }
            DecodedPacket::Session(_, s) => {
                let first_session = self.session.is_none();
                let weather_changed = self
                    .session
                    .as_ref()
                    .is_some_and(|prev| prev.weather_id != s.weather_id);
                let sc_changed = self
                    .session
                    .as_ref()
                    .is_some_and(|prev| prev.safety_car_status_id != s.safety_car_status_id);
                self.session = Some(s);
                if first_session && self.car_setup.is_some() && !self.initial_setup_exported {
                    self.record_setup_event("session_initial_setup");
                    self.initial_setup_exported = true;
                    trigger.export_summary = true;
                } else if weather_changed || sc_changed {
                    trigger.export_summary = true;
                }
            }
            DecodedPacket::CarSetup(_, setup) => {
                let changed = self
                    .car_setup
                    .as_ref()
                    .map(|prev| prev.differs_from(&setup))
                    .unwrap_or(true);
                let had_prev = self.car_setup.is_some();
                self.car_setup = Some(setup);
                if changed {
                    if had_prev {
                        self.record_setup_event("car_setup_changed");
                        trigger.export_summary = true;
                    } else if self.session.is_some() && !self.initial_setup_exported {
                        self.record_setup_event("session_initial_setup");
                        self.initial_setup_exported = true;
                        trigger.export_summary = true;
                    }
                }
            }
            DecodedPacket::Motion(_, m) => {
                self.latest_motion = Some(m);
            }
            DecodedPacket::MotionEx(_, mex) => {
                self.latest_motion_ex = Some(mex);
            }
            DecodedPacket::CarDamage(_, dmg) => {
                self.latest_damage = Some(dmg);
                self.active_lap.observe_wear(dmg.tyres_wear_pct);
            }
            DecodedPacket::CarStatus(_, st_pkt) => {
                let st = st_pkt.player;
                self.latest_grid_status = st_pkt.grid;
                self.latest_grid_status_len = st_pkt.grid_len;
                if !self.grid_status_received && st_pkt.grid_len > 0 {
                    self.grid_status_received = true;
                    // One-time backfill if CarStatus arrived after Lap 1's initial LapData.
                    if self.cached_race_position.is_some()
                        && let Some(snap_lap) = self.last_race_pos_player_lap
                    {
                        self.cached_race_position = self.compute_race_position(snap_lap);
                    }
                }
                let compound_changed = self.last_tyre_compound.is_some_and(|prev| {
                    prev != st.actual_tyre_compound && st.actual_tyre_compound != 0
                });
                let age_reset = self
                    .last_tyre_age
                    .is_some_and(|prev| prev > 0 && st.tyres_age_laps == 0);
                self.latest_status = Some(st);
                self.last_tyre_compound = Some(st.actual_tyre_compound);
                self.last_tyre_age = Some(st.tyres_age_laps);

                if compound_changed || age_reset {
                    self.record_setup_event("tyre_change");
                    trigger.export_summary = true;
                }
            }
            DecodedPacket::CarTelemetry(_, tel) => {
                self.latest_telemetry = Some(tel);
                if self.is_actively_driving() {
                    self.active_lap
                        .observe_inner_temps(tel.tyres_inner_temperature_c);
                    self.try_sample_trace(hdr.session_time, config);
                }
            }
            DecodedPacket::LapData(_, lap_pkt) => {
                let lap = lap_pkt.player;
                // Detect pit lane entry / exit transitions.
                if let Some(prev_pit) = self.last_pit_status {
                    if prev_pit == 0 && lap.pit_status > 0 {
                        self.record_setup_event("pit_entry");
                        trigger.export_summary = true;
                    } else if prev_pit > 0 && lap.pit_status == 0 {
                        self.record_setup_event("pit_exit");
                        trigger.export_summary = true;
                    }
                }
                self.last_pit_status = Some(lap.pit_status);

                // Detect lap transition.
                match self.active_lap.lap_number {
                    None => {
                        if lap.current_lap_num > 0 {
                            self.active_lap.start_lap(
                                lap.current_lap_num,
                                self.latest_damage.map(|d| d.tyres_wear_pct),
                            );
                        }
                    }
                    Some(prev_lap) if lap.current_lap_num > prev_lap => {
                        let finished_trace = self.trace_buf.take_samples();
                        if lap.last_lap_time_ms > 0 || !finished_trace.is_empty() {
                            let completed = self.active_lap.finalize(
                                prev_lap,
                                lap.last_lap_time_ms,
                                lap.car_position,
                                lap.delta_to_car_in_front_ms,
                                lap.delta_to_race_leader_ms,
                                self.latest_damage,
                                self.latest_status,
                                config.sampling_mode,
                                finished_trace,
                            );
                            let finished_lap_num = completed.summary.lap_number;
                            self.completed_laps.push(completed);
                            trigger.export_summary = true;
                            trigger.export_hotlap = true;
                            trigger.completed_lap = Some(finished_lap_num);
                        }
                        self.active_lap.start_lap(
                            lap.current_lap_num,
                            self.latest_damage.map(|d| d.tyres_wear_pct),
                        );
                    }
                    Some(prev_lap) if lap.current_lap_num < prev_lap && lap.current_lap_num > 0 => {
                        // Session restart or flashback across start/finish line.
                        self.trace_buf.reset();
                        self.active_lap.start_lap(
                            lap.current_lap_num,
                            self.latest_damage.map(|d| d.tyres_wear_pct),
                        );
                    }
                    Some(_) => {}
                }

                // Compute rival & teammate time deltas strictly ONCE per lap (on start/finish
                // crossing or first valid grid frame of the session), avoiding 60Hz work.
                let need_lap_delta_snapshot = lap.car_position > 0
                    && !lap_pkt.grid.is_empty()
                    && (self.cached_race_position.is_none()
                        || self.last_race_pos_lap != Some(lap.current_lap_num));
                if need_lap_delta_snapshot {
                    self.last_race_pos_lap = Some(lap.current_lap_num);
                    self.last_race_pos_player_lap = Some(lap);
                    self.last_race_pos_grid_laps = lap_pkt.grid;
                    self.cached_race_position = self.compute_race_position(lap);
                }

                self.latest_lap = Some(lap);
                if self.is_actively_driving() {
                    self.active_lap.observe_lap_progress(
                        lap.sector1_time_ms,
                        lap.sector2_time_ms,
                        lap.current_lap_invalid,
                    );
                    self.try_sample_trace(hdr.session_time, config);
                }
            }
            DecodedPacket::Ignored(_) => {}
        }

        trigger
    }

    fn reset_for_new_session(&mut self, new_uid: u64, format: u16) {
        let packets = self.packets_received;
        let last_pkt = self.last_packet_utc;
        *self = Self::new();
        self.session_uid = Some(new_uid);
        self.udp_format = format;
        self.packets_received = packets;
        self.last_packet_utc = last_pkt;
    }

    fn is_actively_driving(&self) -> bool {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.game_paused || s.is_spectating)
        {
            return false;
        }
        if let Some(lap) = self.latest_lap {
            // driver_status: 0 = in garage, 1 = flying lap, 2 = in lap, 3 = out lap, 4 = on track
            if lap.driver_status == 0 {
                return false;
            }
            // result_status: 2 = active
            if lap.result_status != 2 && lap.result_status != 0 {
                return false;
            }
        }
        true
    }

    fn try_sample_trace(&mut self, session_time_s: f32, config: &AddonConfig) {
        let (Some(lap), Some(tel)) = (self.latest_lap, self.latest_telemetry) else {
            return;
        };
        let motion = self.latest_motion.unwrap_or(MotionSnapshot {
            g_force_lateral: 0.0,
            g_force_longitudinal: 0.0,
            g_force_vertical: 0.0,
        });
        let mex = self.latest_motion_ex.unwrap_or(MotionExSnapshot {
            suspension_position: [0.0; 4],
            wheel_slip_ratio: [0.0; 4],
            wheel_slip_angle: [0.0; 4],
            front_aero_height: 0.0,
            rear_aero_height: 0.0,
        });

        let sample = TraceSample {
            session_time_s,
            lap_distance_m: lap.lap_distance_m,
            current_lap_time_ms: lap.current_lap_time_ms,
            sector1_ms: lap.sector1_time_ms,
            sector2_ms: lap.sector2_time_ms,
            lap_invalid: lap.current_lap_invalid,
            speed_kph: tel.speed_kph,
            throttle: tel.throttle,
            brake: tel.brake,
            steer: tel.steer,
            gear: tel.gear,
            drs: tel.drs,
            g_lat: motion.g_force_lateral,
            g_lon: motion.g_force_longitudinal,
            tyre_surf_c: tel.tyres_surface_temperature_c,
            tyre_inner_c: tel.tyres_inner_temperature_c,
            brake_temp_c: tel.brakes_temperature_c,
            slip_ratio: mex.wheel_slip_ratio,
            slip_angle: mex.wheel_slip_angle,
            susp_pos: mex.suspension_position,
            front_aero_height: mex.front_aero_height,
            rear_aero_height: mex.rear_aero_height,
        };
        self.trace_buf.consider(sample, config.sampling_mode);
    }

    fn record_setup_event(&mut self, reason: &str) {
        let lap = self.latest_lap.map(|l| l.current_lap_num).unwrap_or(0);
        let event = SetupPitEvent {
            timestamp_utc: Utc::now().to_rfc3339(),
            lap,
            reason: reason.to_string(),
            actual_tyre_compound: self
                .latest_status
                .map(|s| actual_tyre_compound_name(s.actual_tyre_compound).to_string()),
            tyres_age_laps: self.latest_status.map(|s| s.tyres_age_laps),
            track_temperature_c: self.session.as_ref().map(|s| s.track_temperature_c),
            car_setup: self.car_setup.clone(),
        };
        self.setup_and_pit_events.push(event);
        // Keep last 50 events to avoid unbounded memory growth over endurance sessions.
        if self.setup_and_pit_events.len() > 50 {
            let drain_n = self.setup_and_pit_events.len() - 50;
            self.setup_and_pit_events.drain(..drain_n);
        }
    }

    /// Pick which completed lap should be exported as `hotlap.csv`.
    pub fn select_hotlap(
        &self,
        mode: HotlapSelectionMode,
    ) -> Option<(&CompletedLap, &'static str)> {
        if let Some(override_lap) = self.selected_hotlap_override
            && let Some(found) = self
                .completed_laps
                .iter()
                .rev()
                .find(|l| l.summary.lap_number == override_lap)
        {
            return Some((found, "manual_override"));
        }

        match mode {
            HotlapSelectionMode::FastestValid => {
                let best_valid = self
                    .completed_laps
                    .iter()
                    .filter(|l| l.summary.valid && l.summary.lap_time_ms > 0 && !l.trace.is_empty())
                    .min_by_key(|l| l.summary.lap_time_ms);
                if let Some(best) = best_valid {
                    return Some((best, "fastest_valid"));
                }
                self.completed_laps
                    .iter()
                    .rev()
                    .find(|l| !l.trace.is_empty())
                    .or_else(|| self.completed_laps.last())
                    .map(|l| (l, "latest_fallback"))
            }
            HotlapSelectionMode::LatestCompleted => self
                .completed_laps
                .iter()
                .rev()
                .find(|l| !l.trace.is_empty())
                .or_else(|| self.completed_laps.last())
                .map(|l| (l, "latest_completed")),
        }
    }

    pub fn get_lap_by_number(&self, lap_number: u8) -> Option<&CompletedLap> {
        self.completed_laps
            .iter()
            .rev()
            .find(|l| l.summary.lap_number == lap_number)
    }

    pub fn render_hotlap_csv(&self, mode: HotlapSelectionMode) -> Option<String> {
        let (lap, _) = self.select_hotlap(mode)?;
        Some(render_trace_csv(&lap.trace))
    }

    pub fn render_lap_csv(&self, lap_number: u8) -> Option<String> {
        let lap = self.get_lap_by_number(lap_number)?;
        Some(render_trace_csv(&lap.trace))
    }

    pub fn current_trace_samples(&self) -> usize {
        self.trace_buf.len()
    }

    /// Return the lap number for which `cached_race_position` was last computed.
    pub fn last_race_position_lap(&self) -> Option<u8> {
        self.last_race_pos_lap
    }

    /// Cache the latest raw `PacketLapData` bytes in a fixed stack buffer (zero heap alloc)
    /// so team-radio or MCP calls can compute millisecond-fresh rival/teammate deltas on demand
    /// without parsing all 22/24 cars at 60Hz during normal driving.
    pub fn store_raw_lap_packet(&mut self, raw: &[u8]) {
        if raw.len() <= self.last_raw_lap_packet.len() {
            self.last_raw_lap_packet[..raw.len()].copy_from_slice(raw);
            self.last_raw_lap_len = raw.len();
        }
    }

    /// Recompute `cached_race_position` on demand from the latest raw `PacketLapData` bytes
    /// (called when the driver contacts the AI engineer via radio or an MCP client reads summary).
    pub fn refresh_race_position_now(&mut self) -> Option<RacePositionExport> {
        if self.last_raw_lap_len > 0
            && let Some(DecodedPacket::LapData(hdr, lap_pkt)) =
                crate::protocol::decode_packet_with_options(
                    &self.last_raw_lap_packet[..self.last_raw_lap_len],
                    true,
                )
        {
            if hdr.player_car_index < 24 {
                self.player_car_index = hdr.player_car_index;
            }
            if lap_pkt.player.car_position > 0 && !lap_pkt.grid.is_empty() {
                self.last_race_pos_lap = Some(lap_pkt.player.current_lap_num);
                self.last_race_pos_player_lap = Some(lap_pkt.player);
                self.last_race_pos_grid_laps = lap_pkt.grid;
                self.cached_race_position = self.compute_race_position(lap_pkt.player);
            }
        }
        self.cached_race_position.clone()
    }

    /// Return the cached race position, P-2..P+2 rival deltas, and teammate delta
    /// (O(1) read — updated automatically once per lap, and on demand when calling radio/MCP).
    pub fn build_race_position(&self) -> Option<RacePositionExport> {
        self.cached_race_position.clone()
    }

    /// Compute race position, signed time deltas to the 2 cars ahead (P-1, P-2),
    /// 2 cars behind (P+1, P+2), and the player's teammate (at any grid position),
    /// enriched with driver name, tyre compound, age, and pit status.
    fn compute_race_position(&self, player: LapDataSnapshot) -> Option<RacePositionExport> {
        if player.car_position == 0 {
            return None;
        }

        let mut sorted = self.last_race_pos_grid_laps.clone();
        sorted.sort_by_key(|c| c.car_position);

        let find_by_pos = |pos: u8| -> Option<GridCarLapSnapshot> {
            sorted.iter().copied().find(|c| c.car_position == pos)
        };

        let find_participant = |car_idx: u8| -> Option<&GridParticipantSnapshot> {
            self.latest_participants
                .iter()
                .find(|p| p.car_index == car_idx)
        };

        let grid_status_slice =
            &self.latest_grid_status[..(self.latest_grid_status_len as usize).min(MAX_GRID_CARS)];

        // Identify the active teammate among cars actually running in `sorted` (avoids matching
        // zero-filled inactive participant slots when the player is on team_id 0).
        let teammate_car: Option<GridCarLapSnapshot> = find_participant(self.player_car_index)
            .and_then(|player_p| {
                sorted.iter().copied().find(|car| {
                    if car.car_index == self.player_car_index {
                        return false;
                    }
                    let Some(p) = find_participant(car.car_index) else {
                        return false;
                    };
                    (player_p.my_team && p.my_team)
                        || (player_p.team_id != NO_TEAM_ID && p.team_id == player_p.team_id)
                })
            });
        let teammate_car_idx = teammate_car.map(|c| c.car_index);

        let compute_signed_delta_ms = |target: GridCarLapSnapshot| -> i64 {
            if target.car_position == player.car_position {
                return 0;
            }
            if target.car_position < player.car_position {
                // Target is ahead (negative delta). Prefer chaining delta_to_car_in_front_ms across
                // intermediate positions when all cars are present; fallback to leader delta diff.
                let mut sum: u32 = 0;
                let mut all_present = true;
                for pos in (target.car_position + 1)..=player.car_position {
                    let step = if pos == player.car_position {
                        player.delta_to_car_in_front_ms
                    } else if let Some(c) = find_by_pos(pos) {
                        c.delta_to_car_in_front_ms
                    } else {
                        all_present = false;
                        break;
                    };
                    if step == 0 {
                        all_present = false;
                        break;
                    }
                    sum = sum.saturating_add(step);
                }
                let gap = if all_present && sum > 0 {
                    sum
                } else {
                    player
                        .delta_to_race_leader_ms
                        .saturating_sub(target.delta_to_race_leader_ms)
                };
                -(gap as i64)
            } else {
                // Target is behind (positive delta).
                let mut sum: u32 = 0;
                let mut all_present = true;
                for pos in (player.car_position + 1)..=target.car_position {
                    if let Some(c) = find_by_pos(pos) {
                        if c.delta_to_car_in_front_ms == 0 {
                            all_present = false;
                            break;
                        }
                        sum = sum.saturating_add(c.delta_to_car_in_front_ms);
                    } else {
                        all_present = false;
                        break;
                    }
                }
                let gap = if all_present && sum > 0 {
                    sum
                } else {
                    target
                        .delta_to_race_leader_ms
                        .saturating_sub(player.delta_to_race_leader_ms)
                };
                gap as i64
            }
        };

        let make_rival = |rel: i8, car: GridCarLapSnapshot, signed_ms: i64| -> RivalGapEntry {
            let st = grid_status_slice
                .iter()
                .find(|s| s.car_index == car.car_index);
            let part = find_participant(car.car_index);
            RivalGapEntry {
                relative_position: rel,
                position: car.car_position,
                car_index: car.car_index,
                driver_name: part.and_then(|p| {
                    if p.name.is_empty() {
                        None
                    } else {
                        Some(p.name.clone())
                    }
                }),
                race_number: part.map(|p| p.race_number),
                is_teammate: teammate_car_idx == Some(car.car_index),
                delta_seconds: ((signed_ms as f64 / 1000.0) * 1000.0).round() as f32 / 1000.0,
                delta_ms: signed_ms,
                current_lap_num: car.current_lap_num,
                last_lap_time_ms: car.last_lap_time_ms,
                pit_status: pit_status_name(car.pit_status).to_string(),
                num_pit_stops: car.num_pit_stops,
                penalties_s: car.penalties_s,
                visual_tyre_compound: st
                    .map(|s| visual_tyre_compound_name(s.visual_tyre_compound).to_string()),
                actual_tyre_compound: st
                    .map(|s| actual_tyre_compound_name(s.actual_tyre_compound).to_string()),
                tyres_age_laps: st.map(|s| s.tyres_age_laps),
            }
        };

        let mut cars_ahead = Vec::with_capacity(2);
        if player.car_position > 1
            && let Some(p1) = find_by_pos(player.car_position - 1)
        {
            cars_ahead.push(make_rival(-1, p1, compute_signed_delta_ms(p1)));

            if player.car_position > 2
                && let Some(p2) = find_by_pos(player.car_position - 2)
            {
                cars_ahead.push(make_rival(-2, p2, compute_signed_delta_ms(p2)));
            }
        }

        let mut cars_behind = Vec::with_capacity(2);
        if let Some(b1) = find_by_pos(player.car_position.saturating_add(1)) {
            cars_behind.push(make_rival(1, b1, compute_signed_delta_ms(b1)));

            if let Some(b2) = find_by_pos(player.car_position.saturating_add(2)) {
                cars_behind.push(make_rival(2, b2, compute_signed_delta_ms(b2)));
            }
        }

        let teammate = teammate_car.map(|tm| {
            let rel = (tm.car_position as i16 - player.car_position as i16).clamp(-127, 127) as i8;
            make_rival(rel, tm, compute_signed_delta_ms(tm))
        });

        let total_active = sorted.len().max(player.car_position as usize) as u8;
        Some(RacePositionExport {
            current_position: player.car_position,
            total_active_cars: total_active,
            current_lap_num: player.current_lap_num,
            delta_to_leader_s: (player.delta_to_race_leader_ms as f32) / 1000.0,
            delta_to_leader_ms: player.delta_to_race_leader_ms,
            delta_to_car_in_front_s: (player.delta_to_car_in_front_ms as f32) / 1000.0,
            delta_to_car_in_front_ms: player.delta_to_car_in_front_ms,
            penalties_s: player.penalties_s,
            num_pit_stops: player.num_pit_stops,
            cars_ahead,
            cars_behind,
            teammate,
        })
    }

    pub fn build_summary(
        &self,
        config: &AddonConfig,
        recent_laps_override: Option<usize>,
    ) -> SummaryExport {
        let window = recent_laps_override
            .unwrap_or(config.recent_laps_window)
            .clamp(1, 50);
        let start = self.completed_laps.len().saturating_sub(window);
        let recent_laps = self.completed_laps[start..]
            .iter()
            .map(|l| l.summary.clone())
            .collect();

        let session_info = self.session.as_ref().map(|s| {
            let pit_stop_window =
                if s.pit_stop_window_ideal_lap > 0 || s.pit_stop_window_latest_lap > 0 {
                    Some(PitStopWindowExport {
                        ideal_lap: s.pit_stop_window_ideal_lap,
                        latest_lap: s.pit_stop_window_latest_lap,
                        rejoin_position: s.pit_stop_rejoin_position,
                    })
                } else {
                    None
                };
            SessionInfoExport {
                session_uid: self.session_uid.unwrap_or(0).to_string(),
                track_id: s.track_id,
                track_name: self.current_track_display(),
                swofty_track_key: self.swofty_track_key.clone(),
                session_type_id: s.session_type_id,
                session_type: session_type_name(s.session_type_id).to_string(),
                track_length_m: s.track_length_m,
                total_laps: s.total_laps,
                weather_id: s.weather_id,
                weather: weather_name(s.weather_id).to_string(),
                track_temperature_c: s.track_temperature_c,
                air_temperature_c: s.air_temperature_c,
                safety_car_status_id: s.safety_car_status_id,
                safety_car_status: safety_car_status_name(s.safety_car_status_id).to_string(),
                forecast_accuracy: forecast_accuracy_name(s.forecast_accuracy_id).to_string(),
                weather_forecast: s.weather_forecast.clone(),
                pit_stop_window,
            }
        });

        let hotlap_csv_info = self
            .select_hotlap(config.hotlap_selection)
            .map(|(lap, sel_mode)| HotlapCsvInfo {
                lap_number: lap.summary.lap_number,
                selection_mode: sel_mode.to_string(),
                valid: lap.summary.valid,
                lap_time_ms: lap.summary.lap_time_ms,
                lap_time_str: lap.summary.lap_time_str.clone(),
                sampling_mode: lap.summary.sampling_mode.clone(),
                sample_count: lap.trace.len(),
            });

        SummaryExport {
            schema_version: 1,
            exported_at_utc: Utc::now().to_rfc3339(),
            udp_format: self.udp_format,
            session: session_info,
            race_position: self.build_race_position(),
            car_setup: self.car_setup.clone(),
            setup_and_pit_events: self.setup_and_pit_events.clone(),
            hotlap_csv_info,
            total_completed_laps: self.completed_laps.len(),
            recent_laps_window: window,
            recent_laps,
        }
    }
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "Track".to_string()
    } else {
        trimmed.to_string()
    }
}
