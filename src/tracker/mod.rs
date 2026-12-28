pub mod downsample;
pub mod stats;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{AddonConfig, HotlapSelectionMode};
use crate::protocol::DecodedPacket;
use crate::protocol::types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusSnapshot, CarTelemetrySnapshot, EventSnapshot,
    GridCarLapSnapshot, GridCarStatusSnapshot, GridParticipantSnapshot, LapDataSnapshot,
    MAX_GRID_CARS, MotionExSnapshot, MotionSnapshot, NO_TEAM_ID, SessionSnapshot, TyreSetsPacket,
    WeatherForecastSample, WheelValues, actual_tyre_compound_name, ers_deploy_mode_name_for_format,
    forecast_accuracy_name, fuel_mix_name, is_race_session, pit_status_name, result_status_name,
    safety_car_status_name, session_type_name, session_type_short, track_name,
    visual_tyre_compound_name, weather_name,
};
use crate::tracker::downsample::{LapTraceBuffer, TraceSample, render_trace_csv};
use crate::tracker::stats::{
    ActiveLapAccumulator, CompletedLap, ERS_MAX_ENERGY_J, LapSummaryRecord,
};

const SC_RED_FLAG_COOLDOWN_S: f32 = 20.0;
const DAMAGE_COOLDOWN_S: f32 = 15.0;
const WEATHER_LIVE_COOLDOWN_S: f32 = 45.0;
const WEATHER_FORECAST_COOLDOWN_S: f32 = 120.0;
const EMERGENCY_SUPPRESS_INTERVAL_S: f32 = 30.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PitStopWindowExport {
    pub ideal_lap: u8,
    pub latest_lap: u8,
    pub rejoin_position: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AeroDamageExport {
    pub front_left_wing_pct: u8,
    pub front_right_wing_pct: u8,
    pub rear_wing_pct: u8,
    pub floor_pct: u8,
    pub diffuser_pct: u8,
    pub sidepod_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemFaultsExport {
    pub drs_fault: bool,
    pub ers_fault: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PowerUnitDurabilityExport {
    pub gearbox_damage_pct: u8,
    pub engine_damage_pct: u8,
    pub ice_wear_pct: u8,
    pub mguh_wear_pct: u8,
    pub mguk_wear_pct: u8,
    pub es_wear_pct: u8,
    pub ce_wear_pct: u8,
    pub tc_wear_pct: u8,
    pub engine_blown: bool,
    pub engine_seized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarDamageExport {
    pub tyres_wear_pct: WheelValues<f32>,
    pub tyres_damage_pct: WheelValues<u8>,
    pub brakes_damage_pct: WheelValues<u8>,
    pub tyre_blisters_pct: WheelValues<u8>,
    pub aero: AeroDamageExport,
    pub faults: SystemFaultsExport,
    pub power_unit: PowerUnitDurabilityExport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuelAndErsExport {
    pub fuel_mix_id: u8,
    pub fuel_mix: String,
    pub fuel_in_tank_kg: f32,
    pub fuel_capacity_kg: f32,
    pub fuel_remaining_laps: f32,
    pub ers_store_energy_j: f32,
    pub ers_store_pct: f32,
    pub ers_deploy_mode_id: u8,
    pub ers_deploy_mode: String,
    pub ers_deployed_this_lap_mj: f32,
    pub ers_harvested_mguk_this_lap_mj: f32,
    pub ers_harvested_mguh_this_lap_mj: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ers_harvest_limit_per_lap_mj: Option<f32>,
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
    /// Whole-lap delta relative to player (`target_lap - player_lap`, non-zero indicates lapped car).
    #[serde(default)]
    pub laps_delta: i16,
    #[serde(default)]
    pub result_status: String,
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
    #[serde(default)]
    pub num_safety_car_periods: u8,
    #[serde(default)]
    pub num_virtual_safety_car_periods: u8,
    #[serde(default)]
    pub num_red_flag_periods: u8,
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
pub struct LiveTyresExport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_compound_id: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_compound: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_compound_id: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_compound: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_laps: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wear_pct: Option<WheelValues<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_temp_c: Option<WheelValues<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_temp_c: Option<WheelValues<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure_psi: Option<WheelValues<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TyreCompoundAvailability {
    pub visual_compound_id: u8,
    pub visual_compound: String,
    pub actual_compound_id: u8,
    pub actual_compound: String,
    pub available_total: u8,
    pub available_unfitted: u8,
    pub fresh_unfitted: u8,
    pub used_unfitted: u8,
    pub fitted_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_unfitted_wear_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unfitted_life_span_laps: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TyreSetExport {
    pub index: u8,
    pub actual_compound_id: u8,
    pub actual_compound: String,
    pub visual_compound_id: u8,
    pub visual_compound: String,
    pub wear_pct: u8,
    pub available: bool,
    pub fitted: bool,
    pub life_span_laps: u8,
    pub usable_life_laps: u8,
    pub lap_delta_ms: i16,
    pub recommended_session_id: u8,
    pub recommended_session: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TyreSetsExport {
    pub fitted_index: u8,
    pub available_summary: Vec<TyreCompoundAvailability>,
    pub sets: Vec<TyreSetExport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryExport {
    pub schema_version: u32,
    pub exported_at_utc: String,
    pub udp_format: u16,
    pub session: Option<SessionInfoExport>,
    #[serde(default)]
    pub race_position: Option<RacePositionExport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_tyres: Option<LiveTyresExport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tyre_sets: Option<TyreSetsExport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuel_and_ers: Option<FuelAndErsExport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub car_damage: Option<CarDamageExport>,
    pub car_setup: Option<CarSetupSnapshot>,
    pub setup_and_pit_events: Vec<SetupPitEvent>,
    pub hotlap_csv_info: Option<HotlapCsvInfo>,
    pub total_completed_laps: usize,
    pub recent_laps_window: usize,
    pub recent_laps: Vec<LapSummaryRecord>,
}

/// Automatic race-strategy briefing trigger emitted during races/sprints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutoStrategyTrigger {
    LapInterval {
        completed_lap: u8,
        total_laps: u8,
        interval: u8,
    },
    SafetyCar {
        lap: u8,
        total_laps: u8,
        is_vsc: bool,
    },
    RedFlag {
        lap: u8,
        total_laps: u8,
    },
    CarDamage {
        lap: u8,
        total_laps: u8,
        detail: String,
        #[serde(default)]
        terminal: bool,
    },
    FinalLaps {
        completed_lap: u8,
        remaining_laps: u8,
        total_laps: u8,
    },
    WeatherChange {
        lap: u8,
        total_laps: u8,
        is_forecast: bool,
        from_weather: String,
        to_weather: String,
        lead_time_min: u8,
        rain_percentage: u8,
    },
}

impl AutoStrategyTrigger {
    pub fn source_tag(&self) -> &'static str {
        match self {
            Self::LapInterval { .. } => "auto_strategy:lap_interval",
            Self::SafetyCar { is_vsc: false, .. } => "auto_strategy:safety_car",
            Self::SafetyCar { is_vsc: true, .. } => "auto_strategy:vsc",
            Self::RedFlag { .. } => "auto_strategy:red_flag",
            Self::CarDamage { .. } => "auto_strategy:car_damage",
            Self::FinalLaps { .. } => "auto_strategy:final_laps",
            Self::WeatherChange { .. } => "auto_strategy:weather",
        }
    }

    pub fn priority(&self) -> u8 {
        auto_strategy_source_priority(self.source_tag())
    }
}

pub fn auto_strategy_source_priority(source: &str) -> u8 {
    match source {
        "auto_strategy:red_flag" => 5,
        "auto_strategy:safety_car" => 4,
        "auto_strategy:vsc" | "auto_strategy:car_damage" | "auto_strategy:weather" => 3,
        "auto_strategy:final_laps" => 2,
        "auto_strategy:lap_interval" => 1,
        _ => 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WeatherTier {
    Dry,
    LightRain,
    HeavyRain,
}

fn weather_tier(weather_id: u8) -> WeatherTier {
    match weather_id {
        0..=2 => WeatherTier::Dry,
        3 => WeatherTier::LightRain,
        _ => WeatherTier::HeavyRain,
    }
}

/// Actions recommended by the tracker after ingesting a UDP packet.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TrackerTrigger {
    pub export_summary: bool,
    pub export_hotlap: bool,
    pub completed_lap: Option<u8>,
    pub auto_strategy: Option<AutoStrategyTrigger>,
    pub ended_session: Option<crate::memory::SessionMemorySnapshot>,
}

#[derive(Debug, Default, Clone, Copy)]
struct DamageBaseline {
    fl_wing: u8,
    fr_wing: u8,
    rear_wing: u8,
    floor: u8,
    diffuser: u8,
    sidepod: u8,
    last_tyres_damage: [u8; 4],
    drs_fault: bool,
    ers_fault: bool,
    engine_blown: bool,
    engine_seized: bool,
}

impl DamageBaseline {
    fn from_snapshot(d: CarDamageSnapshot) -> Self {
        Self {
            fl_wing: d.front_left_wing_damage_pct,
            fr_wing: d.front_right_wing_damage_pct,
            rear_wing: d.rear_wing_damage_pct,
            floor: d.floor_damage_pct,
            diffuser: d.diffuser_damage_pct,
            sidepod: d.sidepod_damage_pct,
            last_tyres_damage: d.tyres_damage_pct,
            drs_fault: d.drs_fault,
            ers_fault: d.ers_fault,
            engine_blown: d.engine_blown,
            engine_seized: d.engine_seized,
        }
    }
}

/// Zero-allocation sliding-window accumulator for coalescing back-to-back non-terminal damage hits.
#[derive(Debug, Clone, Copy)]
struct PendingDamageIncident {
    pre_burst_baseline: DamageBaseline,
    first_triggered_time_s: f32,
    last_triggered_time_s: f32,
    /// Peak `(latest_cur_pct, max_jump_or_100)` recorded for each wheel `[RL, RR, FL, FR]`.
    tyre_spikes: [Option<(u8, u8)>; 4],
    saw_drs_fault: bool,
    saw_ers_fault: bool,
}

fn cooldown_elapsed(last: Option<f32>, now_s: f32, cooldown_s: f32) -> bool {
    match last {
        None => true,
        Some(prev) => now_s < prev || (now_s - prev) >= cooldown_s,
    }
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
    pub latest_tyre_sets: Option<TyreSetsPacket>,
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

    // Auto-strategy state machine (reset per session).
    prev_safety_car_status_id: Option<u8>,
    prev_num_sc_periods: Option<u8>,
    prev_num_vsc_periods: Option<u8>,
    prev_num_red_flag_periods: Option<u8>,
    damage_baseline: Option<DamageBaseline>,
    pending_damage: Option<PendingDamageIncident>,
    prev_lap_distance_m: Option<f32>,
    last_full_sc_trigger_time_s: Option<f32>,
    last_vsc_trigger_time_s: Option<f32>,
    last_red_flag_trigger_time_s: Option<f32>,
    last_damage_trigger_time_s: Option<f32>,
    last_emergency_trigger_time_s: Option<f32>,
    last_auto_lap_interval_fired: Option<u8>,
    final_laps_fired: bool,
    prev_weather_id: Option<u8>,
    last_weather_live_trigger_time_s: Option<f32>,
    last_weather_forecast_trigger_time_s: Option<f32>,
    last_forecast_weather_tier: Option<WeatherTier>,
    session_summary_flushed: bool,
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
            latest_tyre_sets: None,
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
            prev_safety_car_status_id: None,
            prev_num_sc_periods: None,
            prev_num_vsc_periods: None,
            prev_num_red_flag_periods: None,
            damage_baseline: None,
            pending_damage: None,
            prev_lap_distance_m: None,
            last_full_sc_trigger_time_s: None,
            last_vsc_trigger_time_s: None,
            last_red_flag_trigger_time_s: None,
            last_damage_trigger_time_s: None,
            last_emergency_trigger_time_s: None,
            last_auto_lap_interval_fired: None,
            final_laps_fired: false,
            prev_weather_id: None,
            last_weather_live_trigger_time_s: None,
            last_weather_forecast_trigger_time_s: None,
            last_forecast_weather_tier: None,
            session_summary_flushed: false,
        }
    }

    pub fn clear_session(&mut self) {
        let packets = self.packets_received;
        *self = Self::new();
        self.packets_received = packets;
    }

    /// Build a compact session summary snapshot (zero LLM cost) for persisting into persona race memory.
    pub fn build_session_memory_snapshot(&self) -> Option<crate::memory::SessionMemorySnapshot> {
        let sess = self.session.as_ref()?;
        if self.completed_laps.is_empty() && self.setup_and_pit_events.is_empty() {
            return None;
        }
        let track_name = self.current_track_display();
        let session_type = session_type_name(sess.session_type_id).to_string();
        let weather = weather_name(sess.weather_id).to_string();

        let best_valid = self
            .completed_laps
            .iter()
            .filter(|l| l.summary.valid && l.summary.lap_time_ms > 0)
            .min_by_key(|l| l.summary.lap_time_ms);

        #[derive(Default)]
        struct CompoundAcc {
            laps: u16,
            wear_sum: f32,
            wear_n: u16,
            temp_sum: f32,
            temp_n: u16,
            psi_sum: f32,
            psi_n: u16,
        }
        let mut comp_acc: std::collections::BTreeMap<String, CompoundAcc> =
            std::collections::BTreeMap::new();
        let mut fuel_sum = 0.0_f32;
        let mut fuel_cnt = 0u16;
        let mut ers_sum = 0.0_f32;
        let mut ers_cnt = 0u16;

        for lap in &self.completed_laps {
            let s = &lap.summary;
            let comp_name = if !s.tyres.visual_compound.is_empty() {
                s.tyres.visual_compound.clone()
            } else if !s.tyres.actual_compound.is_empty() {
                s.tyres.actual_compound.clone()
            } else {
                "Unknown".to_string()
            };
            let entry = comp_acc.entry(comp_name).or_default();
            entry.laps += 1;

            let wear_avg = (s.tyres.wear_delta_pct.rl
                + s.tyres.wear_delta_pct.rr
                + s.tyres.wear_delta_pct.fl
                + s.tyres.wear_delta_pct.fr)
                / 4.0;
            if wear_avg.is_finite() && wear_avg > 0.0 {
                entry.wear_sum += wear_avg;
                entry.wear_n += 1;
            }
            let core_avg = (s.tyres.inner_temp_avg_c.rl
                + s.tyres.inner_temp_avg_c.rr
                + s.tyres.inner_temp_avg_c.fl
                + s.tyres.inner_temp_avg_c.fr)
                / 4.0;
            if core_avg.is_finite() && core_avg > 10.0 {
                entry.temp_sum += core_avg;
                entry.temp_n += 1;
            }
            if !lap.trace.is_empty() {
                let mut psi_sum = 0.0_f32;
                let mut psi_n = 0usize;
                for sample in &lap.trace {
                    let avg_p = (sample.tyre_psi[0]
                        + sample.tyre_psi[1]
                        + sample.tyre_psi[2]
                        + sample.tyre_psi[3])
                        / 4.0;
                    if avg_p.is_finite() && avg_p > 10.0 {
                        psi_sum += avg_p;
                        psi_n += 1;
                    }
                }
                if psi_n > 0 {
                    entry.psi_sum += psi_sum / (psi_n as f32);
                    entry.psi_n += 1;
                }
            }

            if s.strategy.fuel_used_kg.is_finite() && s.strategy.fuel_used_kg > 0.05 {
                fuel_sum += s.strategy.fuel_used_kg;
                fuel_cnt += 1;
            }
            if s.strategy.ers_net_energy_mj.is_finite() {
                ers_sum += s.strategy.ers_net_energy_mj;
                ers_cnt += 1;
            }
        }

        let compound_stats = comp_acc
            .into_iter()
            .map(|(compound, acc)| crate::memory::CompoundSessionStats {
                compound,
                laps: acc.laps,
                avg_wear_pct_per_lap: (acc.wear_n > 0).then(|| acc.wear_sum / f32::from(acc.wear_n)),
                avg_core_temp_c: (acc.temp_n > 0).then(|| acc.temp_sum / f32::from(acc.temp_n)),
                avg_hot_psi: (acc.psi_n > 0).then(|| acc.psi_sum / f32::from(acc.psi_n)),
            })
            .collect();

        let pit_stops = self
            .latest_lap
            .map(|l| l.num_pit_stops)
            .unwrap_or_else(|| {
                self.setup_and_pit_events
                    .iter()
                    .filter(|e| e.reason.contains("pit"))
                    .count()
                    .min(255) as u8
            });
        let final_position = self
            .cached_race_position
            .as_ref()
            .map(|rp| rp.current_position)
            .or_else(|| self.latest_lap.map(|l| l.car_position))
            .filter(|&p| p > 0);
        let total_cars = self
            .cached_race_position
            .as_ref()
            .map(|rp| rp.total_active_cars)
            .or_else(|| {
                let n = self.latest_participants.len();
                (n > 0).then_some(n.min(255) as u8)
            });

        Some(crate::memory::SessionMemorySnapshot {
            track_name,
            session_type,
            weather,
            track_temp_c: sess.track_temperature_c,
            completed_laps: self.completed_laps.len().min(u16::MAX as usize) as u16,
            fastest_valid_lap_ms: best_valid.map(|l| l.summary.lap_time_ms),
            fastest_s1_ms: best_valid.map(|l| l.summary.sector1_ms),
            fastest_s2_ms: best_valid.map(|l| l.summary.sector2_ms),
            fastest_s3_ms: best_valid.map(|l| l.summary.sector3_ms),
            compound_stats,
            avg_fuel_kg_per_lap: (fuel_cnt > 0).then(|| fuel_sum / f32::from(fuel_cnt)),
            avg_ers_net_mj_per_lap: (ers_cnt > 0).then(|| ers_sum / f32::from(ers_cnt)),
            pit_stops,
            sc_periods: sess.num_safety_car_periods,
            vsc_periods: sess.num_virtual_safety_car_periods,
            red_flag_periods: sess.num_red_flag_periods,
            final_position,
            total_cars,
            raw_archive_hint: self
                .session_folder_name
                .as_ref()
                .map(|f| format!("sessions/{f}/")),
        })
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
            | DecodedPacket::Event(h, _)
            | DecodedPacket::Participants(h, _)
            | DecodedPacket::CarSetup(h, _)
            | DecodedPacket::CarTelemetry(h, _)
            | DecodedPacket::CarStatus(h, _)
            | DecodedPacket::CarDamage(h, _)
            | DecodedPacket::TyreSets(h, _)
            | DecodedPacket::MotionEx(h, _)
            | DecodedPacket::SwoftyTrack(h, _)
            | DecodedPacket::Ignored(h) => *h,
        };

        let mut trigger = TrackerTrigger::default();

        // Detect new session UID and reset per-session state cleanly (flushing outgoing summary first).
        if hdr.session_uid != 0 {
            if let Some(prev_uid) = self.session_uid {
                if prev_uid != hdr.session_uid {
                    if !self.session_summary_flushed {
                        trigger.ended_session = self.build_session_memory_snapshot();
                    }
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

        let is_ignored = matches!(packet, DecodedPacket::Ignored(_));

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
            DecodedPacket::Event(_, ev) => match ev {
                EventSnapshot::RedFlag => {
                    if self.can_auto_strategize_red_flag(config)
                        && cooldown_elapsed(
                            self.last_red_flag_trigger_time_s,
                            hdr.session_time,
                            SC_RED_FLAG_COOLDOWN_S,
                        )
                    {
                        self.fire_red_flag(&mut trigger, hdr.session_time);
                    }
                }
                EventSnapshot::SafetyCar {
                    safety_car_type,
                    event_type,
                } => {
                    if event_type == 0 && (safety_car_type == 1 || safety_car_type == 2) {
                        let is_vsc = safety_car_type == 2;
                        self.maybe_fire_safety_car(config, &mut trigger, hdr.session_time, is_vsc);
                    }
                }
                EventSnapshot::Flashback {
                    flashback_frame_identifier,
                    ..
                } => {
                    self.active_lap.on_flashback();
                    if self
                        .active_lap
                        .start_frame_id
                        .is_some_and(|sf| flashback_frame_identifier < sf)
                    {
                        self.active_lap.start_frame_id = Some(flashback_frame_identifier);
                    }
                    self.cancel_pending_damage_for_flashback();
                    self.last_damage_trigger_time_s = None;
                    self.last_emergency_trigger_time_s = None;
                    self.last_weather_live_trigger_time_s = None;
                    self.last_weather_forecast_trigger_time_s = None;
                    self.last_forecast_weather_tier = None;
                }
                EventSnapshot::Other(code) => {
                    if code == *b"SEND"
                        && !self.session_summary_flushed
                        && let Some(snap) = self.build_session_memory_snapshot()
                    {
                        trigger.ended_session = Some(snap);
                        self.session_summary_flushed = true;
                    }
                }
            },
            DecodedPacket::Session(_, s) => {
                let first_session = self.session.is_none();
                let prev_weather_id = self.prev_weather_id;
                let weather_changed = self
                    .session
                    .as_ref()
                    .is_some_and(|prev| prev.weather_id != s.weather_id);
                let sc_changed = self
                    .session
                    .as_ref()
                    .is_some_and(|prev| prev.safety_car_status_id != s.safety_car_status_id);

                // Reset Lap 1 fuel/ERS accumulators cleanly when exiting Formation Lap (3 -> 0).
                if self.prev_safety_car_status_id == Some(3) && s.safety_car_status_id == 0 {
                    let cur_fuel = self.latest_status.map(|st| st.fuel_in_tank_kg);
                    self.active_lap
                        .reset_fuel_and_ers(cur_fuel, Some(hdr.frame_identifier));
                }

                let prev_sc_status = self.prev_safety_car_status_id;
                let prev_sc_cnt = self.prev_num_sc_periods;
                let prev_vsc_cnt = self.prev_num_vsc_periods;
                let prev_rf_cnt = self.prev_num_red_flag_periods;

                let sc_status_id = s.safety_car_status_id;
                let num_sc = s.num_safety_car_periods;
                let num_vsc = s.num_virtual_safety_car_periods;
                let num_rf = s.num_red_flag_periods;

                self.prev_safety_car_status_id = Some(sc_status_id);
                self.prev_num_sc_periods = Some(num_sc);
                self.prev_num_vsc_periods = Some(num_vsc);
                self.prev_num_red_flag_periods = Some(num_rf);
                self.prev_weather_id = Some(s.weather_id);
                self.session = Some(s);

                if first_session && self.car_setup.is_some() && !self.initial_setup_exported {
                    self.record_setup_event("session_initial_setup");
                    self.initial_setup_exported = true;
                    trigger.export_summary = true;
                } else if weather_changed || sc_changed {
                    trigger.export_summary = true;
                }

                // Cold-start seeding: do not fire SC/VSC/RedFlag/Weather on the very first Session packet.
                if !first_session {
                    let rf_inc = prev_rf_cnt.is_some_and(|p| num_rf > p);
                    let full_sc_now = prev_sc_status.is_some_and(|p| p != 1) && sc_status_id == 1
                        || prev_sc_cnt.is_some_and(|p| num_sc > p);
                    let vsc_now = prev_sc_status.is_some_and(|p| p != 2) && sc_status_id == 2
                        || prev_vsc_cnt.is_some_and(|p| num_vsc > p);

                    if rf_inc
                        && self.can_auto_strategize_red_flag(config)
                        && cooldown_elapsed(
                            self.last_red_flag_trigger_time_s,
                            hdr.session_time,
                            SC_RED_FLAG_COOLDOWN_S,
                        )
                    {
                        self.fire_red_flag(&mut trigger, hdr.session_time);
                    } else if full_sc_now {
                        self.maybe_fire_safety_car(config, &mut trigger, hdr.session_time, false);
                    } else if vsc_now {
                        self.maybe_fire_safety_car(config, &mut trigger, hdr.session_time, true);
                    }

                    self.evaluate_weather_trigger(
                        prev_weather_id,
                        config,
                        hdr.session_time,
                        &mut trigger,
                    );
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
                self.evaluate_damage_trigger(dmg, config, hdr.session_time, &mut trigger);
            }
            DecodedPacket::TyreSets(_, ts) => {
                // PacketTyreSetsData cycles across all cars at 20Hz; only retain the player's car.
                if ts.car_index == hdr.player_car_index {
                    let structurally_changed = match self.latest_tyre_sets {
                        None => true,
                        Some(prev) => {
                            prev.fitted_index != ts.fitted_index
                                || prev.sets.iter().zip(ts.sets.iter()).any(|(a, b)| {
                                    a.actual_tyre_compound != b.actual_tyre_compound
                                        || a.visual_tyre_compound != b.visual_tyre_compound
                                        || a.available != b.available
                                        || a.fitted != b.fitted
                                })
                        }
                    };
                    self.latest_tyre_sets = Some(ts);
                    if structurally_changed {
                        trigger.export_summary = true;
                    }
                }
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

                let driving = self.is_actively_driving();
                self.active_lap
                    .observe_car_status(st, hdr.frame_identifier, driving);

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
                let prev_dist = self.prev_lap_distance_m;
                self.prev_lap_distance_m = Some(lap.lap_distance_m);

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

                let cur_fuel = self.latest_status.map(|s| s.fuel_in_tank_kg);

                // Detect lap transition.
                match self.active_lap.lap_number {
                    None => {
                        if lap.current_lap_num > 0 {
                            self.active_lap.start_lap(
                                lap.current_lap_num,
                                self.latest_damage.map(|d| d.tyres_wear_pct),
                                cur_fuel,
                                Some(hdr.frame_identifier),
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
                                self.udp_format,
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
                            cur_fuel,
                            Some(hdr.frame_identifier),
                        );
                    }
                    Some(prev_lap) if lap.current_lap_num < prev_lap && lap.current_lap_num > 0 => {
                        // Session restart or flashback across start/finish line.
                        self.trace_buf.reset();
                        self.completed_laps
                            .retain(|l| l.summary.lap_number < lap.current_lap_num);
                        self.last_race_pos_lap = None;
                        if self
                            .last_auto_lap_interval_fired
                            .is_some_and(|l| l >= lap.current_lap_num)
                        {
                            self.last_auto_lap_interval_fired = None;
                        }
                        if let Some(s) = &self.session {
                            let remaining = s.total_laps.saturating_sub(lap.current_lap_num - 1);
                            if remaining > config.auto_strategy_final_laps_count {
                                self.final_laps_fired = false;
                            }
                        }
                        self.cancel_pending_damage_for_flashback();
                        self.last_damage_trigger_time_s = None;
                        self.last_emergency_trigger_time_s = None;
                        self.active_lap.start_lap(
                            lap.current_lap_num,
                            self.latest_damage.map(|d| d.tyres_wear_pct),
                            cur_fuel,
                            Some(hdr.frame_identifier),
                        );
                    }
                    Some(_) => {
                        // Detect Lap 1 crossing start line (negative pre-start distance -> >= 0.0).
                        if lap.current_lap_num == 1
                            && prev_dist.is_some_and(|d| d < 0.0)
                            && lap.lap_distance_m >= 0.0
                        {
                            self.active_lap
                                .reset_fuel_and_ers(cur_fuel, Some(hdr.frame_identifier));
                        }
                        // Same-lap flashback detection: reset invalid/sector flags before re-observing.
                        if let Some(pd) = prev_dist
                            && lap.lap_distance_m >= 0.0
                            && lap.lap_distance_m + 20.0 < pd
                        {
                            self.active_lap.on_flashback();
                            if self
                                .active_lap
                                .start_frame_id
                                .is_some_and(|sf| hdr.frame_identifier < sf)
                            {
                                self.active_lap.start_frame_id = Some(hdr.frame_identifier);
                            }
                            self.cancel_pending_damage_for_flashback();
                            self.last_damage_trigger_time_s = None;
                            self.last_emergency_trigger_time_s = None;
                        }
                    }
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

                if let Some(finished_lap_num) = trigger.completed_lap {
                    self.evaluate_lap_completion_trigger(
                        finished_lap_num,
                        config,
                        hdr.session_time,
                        &mut trigger,
                    );
                }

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

        if !is_ignored {
            self.maybe_flush_pending_damage(config, hdr.session_time, &mut trigger);
        }

        if trigger.auto_strategy.is_some() {
            trigger.export_summary = true;
        }

        trigger
    }

    fn set_auto_strategy(trigger: &mut TrackerTrigger, candidate: AutoStrategyTrigger) {
        let replace = trigger
            .auto_strategy
            .as_ref()
            .is_none_or(|cur| candidate.priority() >= cur.priority());
        if replace {
            trigger.auto_strategy = Some(candidate);
        }
    }

    fn is_race_auto_enabled(&self, config: &AddonConfig) -> bool {
        config.auto_strategy_enabled
            && self
                .session
                .as_ref()
                .is_some_and(|s| is_race_session(s.session_type_id))
    }

    fn can_auto_strategize_common(&self, config: &AddonConfig, allow_garage: bool) -> bool {
        if !self.is_race_auto_enabled(config) {
            return false;
        }
        if let Some(s) = &self.session {
            if s.game_paused || s.is_spectating || s.safety_car_status_id == 3 {
                return false;
            }
        } else {
            return false;
        }
        if let Some(lap) = self.latest_lap {
            if lap.result_status != 2 && lap.result_status != 0 {
                return false;
            }
            if !allow_garage && lap.driver_status == 0 {
                return false;
            }
            if lap.current_lap_num == 1 && lap.lap_distance_m < 0.0 {
                return false;
            }
        }
        true
    }

    fn can_auto_strategize_red_flag(&self, config: &AddonConfig) -> bool {
        config.auto_strategy_on_red_flag && self.can_auto_strategize_common(config, true)
    }

    fn cancel_pending_damage_for_flashback(&mut self) {
        if let Some(pending) = self.pending_damage.take() {
            self.damage_baseline = Some(pending.pre_burst_baseline);
        }
    }

    fn fire_red_flag(&mut self, trigger: &mut TrackerTrigger, session_time_s: f32) {
        // Red flag briefing reads latest car_damage; absorb any pending damage burst.
        self.pending_damage = None;
        let (lap, total_laps) = self.current_lap_and_total();
        self.last_red_flag_trigger_time_s = Some(session_time_s);
        self.last_emergency_trigger_time_s = Some(session_time_s);
        Self::set_auto_strategy(trigger, AutoStrategyTrigger::RedFlag { lap, total_laps });
    }

    fn maybe_fire_safety_car(
        &mut self,
        config: &AddonConfig,
        trigger: &mut TrackerTrigger,
        session_time_s: f32,
        is_vsc: bool,
    ) {
        if !config.auto_strategy_on_safety_car || !self.can_auto_strategize_common(config, false) {
            return;
        }
        let last_slot = if is_vsc {
            &mut self.last_vsc_trigger_time_s
        } else {
            &mut self.last_full_sc_trigger_time_s
        };
        if !cooldown_elapsed(*last_slot, session_time_s, SC_RED_FLAG_COOLDOWN_S) {
            return;
        }
        // Safety Car / VSC briefing reads latest car_damage; absorb any pending damage burst.
        self.pending_damage = None;
        *last_slot = Some(session_time_s);
        self.last_emergency_trigger_time_s = Some(session_time_s);
        let (lap, total_laps) = self.current_lap_and_total();
        Self::set_auto_strategy(
            trigger,
            AutoStrategyTrigger::SafetyCar {
                lap,
                total_laps,
                is_vsc,
            },
        );
    }

    fn evaluate_weather_trigger(
        &mut self,
        prev_weather_id: Option<u8>,
        config: &AddonConfig,
        session_time_s: f32,
        trigger: &mut TrackerTrigger,
    ) {
        if !config.auto_strategy_on_weather || !self.can_auto_strategize_common(config, false) {
            return;
        }
        // Do not consume weather dedupe/cooldown if a higher-priority trigger (Red Flag / Full SC) already owns this packet.
        if trigger.auto_strategy.as_ref().is_some_and(|cur| {
            cur.priority() > auto_strategy_source_priority("auto_strategy:weather")
        }) {
            return;
        }

        let Some(sess) = self.session.as_ref() else {
            return;
        };
        let cur_weather_id = sess.weather_id;
        let cur_tier = weather_tier(cur_weather_id);
        let session_type_id = sess.session_type_id;

        // 1. Live track weather crossed a strategy-relevant tier (Dry <-> Light Rain <-> Heavy Rain/Storm).
        if let Some(prev_id) = prev_weather_id
            && weather_tier(prev_id) != cur_tier
        {
            self.last_forecast_weather_tier = None;
            if cooldown_elapsed(
                self.last_weather_live_trigger_time_s,
                session_time_s,
                WEATHER_LIVE_COOLDOWN_S,
            ) {
                let cur_rain_pct = sess
                    .weather_forecast
                    .iter()
                    .find(|f| f.session_type_id == session_type_id && f.time_offset_min == 0)
                    .map(|f| f.rain_percentage)
                    .unwrap_or(0);
                self.last_weather_live_trigger_time_s = Some(session_time_s);
                self.last_emergency_trigger_time_s = Some(session_time_s);
                let (lap, total_laps) = self.current_lap_and_total();
                Self::set_auto_strategy(
                    trigger,
                    AutoStrategyTrigger::WeatherChange {
                        lap,
                        total_laps,
                        is_forecast: false,
                        from_weather: weather_name(prev_id).to_string(),
                        to_weather: weather_name(cur_weather_id).to_string(),
                        lead_time_min: 0,
                        rain_percentage: cur_rain_pct,
                    },
                );
            }
            return;
        }

        // 2. Upcoming weather forecast early warning within configured lead window.
        let lead_max = config.auto_strategy_weather_lead_min;
        if lead_max == 0 {
            return;
        }

        let earliest_shift = sess
            .weather_forecast
            .iter()
            .filter(|f| {
                f.session_type_id == session_type_id
                    && f.time_offset_min > 0
                    && f.time_offset_min <= lead_max
            })
            .filter_map(|f| {
                let f_tier = weather_tier(f.weather_id);
                if cur_tier == WeatherTier::Dry {
                    if f_tier != WeatherTier::Dry {
                        Some((
                            f.time_offset_min,
                            f_tier,
                            weather_name(f.weather_id),
                            f.rain_percentage,
                        ))
                    } else if f.rain_percentage >= 50 {
                        Some((
                            f.time_offset_min,
                            WeatherTier::LightRain,
                            "Light Rain",
                            f.rain_percentage,
                        ))
                    } else {
                        None
                    }
                } else if f_tier != cur_tier
                    && (f_tier != WeatherTier::Dry || f.rain_percentage <= 35)
                {
                    Some((
                        f.time_offset_min,
                        f_tier,
                        weather_name(f.weather_id),
                        f.rain_percentage,
                    ))
                } else {
                    None
                }
            })
            .min_by_key(|(offset, _, _, _)| *offset);

        let Some((lead_time_min, target_tier, target_label, rain_percentage)) = earliest_shift
        else {
            // Forecast cleared — reset dedupe so a future rain front can alert cleanly.
            self.last_forecast_weather_tier = None;
            return;
        };

        if self.last_forecast_weather_tier == Some(target_tier) {
            return;
        }
        if !cooldown_elapsed(
            self.last_weather_forecast_trigger_time_s,
            session_time_s,
            WEATHER_FORECAST_COOLDOWN_S,
        ) {
            return;
        }

        self.last_forecast_weather_tier = Some(target_tier);
        self.last_weather_forecast_trigger_time_s = Some(session_time_s);
        self.last_emergency_trigger_time_s = Some(session_time_s);
        let (lap, total_laps) = self.current_lap_and_total();
        Self::set_auto_strategy(
            trigger,
            AutoStrategyTrigger::WeatherChange {
                lap,
                total_laps,
                is_forecast: true,
                from_weather: weather_name(cur_weather_id).to_string(),
                to_weather: target_label.to_string(),
                lead_time_min,
                rain_percentage,
            },
        );
    }

    fn advance_damage_baseline(
        base: &mut DamageBaseline,
        dmg: CarDamageSnapshot,
        threshold: u8,
        new_drs_fault: bool,
        new_ers_fault: bool,
        new_blown: bool,
        new_seized: bool,
    ) {
        if dmg.front_left_wing_damage_pct.saturating_sub(base.fl_wing) >= threshold {
            base.fl_wing = dmg.front_left_wing_damage_pct;
        }
        if dmg.front_right_wing_damage_pct.saturating_sub(base.fr_wing) >= threshold {
            base.fr_wing = dmg.front_right_wing_damage_pct;
        }
        if dmg.rear_wing_damage_pct.saturating_sub(base.rear_wing) >= threshold {
            base.rear_wing = dmg.rear_wing_damage_pct;
        }
        if dmg.floor_damage_pct.saturating_sub(base.floor) >= threshold {
            base.floor = dmg.floor_damage_pct;
        }
        if dmg.diffuser_damage_pct.saturating_sub(base.diffuser) >= threshold {
            base.diffuser = dmg.diffuser_damage_pct;
        }
        if dmg.sidepod_damage_pct.saturating_sub(base.sidepod) >= threshold {
            base.sidepod = dmg.sidepod_damage_pct;
        }
        if new_drs_fault {
            base.drs_fault = true;
        }
        if new_ers_fault {
            base.ers_fault = true;
        }
        if new_blown {
            base.engine_blown = true;
        }
        if new_seized {
            base.engine_seized = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn format_damage_detail(
        base: &DamageBaseline,
        dmg: &CarDamageSnapshot,
        threshold: u8,
        tyre_spikes: &[Option<(u8, u8)>; 4],
        drs_fault: bool,
        ers_fault: bool,
        engine_blown: bool,
        engine_seized: bool,
    ) -> String {
        let mut parts = Vec::new();
        let aero_checks = [
            ("FL wing", dmg.front_left_wing_damage_pct, base.fl_wing),
            ("FR wing", dmg.front_right_wing_damage_pct, base.fr_wing),
            ("Rear wing", dmg.rear_wing_damage_pct, base.rear_wing),
            ("Floor", dmg.floor_damage_pct, base.floor),
            ("Diffuser", dmg.diffuser_damage_pct, base.diffuser),
            ("Sidepod", dmg.sidepod_damage_pct, base.sidepod),
        ];
        for (name, cur, prev) in aero_checks {
            let delta = cur.saturating_sub(prev);
            if delta >= threshold {
                parts.push(format!("{name} {cur}% (+{delta}%)"));
            }
        }
        let wheel_names = ["RL tyre", "RR tyre", "FL tyre", "FR tyre"];
        for (i, wname) in wheel_names.iter().enumerate() {
            if let Some((cur, delta)) = tyre_spikes[i] {
                if cur == 100 {
                    parts.push(format!("{wname} puncture (100%)"));
                } else {
                    parts.push(format!("{wname} damage {cur}% (+{delta}%)"));
                }
            }
        }
        if drs_fault {
            parts.push("DRS fault".to_string());
        }
        if ers_fault {
            parts.push("ERS fault".to_string());
        }
        if engine_blown {
            parts.push("Engine blown".to_string());
        }
        if engine_seized {
            parts.push("Engine seized".to_string());
        }
        parts.join(", ")
    }

    fn evaluate_damage_trigger(
        &mut self,
        dmg: CarDamageSnapshot,
        config: &AddonConfig,
        session_time_s: f32,
        trigger: &mut TrackerTrigger,
    ) {
        let Some(mut base) = self.damage_baseline else {
            // Cold-start seeding: do not trigger on pre-existing damage at attach time.
            self.damage_baseline = Some(DamageBaseline::from_snapshot(dmg));
            return;
        };

        let threshold = config.auto_strategy_damage_threshold_pct.max(1);

        // Always reset aero baselines downward (e.g. pit wing replacement or flashback).
        let mut has_aero_jump = false;
        let aero_checks = [
            (dmg.front_left_wing_damage_pct, &mut base.fl_wing),
            (dmg.front_right_wing_damage_pct, &mut base.fr_wing),
            (dmg.rear_wing_damage_pct, &mut base.rear_wing),
            (dmg.floor_damage_pct, &mut base.floor),
            (dmg.diffuser_damage_pct, &mut base.diffuser),
            (dmg.sidepod_damage_pct, &mut base.sidepod),
        ];
        for (cur, prev_ref) in aero_checks {
            if cur < *prev_ref {
                *prev_ref = cur;
            } else if cur.saturating_sub(*prev_ref) >= threshold {
                has_aero_jump = true;
            }
        }

        // Four-wheel tyre damage: ONLY sudden single-step jumps or punctures (== 100%)
        // so gradual wear coupled with m_tyresWear does not cause false alarms every stint.
        let mut new_tyre_spikes = [None; 4];
        let mut has_tyre_spike = false;
        let mut tyre_repaired = [false; 4];
        for i in 0..4 {
            let cur = dmg.tyres_damage_pct[i];
            let prev = base.last_tyres_damage[i];
            if cur < prev {
                tyre_repaired[i] = true;
            }
            let jump = cur.saturating_sub(prev);
            if (cur == 100 && prev < 100) || jump >= threshold {
                new_tyre_spikes[i] = Some((cur, jump));
                has_tyre_spike = true;
            }
            base.last_tyres_damage[i] = cur;
        }

        // Clear fault flags if repaired/rewound.
        if !dmg.drs_fault {
            base.drs_fault = false;
        }
        if !dmg.ers_fault {
            base.ers_fault = false;
        }
        if !dmg.engine_blown {
            base.engine_blown = false;
        }
        if !dmg.engine_seized {
            base.engine_seized = false;
        }

        let new_drs_fault = dmg.drs_fault && !base.drs_fault;
        let new_ers_fault = dmg.ers_fault && !base.ers_fault;
        let new_blown = dmg.engine_blown && !base.engine_blown;
        let new_seized = dmg.engine_seized && !base.engine_seized;
        let terminal = new_blown || new_seized;

        // Reconcile pending burst against pit repairs / downward rollbacks.
        if let Some(mut pending) = self.pending_damage {
            for (i, repaired) in tyre_repaired.iter().enumerate() {
                if *repaired {
                    pending.tyre_spikes[i] = None;
                }
            }
            if !dmg.drs_fault {
                pending.saw_drs_fault = false;
            }
            if !dmg.ers_fault {
                pending.saw_ers_fault = false;
            }
            let pre = &pending.pre_burst_baseline;
            let any_aero_above_pre = dmg.front_left_wing_damage_pct.saturating_sub(pre.fl_wing)
                >= threshold
                || dmg.front_right_wing_damage_pct.saturating_sub(pre.fr_wing) >= threshold
                || dmg.rear_wing_damage_pct.saturating_sub(pre.rear_wing) >= threshold
                || dmg.floor_damage_pct.saturating_sub(pre.floor) >= threshold
                || dmg.diffuser_damage_pct.saturating_sub(pre.diffuser) >= threshold
                || dmg.sidepod_damage_pct.saturating_sub(pre.sidepod) >= threshold;
            let any_tyre_pending = pending.tyre_spikes.iter().any(Option::is_some);
            if !any_aero_above_pre
                && !any_tyre_pending
                && !pending.saw_drs_fault
                && !pending.saw_ers_fault
            {
                self.pending_damage = None;
            } else {
                self.pending_damage = Some(pending);
            }
        }

        let has_incident =
            has_aero_jump || has_tyre_spike || new_drs_fault || new_ers_fault || terminal;

        // Always persist downward resets and latest tyre snapshot.
        self.damage_baseline = Some(base);

        if !has_incident || !config.auto_strategy_on_damage {
            return;
        }

        // Terminal engine failures may arrive while status transitions to retired/DNF.
        let eligible = if terminal {
            self.is_race_auto_enabled(config)
                && self.session.as_ref().is_some_and(|s| {
                    !s.game_paused && !s.is_spectating && s.safety_car_status_id != 3
                })
        } else {
            self.can_auto_strategize_common(config, false)
        };
        if !eligible {
            return;
        }

        // Case A: Terminal engine failure fires immediately, absorbing any pending burst details.
        if terminal {
            let pending = self.pending_damage.take();
            let eff_base = pending.map(|p| p.pre_burst_baseline).unwrap_or(base);
            let mut merged_spikes = new_tyre_spikes;
            let mut merged_drs = new_drs_fault;
            let mut merged_ers = new_ers_fault;
            if let Some(p) = pending {
                for i in 0..4 {
                    merged_spikes[i] = match (p.tyre_spikes[i], merged_spikes[i]) {
                        (Some((pc, pj)), Some((nc, nj))) => Some((nc.max(pc), nj.max(pj))),
                        (Some(prev), None) => Some(prev),
                        (None, new_opt) => new_opt,
                    };
                }
                merged_drs |= p.saw_drs_fault;
                merged_ers |= p.saw_ers_fault;
            }
            let detail = Self::format_damage_detail(
                &eff_base,
                &dmg,
                threshold,
                &merged_spikes,
                merged_drs,
                merged_ers,
                new_blown,
                new_seized,
            );
            let mut updated = base;
            Self::advance_damage_baseline(
                &mut updated,
                dmg,
                threshold,
                new_drs_fault,
                new_ers_fault,
                new_blown,
                new_seized,
            );
            self.damage_baseline = Some(updated);
            self.last_damage_trigger_time_s = Some(session_time_s);
            self.last_emergency_trigger_time_s = Some(session_time_s);
            let (lap, total_laps) = self.current_lap_and_total();
            Self::set_auto_strategy(
                trigger,
                AutoStrategyTrigger::CarDamage {
                    lap,
                    total_laps,
                    detail,
                    terminal: true,
                },
            );
            return;
        }

        // Case B: Instant trigger mode (debounce disabled).
        if config.auto_strategy_damage_debounce_s == 0 {
            if !cooldown_elapsed(
                self.last_damage_trigger_time_s,
                session_time_s,
                DAMAGE_COOLDOWN_S,
            ) {
                return;
            }
            let detail = Self::format_damage_detail(
                &base,
                &dmg,
                threshold,
                &new_tyre_spikes,
                new_drs_fault,
                new_ers_fault,
                false,
                false,
            );
            let mut updated = base;
            Self::advance_damage_baseline(
                &mut updated,
                dmg,
                threshold,
                new_drs_fault,
                new_ers_fault,
                false,
                false,
            );
            self.damage_baseline = Some(updated);
            self.last_damage_trigger_time_s = Some(session_time_s);
            self.last_emergency_trigger_time_s = Some(session_time_s);
            let (lap, total_laps) = self.current_lap_and_total();
            Self::set_auto_strategy(
                trigger,
                AutoStrategyTrigger::CarDamage {
                    lap,
                    total_laps,
                    detail,
                    terminal: false,
                },
            );
            return;
        }

        // Case C: Sliding-window debounce (default 5s).
        // Advance live baseline immediately so 10Hz repeated same-value packets do NOT reset the timer.
        let pre_update_baseline = base;
        let mut updated = base;
        Self::advance_damage_baseline(
            &mut updated,
            dmg,
            threshold,
            new_drs_fault,
            new_ers_fault,
            false,
            false,
        );
        self.damage_baseline = Some(updated);

        match self.pending_damage.as_mut() {
            Some(pending) => {
                if session_time_s < pending.first_triggered_time_s {
                    pending.first_triggered_time_s = session_time_s;
                }
                pending.last_triggered_time_s = session_time_s;
                for i in 0..4 {
                    if let Some((cur, jump)) = new_tyre_spikes[i] {
                        pending.tyre_spikes[i] = match pending.tyre_spikes[i] {
                            Some((_, prev_jump)) => Some((cur, prev_jump.max(jump))),
                            None => Some((cur, jump)),
                        };
                    }
                }
                pending.saw_drs_fault |= new_drs_fault;
                pending.saw_ers_fault |= new_ers_fault;
            }
            None => {
                self.pending_damage = Some(PendingDamageIncident {
                    pre_burst_baseline: pre_update_baseline,
                    first_triggered_time_s: session_time_s,
                    last_triggered_time_s: session_time_s,
                    tyre_spikes: new_tyre_spikes,
                    saw_drs_fault: new_drs_fault,
                    saw_ers_fault: new_ers_fault,
                });
            }
        }
    }

    fn maybe_flush_pending_damage(
        &mut self,
        config: &AddonConfig,
        session_time_s: f32,
        trigger: &mut TrackerTrigger,
    ) {
        let Some(pending) = self.pending_damage else {
            return;
        };
        if self.session.as_ref().is_some_and(|s| s.game_paused) {
            return;
        }
        if !config.auto_strategy_on_damage || !self.can_auto_strategize_common(config, false) {
            self.pending_damage = None;
            return;
        }
        if session_time_s < pending.last_triggered_time_s {
            self.damage_baseline = Some(pending.pre_burst_baseline);
            self.pending_damage = None;
            return;
        }

        let debounce_s = config.auto_strategy_damage_debounce_s as f32;
        let quiet_elapsed = session_time_s - pending.last_triggered_time_s;
        let total_elapsed = session_time_s - pending.first_triggered_time_s;
        let max_wait_s = debounce_s * 3.0;
        if quiet_elapsed < debounce_s && total_elapsed < max_wait_s {
            return;
        }
        if !cooldown_elapsed(
            self.last_damage_trigger_time_s,
            session_time_s,
            DAMAGE_COOLDOWN_S,
        ) {
            return;
        }

        self.pending_damage = None;
        let threshold = config.auto_strategy_damage_threshold_pct.max(1);
        let dmg = self.latest_damage.unwrap_or_default();
        let detail = Self::format_damage_detail(
            &pending.pre_burst_baseline,
            &dmg,
            threshold,
            &pending.tyre_spikes,
            pending.saw_drs_fault,
            pending.saw_ers_fault,
            false,
            false,
        );
        if detail.is_empty() {
            return;
        }
        self.last_damage_trigger_time_s = Some(session_time_s);
        self.last_emergency_trigger_time_s = Some(session_time_s);
        let (lap, total_laps) = self.current_lap_and_total();
        Self::set_auto_strategy(
            trigger,
            AutoStrategyTrigger::CarDamage {
                lap,
                total_laps,
                detail,
                terminal: false,
            },
        );
    }

    fn evaluate_lap_completion_trigger(
        &mut self,
        finished_lap_num: u8,
        config: &AddonConfig,
        session_time_s: f32,
        trigger: &mut TrackerTrigger,
    ) {
        if !self.can_auto_strategize_common(config, false) {
            return;
        }
        let total_laps = self.session.as_ref().map(|s| s.total_laps).unwrap_or(0);
        if total_laps == 0 || finished_lap_num >= total_laps {
            return;
        }
        let remaining_laps = total_laps - finished_lap_num;

        // FinalLaps takes priority over LapInterval when overlapping.
        if config.auto_strategy_on_final_laps
            && !self.final_laps_fired
            && total_laps > config.auto_strategy_final_laps_count
            && remaining_laps <= config.auto_strategy_final_laps_count
        {
            self.final_laps_fired = true;
            Self::set_auto_strategy(
                trigger,
                AutoStrategyTrigger::FinalLaps {
                    completed_lap: finished_lap_num,
                    remaining_laps,
                    total_laps,
                },
            );
            return;
        }

        let interval = config.auto_strategy_lap_interval;
        if interval > 0
            && finished_lap_num.is_multiple_of(interval)
            && self.last_auto_lap_interval_fired != Some(finished_lap_num)
            && cooldown_elapsed(
                self.last_emergency_trigger_time_s,
                session_time_s,
                EMERGENCY_SUPPRESS_INTERVAL_S,
            )
        {
            self.last_auto_lap_interval_fired = Some(finished_lap_num);
            Self::set_auto_strategy(
                trigger,
                AutoStrategyTrigger::LapInterval {
                    completed_lap: finished_lap_num,
                    total_laps,
                    interval,
                },
            );
        }
    }

    fn current_lap_and_total(&self) -> (u8, u8) {
        let lap = self.latest_lap.map(|l| l.current_lap_num).unwrap_or(0);
        let total = self.session.as_ref().map(|s| s.total_laps).unwrap_or(0);
        (lap, total)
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
            tyre_psi: tel.tyres_pressure_psi,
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
                laps_delta: car.current_lap_num as i16 - player.current_lap_num as i16,
                result_status: result_status_name(car.result_status).to_string(),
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

        let total_active = sorted
            .iter()
            .filter(|c| c.result_status == 2 || c.result_status == 3)
            .count()
            .max(player.car_position as usize) as u8;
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

    /// Build real-time player tyre snapshot (compound, age, wear, temps, hot PSI) even on Lap 1.
    pub fn build_live_tyres(&self) -> Option<LiveTyresExport> {
        if self.latest_status.is_none()
            && self.latest_telemetry.is_none()
            && self.latest_damage.is_none()
        {
            return None;
        }
        Some(LiveTyresExport {
            actual_compound_id: self.latest_status.map(|s| s.actual_tyre_compound),
            actual_compound: self
                .latest_status
                .map(|s| actual_tyre_compound_name(s.actual_tyre_compound).to_string()),
            visual_compound_id: self.latest_status.map(|s| s.visual_tyre_compound),
            visual_compound: self
                .latest_status
                .map(|s| visual_tyre_compound_name(s.visual_tyre_compound).to_string()),
            age_laps: self.latest_status.map(|s| s.tyres_age_laps),
            wear_pct: self.latest_damage.map(|d| {
                WheelValues::from_udp_array([
                    round2(d.tyres_wear_pct[0]),
                    round2(d.tyres_wear_pct[1]),
                    round2(d.tyres_wear_pct[2]),
                    round2(d.tyres_wear_pct[3]),
                ])
            }),
            surface_temp_c: self
                .latest_telemetry
                .map(|t| WheelValues::from_udp_array(t.tyres_surface_temperature_c)),
            inner_temp_c: self
                .latest_telemetry
                .map(|t| WheelValues::from_udp_array(t.tyres_inner_temperature_c)),
            pressure_psi: self.latest_telemetry.map(|t| {
                WheelValues::from_udp_array([
                    round2(t.tyres_pressure_psi[0]),
                    round2(t.tyres_pressure_psi[1]),
                    round2(t.tyres_pressure_psi[2]),
                    round2(t.tyres_pressure_psi[3]),
                ])
            }),
        })
    }

    /// Build compact player tyre sets summary and filtered populated set list from `PacketTyreSetsData`.
    pub fn build_tyre_sets(&self) -> Option<TyreSetsExport> {
        let pkt = self.latest_tyre_sets?;
        let mut sets = Vec::new();
        let mut groups: Vec<TyreCompoundAvailability> = Vec::new();

        for (idx, set) in pkt.sets.iter().enumerate() {
            let populated = set.actual_tyre_compound != 0
                || set.visual_tyre_compound != 0
                || set.available
                || set.fitted;
            if !populated {
                continue;
            }
            let actual_name = actual_tyre_compound_name(set.actual_tyre_compound).to_string();
            let visual_name = visual_tyre_compound_name(set.visual_tyre_compound).to_string();
            let rec_session = if set.recommended_session_id == 0 {
                "None".to_string()
            } else {
                session_type_name(set.recommended_session_id).to_string()
            };
            sets.push(TyreSetExport {
                index: idx as u8,
                actual_compound_id: set.actual_tyre_compound,
                actual_compound: actual_name.clone(),
                visual_compound_id: set.visual_tyre_compound,
                visual_compound: visual_name.clone(),
                wear_pct: set.wear_pct,
                available: set.available,
                fitted: set.fitted,
                life_span_laps: set.life_span_laps,
                usable_life_laps: set.usable_life_laps,
                lap_delta_ms: set.lap_delta_time_ms,
                recommended_session_id: set.recommended_session_id,
                recommended_session: rec_session,
            });

            if !set.available && !set.fitted {
                continue;
            }
            let group = if let Some(existing) = groups.iter_mut().find(|g| {
                g.visual_compound_id == set.visual_tyre_compound
                    && g.actual_compound_id == set.actual_tyre_compound
            }) {
                existing
            } else {
                groups.push(TyreCompoundAvailability {
                    visual_compound_id: set.visual_tyre_compound,
                    visual_compound: visual_name,
                    actual_compound_id: set.actual_tyre_compound,
                    actual_compound: actual_name,
                    available_total: 0,
                    available_unfitted: 0,
                    fresh_unfitted: 0,
                    used_unfitted: 0,
                    fitted_count: 0,
                    best_unfitted_wear_pct: None,
                    max_unfitted_life_span_laps: None,
                });
                groups.last_mut().unwrap()
            };

            if set.available {
                group.available_total = group.available_total.saturating_add(1);
            }
            if set.fitted {
                group.fitted_count = group.fitted_count.saturating_add(1);
            }
            if set.available && !set.fitted {
                group.available_unfitted = group.available_unfitted.saturating_add(1);
                if set.wear_pct == 0 {
                    group.fresh_unfitted = group.fresh_unfitted.saturating_add(1);
                } else {
                    group.used_unfitted = group.used_unfitted.saturating_add(1);
                }
                group.best_unfitted_wear_pct = Some(
                    group
                        .best_unfitted_wear_pct
                        .map_or(set.wear_pct, |prev| prev.min(set.wear_pct)),
                );
                group.max_unfitted_life_span_laps = Some(
                    group
                        .max_unfitted_life_span_laps
                        .map_or(set.life_span_laps, |prev| prev.max(set.life_span_laps)),
                );
            }
        }

        let compound_rank = |visual_id: u8| -> u8 {
            match visual_id {
                16 => 0, // Soft
                17 => 1, // Medium
                18 => 2, // Hard
                7 => 3,  // Inter
                8 => 4,  // Wet
                _ => 5,
            }
        };
        groups.sort_by_key(|g| {
            (
                compound_rank(g.visual_compound_id),
                g.visual_compound_id,
                g.actual_compound_id,
            )
        });

        Some(TyreSetsExport {
            fitted_index: pkt.fitted_index,
            available_summary: groups,
            sets,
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
                num_safety_car_periods: s.num_safety_car_periods,
                num_virtual_safety_car_periods: s.num_virtual_safety_car_periods,
                num_red_flag_periods: s.num_red_flag_periods,
                forecast_accuracy: forecast_accuracy_name(s.forecast_accuracy_id).to_string(),
                weather_forecast: s.weather_forecast.clone(),
                pit_stop_window,
            }
        });

        let fuel_and_ers = self.latest_status.map(|st| FuelAndErsExport {
            fuel_mix_id: st.fuel_mix,
            fuel_mix: fuel_mix_name(st.fuel_mix).to_string(),
            fuel_in_tank_kg: round2(st.fuel_in_tank_kg),
            fuel_capacity_kg: round2(st.fuel_capacity_kg),
            fuel_remaining_laps: round2(st.fuel_remaining_laps),
            ers_store_energy_j: round2(st.ers_store_energy_j),
            ers_store_pct: round2(
                (st.ers_store_energy_j / ERS_MAX_ENERGY_J * 100.0).clamp(0.0, 100.0),
            ),
            ers_deploy_mode_id: st.ers_deploy_mode,
            ers_deploy_mode: ers_deploy_mode_name_for_format(st.ers_deploy_mode, self.udp_format)
                .to_string(),
            ers_deployed_this_lap_mj: round3(st.ers_deployed_this_lap_j / 1_000_000.0),
            ers_harvested_mguk_this_lap_mj: round3(st.ers_harvested_mguk_j / 1_000_000.0),
            ers_harvested_mguh_this_lap_mj: round3(st.ers_harvested_mguh_j / 1_000_000.0),
            ers_harvest_limit_per_lap_mj: st
                .ers_harvest_limit_j
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| round3(v / 1_000_000.0)),
        });

        let car_damage = self.latest_damage.map(|dmg| CarDamageExport {
            tyres_wear_pct: WheelValues::from_udp_array([
                round2(dmg.tyres_wear_pct[0]),
                round2(dmg.tyres_wear_pct[1]),
                round2(dmg.tyres_wear_pct[2]),
                round2(dmg.tyres_wear_pct[3]),
            ]),
            tyres_damage_pct: WheelValues::from_udp_array(dmg.tyres_damage_pct),
            brakes_damage_pct: WheelValues::from_udp_array(dmg.brakes_damage_pct),
            tyre_blisters_pct: WheelValues::from_udp_array(dmg.tyre_blisters_pct),
            aero: AeroDamageExport {
                front_left_wing_pct: dmg.front_left_wing_damage_pct,
                front_right_wing_pct: dmg.front_right_wing_damage_pct,
                rear_wing_pct: dmg.rear_wing_damage_pct,
                floor_pct: dmg.floor_damage_pct,
                diffuser_pct: dmg.diffuser_damage_pct,
                sidepod_pct: dmg.sidepod_damage_pct,
            },
            faults: SystemFaultsExport {
                drs_fault: dmg.drs_fault,
                ers_fault: dmg.ers_fault,
            },
            power_unit: PowerUnitDurabilityExport {
                gearbox_damage_pct: dmg.gearbox_damage_pct,
                engine_damage_pct: dmg.engine_damage_pct,
                ice_wear_pct: dmg.engine_ice_wear_pct,
                mguh_wear_pct: dmg.engine_mguh_wear_pct,
                mguk_wear_pct: dmg.engine_mguk_wear_pct,
                es_wear_pct: dmg.engine_es_wear_pct,
                ce_wear_pct: dmg.engine_ce_wear_pct,
                tc_wear_pct: dmg.engine_tc_wear_pct,
                engine_blown: dmg.engine_blown,
                engine_seized: dmg.engine_seized,
            },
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
            live_tyres: self.build_live_tyres(),
            tyre_sets: self.build_tyre_sets(),
            fuel_and_ers,
            car_damage,
            car_setup: self.car_setup.clone(),
            setup_and_pit_events: self.setup_and_pit_events.clone(),
            hotlap_csv_info,
            total_completed_laps: self.completed_laps.len(),
            recent_laps_window: window,
            recent_laps,
        }
    }
}

fn round2(v: f32) -> f32 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round3(v: f32) -> f32 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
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
