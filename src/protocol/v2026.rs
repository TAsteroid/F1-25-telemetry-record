use crate::protocol::header::{HEADER_SIZE, read_i16};
use crate::protocol::types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusSnapshot, CarTelemetrySnapshot, LapDataSnapshot,
    MotionExSnapshot, MotionSnapshot, SessionSnapshot,
};
use crate::protocol::v2025;

pub const MAX_CARS_2026: usize = 24;
pub const MOTION_CAR_SIZE_2026: usize = 54;
pub const TELEMETRY_CAR_SIZE_2026: usize = 59;
pub const STATUS_CAR_SIZE_2026: usize = 59;

/// In F1 25's 2026 Season Pack, G-forces are quantized int16 values divided by 1000.0.
pub fn parse_motion(buf: &[u8], player_idx: usize) -> Option<MotionSnapshot> {
    if player_idx >= MAX_CARS_2026 {
        return None;
    }
    let min_len = HEADER_SIZE + MAX_CARS_2026 * MOTION_CAR_SIZE_2026;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * MOTION_CAR_SIZE_2026;
    Some(MotionSnapshot {
        g_force_lateral: read_i16(buf, base + 36)? as f32 / 1000.0,
        g_force_longitudinal: read_i16(buf, base + 38)? as f32 / 1000.0,
        g_force_vertical: read_i16(buf, base + 40)? as f32 / 1000.0,
    })
}

pub fn parse_session(buf: &[u8]) -> Option<SessionSnapshot> {
    v2025::parse_session(buf)
}

pub fn parse_lap_data(buf: &[u8], player_idx: usize) -> Option<LapDataSnapshot> {
    v2025::parse_lap_data(buf, player_idx, MAX_CARS_2026)
}

pub fn parse_car_setup(buf: &[u8], player_idx: usize) -> Option<CarSetupSnapshot> {
    v2025::parse_car_setup(buf, player_idx, MAX_CARS_2026)
}

pub fn parse_car_telemetry(buf: &[u8], player_idx: usize) -> Option<CarTelemetrySnapshot> {
    if player_idx >= MAX_CARS_2026 {
        return None;
    }
    let min_len = HEADER_SIZE + MAX_CARS_2026 * TELEMETRY_CAR_SIZE_2026 + 3;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * TELEMETRY_CAR_SIZE_2026;
    v2025::parse_car_telemetry_common(buf, base)
}

pub fn parse_car_status(buf: &[u8], player_idx: usize) -> Option<CarStatusSnapshot> {
    if player_idx >= MAX_CARS_2026 {
        return None;
    }
    let min_len = HEADER_SIZE + MAX_CARS_2026 * STATUS_CAR_SIZE_2026;
    if buf.len() < min_len {
        return None;
    }
    let base = HEADER_SIZE + player_idx * STATUS_CAR_SIZE_2026;
    v2025::parse_car_status_common(buf, base)
}

pub fn parse_car_damage(buf: &[u8], player_idx: usize) -> Option<CarDamageSnapshot> {
    v2025::parse_car_damage(buf, player_idx, MAX_CARS_2026)
}

pub fn parse_motion_ex(buf: &[u8]) -> Option<MotionExSnapshot> {
    v2025::parse_motion_ex(buf)
}
