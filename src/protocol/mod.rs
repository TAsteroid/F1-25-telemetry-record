pub mod header;
pub mod types;
pub mod v2025;
pub mod v2026;

use header::{HEADER_SIZE, PacketHeader, read_u8, read_u32};
use types::{
    CarDamageSnapshot, CarSetupSnapshot, CarStatusPacket, CarTelemetrySnapshot, EventSnapshot,
    LapDataPacket, MotionExSnapshot, MotionSnapshot, ParticipantsPacket, SessionSnapshot,
    SwoftyTrackSnapshot, TyreSetsPacket,
};

pub const PACKET_ID_MOTION: u8 = 0;
pub const PACKET_ID_SESSION: u8 = 1;
pub const PACKET_ID_LAP_DATA: u8 = 2;
pub const PACKET_ID_EVENT: u8 = 3;
pub const PACKET_ID_PARTICIPANTS: u8 = 4;
pub const PACKET_ID_CAR_SETUPS: u8 = 5;
pub const PACKET_ID_CAR_TELEMETRY: u8 = 6;
pub const PACKET_ID_CAR_STATUS: u8 = 7;
pub const PACKET_ID_CAR_DAMAGE: u8 = 10;
pub const PACKET_ID_TYRE_SETS: u8 = 12;
pub const PACKET_ID_MOTION_EX: u8 = 13;
pub const PACKET_ID_SWOFTY_TRACK: u8 = 200;

/// Parsed player-relevant telemetry packet (plus grid standings/tyres/participants for strategy).
#[derive(Debug, Clone, PartialEq)]
pub enum DecodedPacket {
    Motion(PacketHeader, MotionSnapshot),
    Session(PacketHeader, SessionSnapshot),
    LapData(PacketHeader, LapDataPacket),
    Event(PacketHeader, EventSnapshot),
    Participants(PacketHeader, ParticipantsPacket),
    CarSetup(PacketHeader, CarSetupSnapshot),
    CarTelemetry(PacketHeader, CarTelemetrySnapshot),
    CarStatus(PacketHeader, CarStatusPacket),
    CarDamage(PacketHeader, CarDamageSnapshot),
    TyreSets(PacketHeader, TyreSetsPacket),
    MotionEx(PacketHeader, MotionExSnapshot),
    SwoftyTrack(PacketHeader, SwoftyTrackSnapshot),
    Ignored(PacketHeader),
}

/// Decode a raw UDP datagram from F1 25 (format 2025) or F1 25 2026 Season Pack (format 2026).
pub fn decode_packet(buf: &[u8]) -> Option<DecodedPacket> {
    decode_packet_with_options(buf, true)
}

/// Decode a raw UDP datagram, optionally skipping full-grid `PacketLapData` parsing on mid-lap frames
/// (only the player car's 57 bytes are parsed at 60Hz; all 22/24 cars are parsed once per lap).
pub fn decode_packet_with_options(buf: &[u8], include_lap_grid: bool) -> Option<DecodedPacket> {
    let hdr = PacketHeader::parse(buf)?;
    let player_idx = hdr.player_car_index as usize;

    if hdr.packet_id == PACKET_ID_SWOFTY_TRACK {
        return parse_swofty_track(buf).map(|t| DecodedPacket::SwoftyTrack(hdr, t));
    }

    match hdr.packet_format {
        2025 => match hdr.packet_id {
            PACKET_ID_MOTION => {
                v2025::parse_motion(buf, player_idx).map(|m| DecodedPacket::Motion(hdr, m))
            }
            PACKET_ID_SESSION => v2025::parse_session(buf).map(|s| DecodedPacket::Session(hdr, s)),
            PACKET_ID_LAP_DATA => {
                v2025::parse_lap_data(buf, player_idx, v2025::MAX_CARS_2025, include_lap_grid)
                    .map(|l| DecodedPacket::LapData(hdr, l))
            }
            PACKET_ID_EVENT => v2025::parse_event(buf).map(|e| DecodedPacket::Event(hdr, e)),
            PACKET_ID_PARTICIPANTS => {
                v2025::parse_participants(buf).map(|p| DecodedPacket::Participants(hdr, p))
            }
            PACKET_ID_CAR_SETUPS => v2025::parse_car_setup(buf, player_idx, v2025::MAX_CARS_2025)
                .map(|s| DecodedPacket::CarSetup(hdr, s)),
            PACKET_ID_CAR_TELEMETRY => v2025::parse_car_telemetry(buf, player_idx)
                .map(|t| DecodedPacket::CarTelemetry(hdr, t)),
            PACKET_ID_CAR_STATUS => {
                v2025::parse_car_status(buf, player_idx).map(|s| DecodedPacket::CarStatus(hdr, s))
            }
            PACKET_ID_CAR_DAMAGE => v2025::parse_car_damage(buf, player_idx, v2025::MAX_CARS_2025)
                .map(|d| DecodedPacket::CarDamage(hdr, d)),
            PACKET_ID_TYRE_SETS => v2025::parse_tyre_sets(buf, v2025::MAX_CARS_2025)
                .map(|ts| DecodedPacket::TyreSets(hdr, ts)),
            PACKET_ID_MOTION_EX => {
                v2025::parse_motion_ex(buf).map(|m| DecodedPacket::MotionEx(hdr, m))
            }
            _ => Some(DecodedPacket::Ignored(hdr)),
        },
        2026 => match hdr.packet_id {
            PACKET_ID_MOTION => {
                v2026::parse_motion(buf, player_idx).map(|m| DecodedPacket::Motion(hdr, m))
            }
            PACKET_ID_SESSION => v2026::parse_session(buf).map(|s| DecodedPacket::Session(hdr, s)),
            PACKET_ID_LAP_DATA => v2026::parse_lap_data(buf, player_idx, include_lap_grid)
                .map(|l| DecodedPacket::LapData(hdr, l)),
            PACKET_ID_EVENT => v2025::parse_event(buf).map(|e| DecodedPacket::Event(hdr, e)),
            PACKET_ID_PARTICIPANTS => {
                v2026::parse_participants(buf).map(|p| DecodedPacket::Participants(hdr, p))
            }
            PACKET_ID_CAR_SETUPS => {
                v2026::parse_car_setup(buf, player_idx).map(|s| DecodedPacket::CarSetup(hdr, s))
            }
            PACKET_ID_CAR_TELEMETRY => v2026::parse_car_telemetry(buf, player_idx)
                .map(|t| DecodedPacket::CarTelemetry(hdr, t)),
            PACKET_ID_CAR_STATUS => {
                v2026::parse_car_status(buf, player_idx).map(|s| DecodedPacket::CarStatus(hdr, s))
            }
            PACKET_ID_CAR_DAMAGE => {
                v2026::parse_car_damage(buf, player_idx).map(|d| DecodedPacket::CarDamage(hdr, d))
            }
            PACKET_ID_TYRE_SETS => {
                v2026::parse_tyre_sets(buf).map(|ts| DecodedPacket::TyreSets(hdr, ts))
            }
            PACKET_ID_MOTION_EX => {
                v2026::parse_motion_ex(buf).map(|m| DecodedPacket::MotionEx(hdr, m))
            }
            _ => Some(DecodedPacket::Ignored(hdr)),
        },
        _ => None,
    }
}

/// Fast 1-byte peek of `(session_uid, player_current_lap_num)` on a raw `PacketLapData` datagram
/// so the UDP loop can request full-grid decoding strictly once per lap (zero allocations mid-lap).
pub fn peek_lap_data_key(buf: &[u8]) -> Option<(u64, u8)> {
    if buf.len() < HEADER_SIZE || buf[6] != PACKET_ID_LAP_DATA {
        return None;
    }
    let fmt = u16::from_le_bytes(buf[0..2].try_into().ok()?);
    let max_cars = match fmt {
        2025 => v2025::MAX_CARS_2025,
        2026 => v2026::MAX_CARS_2026,
        _ => return None,
    };
    let player_idx = buf[27] as usize;
    if player_idx >= max_cars {
        return None;
    }
    let lap_num_offset = HEADER_SIZE + player_idx * v2025::LAP_CAR_SIZE + 33;
    let lap_num = *buf.get(lap_num_offset)?;
    let session_uid = u64::from_le_bytes(buf[7..15].try_into().ok()?);
    Some((session_uid, lap_num))
}

/// Parse Swofty Core's custom Track packet (ID 200, 98 bytes).
fn parse_swofty_track(buf: &[u8]) -> Option<SwoftyTrackSnapshot> {
    if buf.len() < HEADER_SIZE + 69 {
        return None;
    }
    let swofty_track_id = read_u32(buf, HEADER_SIZE)?;
    let game_track_id = read_u8(buf, HEADER_SIZE + 4)?;
    let raw_key = &buf[HEADER_SIZE + 5..HEADER_SIZE + 69];
    let nul_pos = raw_key
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_key.len());
    let track_key = String::from_utf8_lossy(&raw_key[..nul_pos])
        .trim()
        .to_string();
    Some(SwoftyTrackSnapshot {
        swofty_track_id,
        game_track_id,
        track_key,
    })
}
