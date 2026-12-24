use crate::protocol::header::{HEADER_SIZE, read_i16, read_u8, read_u16};
use crate::protocol::types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusPacket, CarTelemetrySnapshot,
    GridParticipantSnapshot, LapDataPacket, MotionExSnapshot, MotionSnapshot, ParticipantsPacket,
    SessionSnapshot, TyreSetsPacket,
};
use crate::protocol::v2025;

pub const MAX_CARS_2026: usize = 24;
pub const MOTION_CAR_SIZE_2026: usize = 54;
pub const PARTICIPANT_SIZE_2026: usize = 60;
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

pub fn parse_lap_data(buf: &[u8], player_idx: usize, include_grid: bool) -> Option<LapDataPacket> {
    v2025::parse_lap_data(buf, player_idx, MAX_CARS_2026, include_grid)
}

/// F1 25 2026 Season Pack `PacketParticipantsData` (Packet ID 4, 24 cars * 60B):
/// `+0` aiControlled(u8), `+1..3` driverId(u16), `+3..5` networkId(u16),
/// `+5..7` teamId(u16, 65535 = none), `+7` myTeam(u8), `+8` raceNumber(u8),
/// `+9` nationality(u8), `+10..42` name[32].
pub fn parse_participants(buf: &[u8]) -> Option<ParticipantsPacket> {
    let min_len = HEADER_SIZE + 1 + MAX_CARS_2026 * PARTICIPANT_SIZE_2026;
    if buf.len() < min_len {
        return None;
    }
    let num_active_cars = read_u8(buf, HEADER_SIZE)?;
    let mut participants = Vec::with_capacity(MAX_CARS_2026);
    for idx in 0..MAX_CARS_2026 {
        let base = HEADER_SIZE + 1 + idx * PARTICIPANT_SIZE_2026;
        let ai_controlled = read_u8(buf, base)? != 0;
        let team_id = read_u16(buf, base + 5)?;
        let my_team = read_u8(buf, base + 7)? != 0;
        let race_number = read_u8(buf, base + 8)?;
        let name = v2025::read_cstr(&buf[base + 10..base + 42]);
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
    v2025::parse_car_telemetry_common(buf, base, true)
}

pub fn parse_car_status(buf: &[u8], player_idx: usize) -> Option<CarStatusPacket> {
    v2025::parse_car_status_grid(buf, player_idx, MAX_CARS_2026, STATUS_CAR_SIZE_2026, true)
}

pub fn parse_car_damage(buf: &[u8], player_idx: usize) -> Option<CarDamageSnapshot> {
    v2025::parse_car_damage(buf, player_idx, MAX_CARS_2026)
}

pub fn parse_tyre_sets(buf: &[u8]) -> Option<TyreSetsPacket> {
    v2025::parse_tyre_sets(buf, MAX_CARS_2026)
}

pub fn parse_motion_ex(buf: &[u8]) -> Option<MotionExSnapshot> {
    v2025::parse_motion_ex(buf)
}
