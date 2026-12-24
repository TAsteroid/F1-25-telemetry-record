use serde::{Deserialize, Serialize};

/// Explicit per-wheel container matching F1 UDP array order `[0]=RL, [1]=RR, [2]=FL, [3]=FR`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WheelValues<T> {
    pub rl: T,
    pub rr: T,
    pub fl: T,
    pub fr: T,
}

impl<T: Copy> WheelValues<T> {
    pub fn from_udp_array(arr: [T; 4]) -> Self {
        Self {
            rl: arr[0],
            rr: arr[1],
            fl: arr[2],
            fr: arr[3],
        }
    }
}

/// Single upcoming weather forecast sample from `PacketSessionData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeatherForecastSample {
    pub session_type_id: u8,
    pub session_type: String,
    pub time_offset_min: u8,
    pub weather_id: u8,
    pub weather: String,
    pub track_temperature_c: i8,
    pub track_temp_change: String,
    pub air_temperature_c: i8,
    pub air_temp_change: String,
    pub rain_percentage: u8,
}

/// Normalized `PacketSessionData` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub weather_id: u8,
    pub track_temperature_c: i8,
    pub air_temperature_c: i8,
    pub total_laps: u8,
    pub track_length_m: u16,
    pub session_type_id: u8,
    pub track_id: i8,
    pub formula: u8,
    pub pit_speed_limit_kph: u8,
    pub game_paused: bool,
    pub is_spectating: bool,
    pub safety_car_status_id: u8,
    pub forecast_accuracy_id: u8,
    pub weather_forecast: Vec<WeatherForecastSample>,
    pub pit_stop_window_ideal_lap: u8,
    pub pit_stop_window_latest_lap: u8,
    pub pit_stop_rejoin_position: u8,
    #[serde(default)]
    pub num_safety_car_periods: u8,
    #[serde(default)]
    pub num_virtual_safety_car_periods: u8,
    #[serde(default)]
    pub num_red_flag_periods: u8,
}

/// Decoded `PacketEventData` (Packet ID 3) events relevant to strategy and flashback handling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EventSnapshot {
    RedFlag,
    SafetyCar {
        /// 0 = No SC, 1 = Full SC, 2 = VSC, 3 = Formation Lap SC
        safety_car_type: u8,
        /// 0 = Deployed, 1 = Returning, 2 = Returned, 3 = Resume Race
        event_type: u8,
    },
    Flashback {
        flashback_frame_identifier: u32,
        flashback_session_time: f32,
    },
    Other([u8; 4]),
}

/// Full normalized `PacketCarSetupData` for the player's car.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CarSetupSnapshot {
    pub front_wing: u8,
    pub rear_wing: u8,
    pub on_throttle_diff_pct: u8,
    pub off_throttle_diff_pct: u8,
    pub front_camber: f32,
    pub rear_camber: f32,
    pub front_toe: f32,
    pub rear_toe: f32,
    pub front_suspension: u8,
    pub rear_suspension: u8,
    pub front_anti_roll_bar: u8,
    pub rear_anti_roll_bar: u8,
    pub front_ride_height: u8,
    pub rear_ride_height: u8,
    pub brake_pressure_pct: u8,
    pub brake_bias_pct: u8,
    pub engine_braking_pct: u8,
    pub tyre_pressure_psi: WheelValues<f32>,
    pub ballast: u8,
    pub fuel_load_kg: f32,
    pub next_front_wing_value: f32,
}

impl CarSetupSnapshot {
    /// Returns true if the core mechanical/aero setup values differ meaningfully (ignoring fuel_load_kg).
    pub fn differs_from(&self, other: &Self) -> bool {
        self.front_wing != other.front_wing
            || self.rear_wing != other.rear_wing
            || self.on_throttle_diff_pct != other.on_throttle_diff_pct
            || self.off_throttle_diff_pct != other.off_throttle_diff_pct
            || (self.front_camber - other.front_camber).abs() > 1e-4
            || (self.rear_camber - other.rear_camber).abs() > 1e-4
            || (self.front_toe - other.front_toe).abs() > 1e-4
            || (self.rear_toe - other.rear_toe).abs() > 1e-4
            || self.front_suspension != other.front_suspension
            || self.rear_suspension != other.rear_suspension
            || self.front_anti_roll_bar != other.front_anti_roll_bar
            || self.rear_anti_roll_bar != other.rear_anti_roll_bar
            || self.front_ride_height != other.front_ride_height
            || self.rear_ride_height != other.rear_ride_height
            || self.brake_pressure_pct != other.brake_pressure_pct
            || self.brake_bias_pct != other.brake_bias_pct
            || self.engine_braking_pct != other.engine_braking_pct
            || (self.tyre_pressure_psi.rl - other.tyre_pressure_psi.rl).abs() > 1e-3
            || (self.tyre_pressure_psi.rr - other.tyre_pressure_psi.rr).abs() > 1e-3
            || (self.tyre_pressure_psi.fl - other.tyre_pressure_psi.fl).abs() > 1e-3
            || (self.tyre_pressure_psi.fr - other.tyre_pressure_psi.fr).abs() > 1e-3
            || self.ballast != other.ballast
    }
}

/// Normalized `PacketCarTelemetryData` for the player's car.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarTelemetrySnapshot {
    pub speed_kph: u16,
    pub throttle: f32,
    pub steer: f32,
    pub brake: f32,
    pub gear: i8,
    pub engine_rpm: u16,
    pub drs: u8,
    pub brakes_temperature_c: [u16; 4],
    pub tyres_surface_temperature_c: [u8; 4],
    pub tyres_inner_temperature_c: [u8; 4],
    pub tyres_pressure_psi: [f32; 4],
}

/// Normalized `PacketMotionData` (player car G-forces).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionSnapshot {
    pub g_force_lateral: f32,
    pub g_force_longitudinal: f32,
    pub g_force_vertical: f32,
}

/// Normalized `PacketMotionExData` (player car only).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionExSnapshot {
    pub suspension_position: [f32; 4],
    pub wheel_slip_ratio: [f32; 4],
    pub wheel_slip_angle: [f32; 4],
    pub front_aero_height: f32,
    pub rear_aero_height: f32,
}

/// Normalized `PacketLapData` for a single car.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LapDataSnapshot {
    pub last_lap_time_ms: u32,
    pub current_lap_time_ms: u32,
    pub sector1_time_ms: u32,
    pub sector2_time_ms: u32,
    pub delta_to_car_in_front_ms: u32,
    pub delta_to_race_leader_ms: u32,
    pub lap_distance_m: f32,
    pub car_position: u8,
    pub current_lap_num: u8,
    pub pit_status: u8,
    pub num_pit_stops: u8,
    pub sector: u8,
    pub current_lap_invalid: bool,
    pub penalties_s: u8,
    pub driver_status: u8,
    pub result_status: u8,
}

/// Lightweight per-car timing/position snapshot across the entire grid (for P-2..P+2 rival deltas).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridCarLapSnapshot {
    pub car_index: u8,
    pub car_position: u8,
    pub current_lap_num: u8,
    pub last_lap_time_ms: u32,
    pub delta_to_car_in_front_ms: u32,
    pub delta_to_race_leader_ms: u32,
    pub pit_status: u8,
    pub num_pit_stops: u8,
    pub penalties_s: u8,
    pub result_status: u8,
}

/// Full parsed `PacketLapData` carrying player detail plus all grid positions/deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct LapDataPacket {
    pub player: LapDataSnapshot,
    pub grid: Vec<GridCarLapSnapshot>,
}

/// Normalized full 46-byte `PacketCarDamageData` for the player's car (2025/2026 shared layout).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct CarDamageSnapshot {
    pub tyres_wear_pct: [f32; 4],
    pub tyres_damage_pct: [u8; 4],
    pub brakes_damage_pct: [u8; 4],
    pub tyre_blisters_pct: [u8; 4],
    pub front_left_wing_damage_pct: u8,
    pub front_right_wing_damage_pct: u8,
    pub rear_wing_damage_pct: u8,
    pub floor_damage_pct: u8,
    pub diffuser_damage_pct: u8,
    pub sidepod_damage_pct: u8,
    pub drs_fault: bool,
    pub ers_fault: bool,
    pub gearbox_damage_pct: u8,
    pub engine_damage_pct: u8,
    pub engine_mguh_wear_pct: u8,
    pub engine_es_wear_pct: u8,
    pub engine_ce_wear_pct: u8,
    pub engine_ice_wear_pct: u8,
    pub engine_mguk_wear_pct: u8,
    pub engine_tc_wear_pct: u8,
    pub engine_blown: bool,
    pub engine_seized: bool,
}

/// Normalized `PacketCarStatusData` for the player's car.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct CarStatusSnapshot {
    pub fuel_mix: u8,
    pub front_brake_bias: u8,
    pub fuel_in_tank_kg: f32,
    pub fuel_capacity_kg: f32,
    pub fuel_remaining_laps: f32,
    pub actual_tyre_compound: u8,
    pub visual_tyre_compound: u8,
    pub tyres_age_laps: u8,
    pub ers_store_energy_j: f32,
    pub ers_deploy_mode: u8,
    pub ers_harvested_mguk_j: f32,
    pub ers_harvested_mguh_j: f32,
    pub ers_harvest_limit_j: Option<f32>,
    pub ers_deployed_this_lap_j: f32,
}

/// Maximum grid car slots across F1 25 (22) and F1 2026 Season Pack (24).
pub const MAX_GRID_CARS: usize = 24;

/// Lightweight per-car tyre compound/age across the grid (for rival pit strategy context).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GridCarStatusSnapshot {
    pub car_index: u8,
    pub actual_tyre_compound: u8,
    pub visual_tyre_compound: u8,
    pub tyres_age_laps: u8,
}

/// Full parsed `PacketCarStatusData` carrying player detail plus fixed-size grid tyre states (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarStatusPacket {
    pub player: CarStatusSnapshot,
    pub grid: [GridCarStatusSnapshot; MAX_GRID_CARS],
    pub grid_len: u8,
}

/// Fixed slot count in `PacketTyreSetsData` (13 dry + 7 wet sets).
pub const TYRE_SETS_COUNT: usize = 20;

/// Single tyre set slot from `PacketTyreSetsData` (Packet ID 12, 10 bytes).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TyreSetSnapshot {
    pub actual_tyre_compound: u8,
    pub visual_tyre_compound: u8,
    pub wear_pct: u8,
    pub available: bool,
    pub recommended_session_id: u8,
    pub life_span_laps: u8,
    pub usable_life_laps: u8,
    pub lap_delta_time_ms: i16,
    pub fitted: bool,
}

/// Full parsed `PacketTyreSetsData` for a single car (Packet ID 12, 231 bytes in 2025 & 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TyreSetsPacket {
    pub car_index: u8,
    pub sets: [TyreSetSnapshot; TYRE_SETS_COUNT],
    pub fitted_index: u8,
}

pub fn pit_status_name(id: u8) -> &'static str {
    match id {
        0 => "On Track",
        1 => "Pitting",
        2 => "In Pit Area",
        _ => "Unknown",
    }
}

/// Sentinel team ID indicating no team selected (normalized from 255 in 2025 and 65535 in 2026).
pub const NO_TEAM_ID: u16 = u16::MAX;

/// Lightweight per-car participant metadata from `PacketParticipantsData` (Packet ID 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridParticipantSnapshot {
    pub car_index: u8,
    pub ai_controlled: bool,
    pub team_id: u16,
    pub my_team: bool,
    pub race_number: u8,
    pub name: String,
}

/// Parsed `PacketParticipantsData` carrying active car count and per-car team/driver identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantsPacket {
    pub num_active_cars: u8,
    pub participants: Vec<GridParticipantSnapshot>,
}

/// Swofty custom track packet (Packet ID 200).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwoftyTrackSnapshot {
    pub swofty_track_id: u32,
    pub game_track_id: u8,
    pub track_key: String,
}

pub fn weather_name(id: u8) -> &'static str {
    match id {
        0 => "Clear",
        1 => "Light Cloud",
        2 => "Overcast",
        3 => "Light Rain",
        4 => "Heavy Rain",
        5 => "Storm",
        _ => "Unknown",
    }
}

pub fn session_type_name(id: u8) -> &'static str {
    match id {
        1 => "Practice 1",
        2 => "Practice 2",
        3 => "Practice 3",
        4 => "Short Practice",
        5 => "Qualifying 1",
        6 => "Qualifying 2",
        7 => "Qualifying 3",
        8 => "Short Qualifying",
        9 => "One-Shot Qualifying",
        10 => "Sprint Shootout 1",
        11 => "Sprint Shootout 2",
        12 => "Sprint Shootout 3",
        13 => "Short Sprint Shootout",
        14 => "One-Shot Sprint Shootout",
        15 => "Race",
        16 => "Race 2",
        17 => "Race 3",
        18 => "Time Trial",
        _ => "Unknown",
    }
}

pub fn session_type_short(id: u8) -> &'static str {
    match id {
        1 => "P1",
        2 => "P2",
        3 => "P3",
        4 => "SP",
        5 => "Q1",
        6 => "Q2",
        7 => "Q3",
        8 => "SQ",
        9 => "OSQ",
        10 => "SS1",
        11 => "SS2",
        12 => "SS3",
        13 => "SSS",
        14 => "OSSS",
        15 => "R",
        16 => "R2",
        17 => "R3",
        18 => "TT",
        _ => "UNK",
    }
}

pub fn track_name(id: i8) -> &'static str {
    match id {
        0 => "Melbourne",
        1 => "Paul Ricard",
        2 => "Shanghai",
        3 => "Sakhir (Bahrain)",
        4 => "Catalunya",
        5 => "Monaco",
        6 => "Montreal",
        7 => "Silverstone",
        8 => "Hockenheim",
        9 => "Hungaroring",
        10 => "Spa",
        11 => "Monza",
        12 => "Singapore",
        13 => "Suzuka",
        14 => "Abu Dhabi",
        15 => "Texas (COTA)",
        16 => "Brazil (Interlagos)",
        17 => "Austria (Red Bull Ring)",
        18 => "Sochi",
        19 => "Mexico",
        20 => "Baku",
        21 => "Sakhir Short",
        22 => "Silverstone Short",
        23 => "Texas Short",
        24 => "Suzuka Short",
        25 => "Hanoi",
        26 => "Zandvoort",
        27 => "Imola",
        28 => "Portimao",
        29 => "Jeddah",
        30 => "Miami",
        31 => "Las Vegas",
        32 => "Losail (Qatar)",
        39 => "Silverstone Reverse",
        40 => "Austria Reverse",
        41 => "Zandvoort Reverse",
        _ => "Unknown Track",
    }
}

pub fn actual_tyre_compound_name(id: u8) -> &'static str {
    match id {
        16 => "C5",
        17 => "C4",
        18 => "C3",
        19 => "C2",
        20 => "C1",
        21 => "C0",
        22 => "C6",
        7 => "Inter",
        8 => "Wet",
        9 => "Classic Dry",
        10 => "Classic Wet",
        11 => "F2 Super Soft",
        12 => "F2 Soft",
        13 => "F2 Medium",
        14 => "F2 Hard",
        15 => "F2 Wet",
        _ => "Unknown",
    }
}

pub fn visual_tyre_compound_name(id: u8) -> &'static str {
    match id {
        16 => "Soft",
        17 => "Medium",
        18 => "Hard",
        7 => "Inter",
        8 => "Wet",
        15 => "F2 Wet",
        19 => "F2 Super Soft",
        20 => "F2 Soft",
        21 => "F2 Medium",
        22 => "F2 Hard",
        _ => "Unknown",
    }
}

pub fn ers_deploy_mode_name(id: u8) -> &'static str {
    match id {
        0 => "None",
        1 => "Medium",
        2 => "Hotlap",
        3 => "Overtake",
        _ => "Unknown",
    }
}

pub fn ers_deploy_mode_name_for_format(id: u8, udp_format: u16) -> &'static str {
    if id == 3 && udp_format == 2026 {
        "Boost"
    } else {
        ers_deploy_mode_name(id)
    }
}

pub fn fuel_mix_name(id: u8) -> &'static str {
    match id {
        0 => "Lean",
        1 => "Standard",
        2 => "Rich",
        3 => "Max",
        _ => "Unknown",
    }
}

pub fn is_race_session(session_type_id: u8) -> bool {
    matches!(session_type_id, 15..=17)
}

pub fn result_status_name(id: u8) -> &'static str {
    match id {
        0 => "Invalid",
        1 => "Inactive",
        2 => "Active",
        3 => "Finished",
        4 => "DNF",
        5 => "Disqualified",
        6 => "Not Classified",
        7 => "Retired",
        _ => "Unknown",
    }
}

pub fn safety_car_status_name(id: u8) -> &'static str {
    match id {
        0 => "None",
        1 => "Full Safety Car",
        2 => "Virtual Safety Car",
        3 => "Formation Lap",
        _ => "Unknown",
    }
}

pub fn temp_change_name(id: i8) -> &'static str {
    match id {
        0 => "up",
        1 => "down",
        2 => "no_change",
        _ => "unknown",
    }
}

pub fn forecast_accuracy_name(id: u8) -> &'static str {
    match id {
        0 => "Perfect",
        1 => "Approximate",
        _ => "Unknown",
    }
}

pub fn format_lap_time_ms(ms: u32) -> String {
    if ms == 0 {
        return "--:--.---".to_string();
    }
    let minutes = ms / 60_000;
    let seconds = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{minutes}:{seconds:02}.{millis:03}")
}
