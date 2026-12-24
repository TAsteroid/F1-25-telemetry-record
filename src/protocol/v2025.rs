use crate::protocol::header::{
    HEADER_SIZE, read_f32, read_i8, read_i16, read_u8, read_u16, read_u32,
};
use crate::protocol::types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusPacket, CarStatusSnapshot, CarTelemetrySnapshot,
    EventSnapshot, GridCarLapSnapshot, GridCarStatusSnapshot, GridParticipantSnapshot,
    LapDataPacket, LapDataSnapshot, MAX_GRID_CARS, MotionExSnapshot, MotionSnapshot, NO_TEAM_ID,
    ParticipantsPacket, SessionSnapshot, TYRE_SETS_COUNT, TyreSetSnapshot, TyreSetsPacket,
    WheelValues,
};

pub const MAX_CARS_2025: usize = 22;
pub const MOTION_CAR_SIZE_2025: usize = 60;
pub const LAP_CAR_SIZE: usize = 57;
pub const PARTICIPANT_SIZE_2025: usize = 57;
pub const SETUP_CAR_SIZE: usize = 50;
pub const TELEMETRY_CAR_SIZE_2025: usize = 60;
pub const STATUS_CAR_SIZE_2025: usize = 55;
pub const DAMAGE_CAR_SIZE: usize = 46;
pub const TYRE_SET_ENTRY_SIZE: usize = 10;
pub const TYRE_SETS_MIN_LEN: usize = HEADER_SIZE + 1 + TYRE_SETS_COUNT * TYRE_SET_ENTRY_SIZE + 1;
pub const MOTION_EX_BODY_SIZE: usize = 244;

pub fn parse_motion(buf: &[u8], player_idx: usize) -> Option<MotionSnapshot> {
    if player_idx >= MAX_CARS_2025 {
        return None;
    }
    let min_len = HEADER_SIZE + MAX_CARS_2025 * MOTION_CAR_SIZE_2025;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * MOTION_CAR_SIZE_2025;
    Some(MotionSnapshot {
        g_force_lateral: read_f32(buf, base + 36)?,
        g_force_longitudinal: read_f32(buf, base + 40)?,
        g_force_vertical: read_f32(buf, base + 44)?,
    })
}

pub fn parse_session(buf: &[u8]) -> Option<SessionSnapshot> {
    if buf.len() < HEADER_SIZE + 17 {
        return None;
    }
    let base = HEADER_SIZE;

    // Offsets from `base` (identical in 2025 and 2026 formats):
    // 19..124: m_marshalZones[21] (21 * 5B = 105B)
    // 124: m_safetyCarStatus (u8)
    // 125: m_networkGame (u8)
    // 126: m_numWeatherForecastSamples (u8)
    // 127..639: m_weatherForecastSamples[64] (64 * 8B = 512B)
    // 639: m_forecastAccuracy (u8)
    // 653: m_pitStopWindowIdealLap (u8)
    // 654: m_pitStopWindowLatestLap (u8)
    // 655: m_pitStopRejoinPosition (u8)
    // 676: m_numSafetyCarPeriods (u8)
    // 677: m_numVirtualSafetyCarPeriods (u8)
    // 678: m_numRedFlagPeriods (u8)
    let safety_car_status_id = read_u8(buf, base + 124).unwrap_or(0);
    let forecast_accuracy_id = read_u8(buf, base + 639).unwrap_or(0);
    let pit_stop_window_ideal_lap = read_u8(buf, base + 653).unwrap_or(0);
    let pit_stop_window_latest_lap = read_u8(buf, base + 654).unwrap_or(0);
    let pit_stop_rejoin_position = read_u8(buf, base + 655).unwrap_or(0);
    let num_safety_car_periods = read_u8(buf, base + 676).unwrap_or(0);
    let num_virtual_safety_car_periods = read_u8(buf, base + 677).unwrap_or(0);
    let num_red_flag_periods = read_u8(buf, base + 678).unwrap_or(0);

    let mut weather_forecast = Vec::new();
    if let Some(raw_count) = read_u8(buf, base + 126) {
        let count = (raw_count as usize).min(64);
        for i in 0..count {
            let s = base + 127 + i * 8;
            if s + 8 > buf.len() {
                break;
            }
            let sess_type_id = buf[s];
            let w_id = buf[s + 2];
            weather_forecast.push(crate::protocol::types::WeatherForecastSample {
                session_type_id: sess_type_id,
                session_type: crate::protocol::types::session_type_name(sess_type_id).to_string(),
                time_offset_min: buf[s + 1],
                weather_id: w_id,
                weather: crate::protocol::types::weather_name(w_id).to_string(),
                track_temperature_c: buf[s + 3] as i8,
                track_temp_change: crate::protocol::types::temp_change_name(buf[s + 4] as i8)
                    .to_string(),
                air_temperature_c: buf[s + 5] as i8,
                air_temp_change: crate::protocol::types::temp_change_name(buf[s + 6] as i8)
                    .to_string(),
                rain_percentage: buf[s + 7],
            });
        }
    }

    Some(SessionSnapshot {
        weather_id: read_u8(buf, base)?,
        track_temperature_c: read_i8(buf, base + 1)?,
        air_temperature_c: read_i8(buf, base + 2)?,
        total_laps: read_u8(buf, base + 3)?,
        track_length_m: read_u16(buf, base + 4)?,
        session_type_id: read_u8(buf, base + 6)?,
        track_id: read_i8(buf, base + 7)?,
        formula: read_u8(buf, base + 8)?,
        pit_speed_limit_kph: read_u8(buf, base + 13)?,
        game_paused: read_u8(buf, base + 14)? != 0,
        is_spectating: read_u8(buf, base + 15)? != 0,
        safety_car_status_id,
        forecast_accuracy_id,
        weather_forecast,
        pit_stop_window_ideal_lap,
        pit_stop_window_latest_lap,
        pit_stop_rejoin_position,
        num_safety_car_periods,
        num_virtual_safety_car_periods,
        num_red_flag_periods,
    })
}

/// Parse `PacketEventData` (Packet ID 3, shared layout in 2025 and 2026 formats).
pub fn parse_event(buf: &[u8]) -> Option<EventSnapshot> {
    if buf.len() < HEADER_SIZE + 4 {
        return None;
    }
    let code: [u8; 4] = buf[HEADER_SIZE..HEADER_SIZE + 4].try_into().ok()?;
    match &code {
        b"RDFL" => Some(EventSnapshot::RedFlag),
        b"SCAR" => {
            if buf.len() < HEADER_SIZE + 6 {
                return None;
            }
            Some(EventSnapshot::SafetyCar {
                safety_car_type: buf[HEADER_SIZE + 4],
                event_type: buf[HEADER_SIZE + 5],
            })
        }
        b"FLBK" => {
            if buf.len() >= HEADER_SIZE + 12 {
                Some(EventSnapshot::Flashback {
                    flashback_frame_identifier: read_u32(buf, HEADER_SIZE + 4)?,
                    flashback_session_time: read_f32(buf, HEADER_SIZE + 8)?,
                })
            } else {
                Some(EventSnapshot::Other(code))
            }
        }
        _ => Some(EventSnapshot::Other(code)),
    }
}

fn parse_single_lap_data(buf: &[u8], base: usize) -> Option<LapDataSnapshot> {
    let s1_ms = read_u16(buf, base + 8)? as u32;
    let s1_min = read_u8(buf, base + 10)? as u32;
    let s2_ms = read_u16(buf, base + 11)? as u32;
    let s2_min = read_u8(buf, base + 13)? as u32;
    let front_ms = read_u16(buf, base + 14)? as u32;
    let front_min = read_u8(buf, base + 16)? as u32;
    let leader_ms = read_u16(buf, base + 17)? as u32;
    let leader_min = read_u8(buf, base + 19)? as u32;

    Some(LapDataSnapshot {
        last_lap_time_ms: read_u32(buf, base)?,
        current_lap_time_ms: read_u32(buf, base + 4)?,
        sector1_time_ms: s1_min * 60_000 + s1_ms,
        sector2_time_ms: s2_min * 60_000 + s2_ms,
        delta_to_car_in_front_ms: front_min * 60_000 + front_ms,
        delta_to_race_leader_ms: leader_min * 60_000 + leader_ms,
        lap_distance_m: read_f32(buf, base + 20)?,
        car_position: read_u8(buf, base + 32)?,
        current_lap_num: read_u8(buf, base + 33)?,
        pit_status: read_u8(buf, base + 34)?,
        num_pit_stops: read_u8(buf, base + 35)?,
        sector: read_u8(buf, base + 36)?,
        current_lap_invalid: read_u8(buf, base + 37)? != 0,
        penalties_s: read_u8(buf, base + 38)?,
        driver_status: read_u8(buf, base + 44)?,
        result_status: read_u8(buf, base + 45)?,
    })
}

pub fn parse_lap_data(
    buf: &[u8],
    player_idx: usize,
    max_cars: usize,
    include_grid: bool,
) -> Option<LapDataPacket> {
    if player_idx >= max_cars {
        return None;
    }
    let min_len = HEADER_SIZE + max_cars * LAP_CAR_SIZE + 2;
    if buf.len() < min_len {
        return None;
    }
    let player_base = HEADER_SIZE + player_idx * LAP_CAR_SIZE;
    let player = parse_single_lap_data(buf, player_base)?;

    if !include_grid {
        return Some(LapDataPacket {
            player,
            grid: Vec::new(),
        });
    }

    let mut grid = Vec::with_capacity(max_cars);
    for idx in 0..max_cars {
        let base = HEADER_SIZE + idx * LAP_CAR_SIZE;
        if let Some(d) = parse_single_lap_data(buf, base)
            && d.car_position > 0
            && d.result_status != 0
            && d.result_status != 1
        {
            grid.push(GridCarLapSnapshot {
                car_index: idx as u8,
                car_position: d.car_position,
                current_lap_num: d.current_lap_num,
                last_lap_time_ms: d.last_lap_time_ms,
                delta_to_car_in_front_ms: d.delta_to_car_in_front_ms,
                delta_to_race_leader_ms: d.delta_to_race_leader_ms,
                pit_status: d.pit_status,
                num_pit_stops: d.num_pit_stops,
                penalties_s: d.penalties_s,
                result_status: d.result_status,
            });
        }
    }

    Some(LapDataPacket { player, grid })
}

pub(crate) fn read_cstr(slice: &[u8]) -> String {
    let nul_pos = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..nul_pos])
        .trim()
        .to_string()
}

/// F1 25 `PacketParticipantsData` (Packet ID 4, 22 cars * 57B):
/// `+0` aiControlled(u8), `+1` driverId(u8), `+2` networkId(u8),
/// `+3` teamId(u8, 255 = none), `+4` myTeam(u8), `+5` raceNumber(u8),
/// `+6` nationality(u8), `+7..39` name[32].
pub fn parse_participants(buf: &[u8]) -> Option<ParticipantsPacket> {
    let min_len = HEADER_SIZE + 1 + MAX_CARS_2025 * PARTICIPANT_SIZE_2025;
    if buf.len() < min_len {
        return None;
    }
    let num_active_cars = read_u8(buf, HEADER_SIZE)?;
    let mut participants = Vec::with_capacity(MAX_CARS_2025);
    for idx in 0..MAX_CARS_2025 {
        let base = HEADER_SIZE + 1 + idx * PARTICIPANT_SIZE_2025;
        let ai_controlled = read_u8(buf, base)? != 0;
        let raw_team = read_u8(buf, base + 3)?;
        let team_id = if raw_team == 255 {
            NO_TEAM_ID
        } else {
            raw_team as u16
        };
        let my_team = read_u8(buf, base + 4)? != 0;
        let race_number = read_u8(buf, base + 5)?;
        let name = read_cstr(&buf[base + 7..base + 39]);
        participants.push(GridParticipantSnapshot {
            car_index: idx as u8,
            ai_controlled,
            team_id,
            my_team,
            race_number,
            name,
        });
    }
    Some(ParticipantsPacket {
        num_active_cars,
        participants,
    })
}

pub fn parse_car_setup(buf: &[u8], player_idx: usize, max_cars: usize) -> Option<CarSetupSnapshot> {
    if player_idx >= max_cars {
        return None;
    }
    let next_fw_offset = HEADER_SIZE + max_cars * SETUP_CAR_SIZE;
    if buf.len() < next_fw_offset + 4 {
        return None;
    }
    let base = HEADER_SIZE + player_idx * SETUP_CAR_SIZE;
    Some(CarSetupSnapshot {
        front_wing: read_u8(buf, base)?,
        rear_wing: read_u8(buf, base + 1)?,
        on_throttle_diff_pct: read_u8(buf, base + 2)?,
        off_throttle_diff_pct: read_u8(buf, base + 3)?,
        front_camber: read_f32(buf, base + 4)?,
        rear_camber: read_f32(buf, base + 8)?,
        front_toe: read_f32(buf, base + 12)?,
        rear_toe: read_f32(buf, base + 16)?,
        front_suspension: read_u8(buf, base + 20)?,
        rear_suspension: read_u8(buf, base + 21)?,
        front_anti_roll_bar: read_u8(buf, base + 22)?,
        rear_anti_roll_bar: read_u8(buf, base + 23)?,
        front_ride_height: read_u8(buf, base + 24)?,
        rear_ride_height: read_u8(buf, base + 25)?,
        brake_pressure_pct: read_u8(buf, base + 26)?,
        brake_bias_pct: read_u8(buf, base + 27)?,
        engine_braking_pct: read_u8(buf, base + 28)?,
        tyre_pressure_psi: WheelValues {
            rl: read_f32(buf, base + 29)?,
            rr: read_f32(buf, base + 33)?,
            fl: read_f32(buf, base + 37)?,
            fr: read_f32(buf, base + 41)?,
        },
        ballast: read_u8(buf, base + 45)?,
        fuel_load_kg: read_f32(buf, base + 46)?,
        next_front_wing_value: read_f32(buf, next_fw_offset)?,
    })
}

pub fn parse_car_telemetry(buf: &[u8], player_idx: usize) -> Option<CarTelemetrySnapshot> {
    if player_idx >= MAX_CARS_2025 {
        return None;
    }
    let min_len = HEADER_SIZE + MAX_CARS_2025 * TELEMETRY_CAR_SIZE_2025 + 3;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * TELEMETRY_CAR_SIZE_2025;
    parse_car_telemetry_common(buf, base, false)
}

/// Shared layout up to offset 38 (identical in 2025 and 2026; engine_temp at 38 is u16 in 2025
/// and u8 in 2026, shifting `m_tyresPressure[4]` from +40 to +39).
pub(crate) fn parse_car_telemetry_common(
    buf: &[u8],
    base: usize,
    is_2026: bool,
) -> Option<CarTelemetrySnapshot> {
    let psi_offset = if is_2026 { 39 } else { 40 };
    Some(CarTelemetrySnapshot {
        speed_kph: read_u16(buf, base)?,
        throttle: read_f32(buf, base + 2)?,
        steer: read_f32(buf, base + 6)?,
        brake: read_f32(buf, base + 10)?,
        gear: read_i8(buf, base + 15)?,
        engine_rpm: read_u16(buf, base + 16)?,
        drs: read_u8(buf, base + 18)?,
        brakes_temperature_c: [
            read_u16(buf, base + 22)?,
            read_u16(buf, base + 24)?,
            read_u16(buf, base + 26)?,
            read_u16(buf, base + 28)?,
        ],
        tyres_surface_temperature_c: [
            read_u8(buf, base + 30)?,
            read_u8(buf, base + 31)?,
            read_u8(buf, base + 32)?,
            read_u8(buf, base + 33)?,
        ],
        tyres_inner_temperature_c: [
            read_u8(buf, base + 34)?,
            read_u8(buf, base + 35)?,
            read_u8(buf, base + 36)?,
            read_u8(buf, base + 37)?,
        ],
        tyres_pressure_psi: [
            read_f32(buf, base + psi_offset)?,
            read_f32(buf, base + psi_offset + 4)?,
            read_f32(buf, base + psi_offset + 8)?,
            read_f32(buf, base + psi_offset + 12)?,
        ],
    })
}

pub fn parse_car_status(buf: &[u8], player_idx: usize) -> Option<CarStatusPacket> {
    parse_car_status_grid(buf, player_idx, MAX_CARS_2025, STATUS_CAR_SIZE_2025, false)
}

pub(crate) fn parse_car_status_grid(
    buf: &[u8],
    player_idx: usize,
    max_cars: usize,
    stride: usize,
    is_2026: bool,
) -> Option<CarStatusPacket> {
    if player_idx >= max_cars {
        return None;
    }
    let min_len = HEADER_SIZE + max_cars * stride;
    if buf.len() < min_len {
        return None;
    }
    let player_base = HEADER_SIZE + player_idx * stride;
    let player = parse_car_status_common(buf, player_base, is_2026)?;
    let mut grid = [GridCarStatusSnapshot::default(); MAX_GRID_CARS];
    let mut grid_len = 0usize;
    for idx in 0..max_cars.min(MAX_GRID_CARS) {
        let base = HEADER_SIZE + idx * stride;
        if let (Some(actual), Some(visual), Some(age)) = (
            read_u8(buf, base + 25),
            read_u8(buf, base + 26),
            read_u8(buf, base + 27),
        ) {
            grid[grid_len] = GridCarStatusSnapshot {
                car_index: idx as u8,
                actual_tyre_compound: actual,
                visual_tyre_compound: visual,
                tyres_age_laps: age,
            };
            grid_len += 1;
        }
    }
    Some(CarStatusPacket {
        player,
        grid,
        grid_len: grid_len as u8,
    })
}

/// Shared layout up to offset 50 (identical in 2025 and 2026; 2026 inserts `m_ersHarvestLimitPerLap`
/// at `+50`, shifting `m_ersDeployedThisLap` to `+54`).
pub(crate) fn parse_car_status_common(
    buf: &[u8],
    base: usize,
    is_2026: bool,
) -> Option<CarStatusSnapshot> {
    let (ers_harvest_limit_j, ers_deployed_this_lap_j) = if is_2026 {
        (Some(read_f32(buf, base + 50)?), read_f32(buf, base + 54)?)
    } else {
        (None, read_f32(buf, base + 50)?)
    };
    Some(CarStatusSnapshot {
        fuel_mix: read_u8(buf, base + 2)?,
        front_brake_bias: read_u8(buf, base + 3)?,
        fuel_in_tank_kg: read_f32(buf, base + 5)?,
        fuel_capacity_kg: read_f32(buf, base + 9)?,
        fuel_remaining_laps: read_f32(buf, base + 13)?,
        actual_tyre_compound: read_u8(buf, base + 25)?,
        visual_tyre_compound: read_u8(buf, base + 26)?,
        tyres_age_laps: read_u8(buf, base + 27)?,
        ers_store_energy_j: read_f32(buf, base + 37)?,
        ers_deploy_mode: read_u8(buf, base + 41)?,
        ers_harvested_mguk_j: read_f32(buf, base + 42)?,
        ers_harvested_mguh_j: read_f32(buf, base + 46)?,
        ers_harvest_limit_j,
        ers_deployed_this_lap_j,
    })
}

pub fn parse_car_damage(
    buf: &[u8],
    player_idx: usize,
    max_cars: usize,
) -> Option<CarDamageSnapshot> {
    if player_idx >= max_cars {
        return None;
    }
    let min_len = HEADER_SIZE + max_cars * DAMAGE_CAR_SIZE;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * DAMAGE_CAR_SIZE;
    Some(CarDamageSnapshot {
        tyres_wear_pct: [
            read_f32(buf, base)?,
            read_f32(buf, base + 4)?,
            read_f32(buf, base + 8)?,
            read_f32(buf, base + 12)?,
        ],
        tyres_damage_pct: [
            read_u8(buf, base + 16)?,
            read_u8(buf, base + 17)?,
            read_u8(buf, base + 18)?,
            read_u8(buf, base + 19)?,
        ],
        brakes_damage_pct: [
            read_u8(buf, base + 20)?,
            read_u8(buf, base + 21)?,
            read_u8(buf, base + 22)?,
            read_u8(buf, base + 23)?,
        ],
        tyre_blisters_pct: [
            read_u8(buf, base + 24)?,
            read_u8(buf, base + 25)?,
            read_u8(buf, base + 26)?,
            read_u8(buf, base + 27)?,
        ],
        front_left_wing_damage_pct: read_u8(buf, base + 28)?,
        front_right_wing_damage_pct: read_u8(buf, base + 29)?,
        rear_wing_damage_pct: read_u8(buf, base + 30)?,
        floor_damage_pct: read_u8(buf, base + 31)?,
        diffuser_damage_pct: read_u8(buf, base + 32)?,
        sidepod_damage_pct: read_u8(buf, base + 33)?,
        drs_fault: read_u8(buf, base + 34)? != 0,
        ers_fault: read_u8(buf, base + 35)? != 0,
        gearbox_damage_pct: read_u8(buf, base + 36)?,
        engine_damage_pct: read_u8(buf, base + 37)?,
        // Exact official F1 25/26 byte order (+38..+43): MGU-H, ES, CE, ICE, MGU-K, TC.
        engine_mguh_wear_pct: read_u8(buf, base + 38)?,
        engine_es_wear_pct: read_u8(buf, base + 39)?,
        engine_ce_wear_pct: read_u8(buf, base + 40)?,
        engine_ice_wear_pct: read_u8(buf, base + 41)?,
        engine_mguk_wear_pct: read_u8(buf, base + 42)?,
        engine_tc_wear_pct: read_u8(buf, base + 43)?,
        engine_blown: read_u8(buf, base + 44)? != 0,
        engine_seized: read_u8(buf, base + 45)? != 0,
    })
}

/// Parse `PacketTyreSetsData` (Packet ID 12, 231 bytes, shared layout in 2025 and 2026).
pub fn parse_tyre_sets(buf: &[u8], max_cars: usize) -> Option<TyreSetsPacket> {
    if buf.len() < TYRE_SETS_MIN_LEN {
        return None;
    }
    let car_index = read_u8(buf, HEADER_SIZE)?;
    if (car_index as usize) >= max_cars {
        return None;
    }
    let mut sets = [TyreSetSnapshot::default(); TYRE_SETS_COUNT];
    for (idx, slot) in sets.iter_mut().enumerate() {
        let entry_base = HEADER_SIZE + 1 + idx * TYRE_SET_ENTRY_SIZE;
        *slot = TyreSetSnapshot {
            actual_tyre_compound: read_u8(buf, entry_base)?,
            visual_tyre_compound: read_u8(buf, entry_base + 1)?,
            wear_pct: read_u8(buf, entry_base + 2)?,
            available: read_u8(buf, entry_base + 3)? != 0,
            recommended_session_id: read_u8(buf, entry_base + 4)?,
            life_span_laps: read_u8(buf, entry_base + 5)?,
            usable_life_laps: read_u8(buf, entry_base + 6)?,
            lap_delta_time_ms: read_i16(buf, entry_base + 7)?,
            fitted: read_u8(buf, entry_base + 9)? != 0,
        };
    }
    let fitted_index = read_u8(buf, HEADER_SIZE + 1 + TYRE_SETS_COUNT * TYRE_SET_ENTRY_SIZE)?;
    Some(TyreSetsPacket {
        car_index,
        sets,
        fitted_index,
    })
}

pub fn parse_motion_ex(buf: &[u8]) -> Option<MotionExSnapshot> {
    if buf.len() < HEADER_SIZE + MOTION_EX_BODY_SIZE {
        return None;
    }
    let base = HEADER_SIZE;
    Some(MotionExSnapshot {
        suspension_position: [
            read_f32(buf, base)?,
            read_f32(buf, base + 4)?,
            read_f32(buf, base + 8)?,
            read_f32(buf, base + 12)?,
        ],
        wheel_slip_ratio: [
            read_f32(buf, base + 64)?,
            read_f32(buf, base + 68)?,
            read_f32(buf, base + 72)?,
            read_f32(buf, base + 76)?,
        ],
        wheel_slip_angle: [
            read_f32(buf, base + 80)?,
            read_f32(buf, base + 84)?,
            read_f32(buf, base + 88)?,
            read_f32(buf, base + 92)?,
        ],
        front_aero_height: read_f32(buf, base + 188)?,
        rear_aero_height: read_f32(buf, base + 192)?,
    })
}
