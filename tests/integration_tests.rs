use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use f1_ai_engineer::command_bridge::{
    AiCommandRequest, CarSetupPatch, CommandBridge, CommandStatus, PitStrategyPatch, WheelPatch,
};
use f1_ai_engineer::config::{AddonConfig, HotlapSelectionMode, SamplingMode};
use f1_ai_engineer::protocol::{
    DecodedPacket, PACKET_ID_CAR_DAMAGE, PACKET_ID_CAR_SETUPS, PACKET_ID_CAR_STATUS,
    PACKET_ID_CAR_TELEMETRY, PACKET_ID_LAP_DATA, PACKET_ID_MOTION, PACKET_ID_MOTION_EX,
    PACKET_ID_SESSION, PACKET_ID_SWOFTY_TRACK, PACKET_ID_TYRE_SETS, decode_packet,
    header::HEADER_SIZE,
};
use f1_ai_engineer::tracker::TelemetryTracker;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("f1_ai_eng_{name}_{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn write_header(
    buf: &mut [u8],
    format: u16,
    packet_id: u8,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
) {
    buf[0..2].copy_from_slice(&format.to_le_bytes());
    buf[2] = (format % 100) as u8;
    buf[3] = 1;
    buf[4] = 10;
    buf[5] = 1;
    buf[6] = packet_id;
    buf[7..15].copy_from_slice(&session_uid.to_le_bytes());
    buf[15..19].copy_from_slice(&session_time.to_le_bytes());
    buf[19..23].copy_from_slice(&frame_id.to_le_bytes());
    buf[23..27].copy_from_slice(&frame_id.to_le_bytes());
    buf[27] = player_idx;
    buf[28] = 255;
}

fn build_session_packet(format: u16, session_uid: u64, track_id: i8, track_temp: i8) -> Vec<u8> {
    build_session_packet_with_weather(format, session_uid, track_id, 1, track_temp, 0)
}

fn build_session_packet_with_weather(
    format: u16,
    session_uid: u64,
    track_id: i8,
    weather_id: u8,
    track_temp: i8,
    safety_car: u8,
) -> Vec<u8> {
    let size = if format == 2026 { 926 } else { 753 };
    let mut buf = vec![0u8; size];
    write_header(&mut buf, format, PACKET_ID_SESSION, session_uid, 1.0, 1, 0);
    let b = HEADER_SIZE;
    buf[b] = weather_id;
    buf[b + 1] = track_temp as u8;
    buf[b + 2] = 23u8; // air temp 23C
    buf[b + 3] = 26; // total laps
    buf[b + 4..b + 6].copy_from_slice(&5891u16.to_le_bytes()); // Silverstone
    buf[b + 6] = 15; // Race
    buf[b + 7] = track_id as u8;
    buf[b + 13] = 80; // pit speed limit
    // Safety car status at base + 124
    buf[b + 124] = safety_car;
    // Weather forecast: 2 samples at base + 126 / base + 127
    buf[b + 126] = 2;
    // Sample 0: +10m Light Rain, track 31C (down), air 21C (down), rain 65%
    let s0 = b + 127;
    buf[s0] = 15; // Race
    buf[s0 + 1] = 10; // +10 min
    buf[s0 + 2] = 3; // Light Rain
    buf[s0 + 3] = 31u8;
    buf[s0 + 4] = 1; // down
    buf[s0 + 5] = 21u8;
    buf[s0 + 6] = 1; // down
    buf[s0 + 7] = 65; // 65% rain
    // Sample 1: +20m Heavy Rain, track 27C (down), air 19C (down), rain 90%
    let s1 = b + 127 + 8;
    buf[s1] = 15;
    buf[s1 + 1] = 20;
    buf[s1 + 2] = 4; // Heavy Rain
    buf[s1 + 3] = 27u8;
    buf[s1 + 4] = 1;
    buf[s1 + 5] = 19u8;
    buf[s1 + 6] = 1;
    buf[s1 + 7] = 90;
    // Forecast accuracy at base + 639 (0 = Perfect)
    buf[b + 639] = 0;
    // Pit stop window at base + 653..656
    buf[b + 653] = 11; // ideal lap
    buf[b + 654] = 14; // latest lap
    buf[b + 655] = 7; // rejoin P7
    buf
}

fn build_setup_packet(
    format: u16,
    session_uid: u64,
    player_idx: u8,
    front_wing: u8,
    brake_bias: u8,
) -> Vec<u8> {
    let max_cars = if format == 2026 { 24 } else { 22 };
    let size = HEADER_SIZE + max_cars * 50 + 4;
    let mut buf = vec![0u8; size];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_SETUPS,
        session_uid,
        1.0,
        2,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * 50;
    buf[base] = front_wing;
    buf[base + 1] = 24; // rear wing
    buf[base + 2] = 55; // on throttle
    buf[base + 3] = 50; // off throttle
    buf[base + 4..base + 8].copy_from_slice(&(-3.5f32).to_le_bytes());
    buf[base + 8..base + 12].copy_from_slice(&(-2.0f32).to_le_bytes());
    buf[base + 12..base + 16].copy_from_slice(&(0.02f32).to_le_bytes());
    buf[base + 16..base + 20].copy_from_slice(&(0.14f32).to_le_bytes());
    buf[base + 20] = 38; // front susp
    buf[base + 21] = 12; // rear susp
    buf[base + 22] = 14; // front arb
    buf[base + 23] = 8; // rear arb
    buf[base + 24] = 22; // front ride height
    buf[base + 25] = 48; // rear ride height
    buf[base + 26] = 100; // brake pressure
    buf[base + 27] = brake_bias;
    buf[base + 28] = 50; // engine braking
    buf[base + 29..base + 33].copy_from_slice(&(20.5f32).to_le_bytes()); // RL
    buf[base + 33..base + 37].copy_from_slice(&(20.6f32).to_le_bytes()); // RR
    buf[base + 37..base + 41].copy_from_slice(&(23.0f32).to_le_bytes()); // FL
    buf[base + 41..base + 45].copy_from_slice(&(23.1f32).to_le_bytes()); // FR
    buf[base + 45] = 0; // ballast
    buf[base + 46..base + 50].copy_from_slice(&(44.5f32).to_le_bytes());
    let nfw_off = HEADER_SIZE + max_cars * 50;
    buf[nfw_off..nfw_off + 4].copy_from_slice(&(front_wing as f32).to_le_bytes());
    buf
}

fn build_motion_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    g_lat: f32,
    g_lon: f32,
) -> Vec<u8> {
    if format == 2026 {
        let mut buf = vec![0u8; 1325];
        write_header(
            &mut buf,
            2026,
            PACKET_ID_MOTION,
            session_uid,
            session_time,
            frame_id,
            player_idx,
        );
        let base = HEADER_SIZE + (player_idx as usize) * 54;
        let q_lat = (g_lat * 1000.0).round() as i16;
        let q_lon = (g_lon * 1000.0).round() as i16;
        buf[base + 36..base + 38].copy_from_slice(&q_lat.to_le_bytes());
        buf[base + 38..base + 40].copy_from_slice(&q_lon.to_le_bytes());
        buf
    } else {
        let mut buf = vec![0u8; 1349];
        write_header(
            &mut buf,
            2025,
            PACKET_ID_MOTION,
            session_uid,
            session_time,
            frame_id,
            player_idx,
        );
        let base = HEADER_SIZE + (player_idx as usize) * 60;
        buf[base + 36..base + 40].copy_from_slice(&g_lat.to_le_bytes());
        buf[base + 40..base + 44].copy_from_slice(&g_lon.to_le_bytes());
        buf
    }
}

fn build_motion_ex_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
) -> Vec<u8> {
    let mut buf = vec![0u8; 273];
    write_header(
        &mut buf,
        format,
        PACKET_ID_MOTION_EX,
        session_uid,
        session_time,
        frame_id,
        player_idx,
    );
    let b = HEADER_SIZE;
    // suspensionPosition [RL, RR, FL, FR]
    for (i, v) in [12.1f32, 12.2, 8.3, 8.4].iter().enumerate() {
        buf[b + i * 4..b + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    // wheelSlipRatio
    for (i, v) in [0.05f32, 0.04, 0.01, 0.02].iter().enumerate() {
        buf[b + 64 + i * 4..b + 64 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    // wheelSlipAngle
    for (i, v) in [0.11f32, 0.10, 0.07, 0.08].iter().enumerate() {
        buf[b + 80 + i * 4..b + 80 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    // frontAeroHeight & rearAeroHeight
    buf[b + 188..b + 192].copy_from_slice(&(0.0185f32).to_le_bytes());
    buf[b + 192..b + 196].copy_from_slice(&(0.0412f32).to_le_bytes());
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_lap_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    lap_num: u8,
    lap_distance: f32,
    current_lap_ms: u32,
    last_lap_ms: u32,
    s1_ms: u32,
    s2_ms: u32,
    invalid: bool,
    pit_status: u8,
) -> Vec<u8> {
    let max_cars = if format == 2026 { 24 } else { 22 };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * 57 + 2];
    write_header(
        &mut buf,
        format,
        PACKET_ID_LAP_DATA,
        session_uid,
        session_time,
        frame_id,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * 57;
    buf[base..base + 4].copy_from_slice(&last_lap_ms.to_le_bytes());
    buf[base + 4..base + 8].copy_from_slice(&current_lap_ms.to_le_bytes());
    let s1_min = (s1_ms / 60_000) as u8;
    let s1_rem = (s1_ms % 60_000) as u16;
    let s2_min = (s2_ms / 60_000) as u8;
    let s2_rem = (s2_ms % 60_000) as u16;
    buf[base + 8..base + 10].copy_from_slice(&s1_rem.to_le_bytes());
    buf[base + 10] = s1_min;
    buf[base + 11..base + 13].copy_from_slice(&s2_rem.to_le_bytes());
    buf[base + 13] = s2_min;
    buf[base + 20..base + 24].copy_from_slice(&lap_distance.to_le_bytes());
    buf[base + 33] = lap_num;
    buf[base + 34] = pit_status;
    buf[base + 37] = if invalid { 1 } else { 0 };
    buf[base + 44] = 1; // flying lap
    buf[base + 45] = 2; // active
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_telemetry_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    speed: u16,
    inner_temps: [u8; 4],
) -> Vec<u8> {
    build_telemetry_packet_with_psi(
        format,
        session_uid,
        session_time,
        frame_id,
        player_idx,
        speed,
        inner_temps,
        [21.6, 21.7, 23.4, 23.5],
    )
}

#[allow(clippy::too_many_arguments)]
fn build_telemetry_packet_with_psi(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    speed: u16,
    inner_temps: [u8; 4],
    pressures_psi: [f32; 4],
) -> Vec<u8> {
    let (max_cars, car_size) = if format == 2026 { (24, 59) } else { (22, 60) };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * car_size + 3];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_TELEMETRY,
        session_uid,
        session_time,
        frame_id,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * car_size;
    buf[base..base + 2].copy_from_slice(&speed.to_le_bytes());
    buf[base + 2..base + 6].copy_from_slice(&(0.95f32).to_le_bytes()); // throttle
    buf[base + 6..base + 10].copy_from_slice(&(-0.25f32).to_le_bytes()); // steer
    buf[base + 10..base + 14].copy_from_slice(&(0.0f32).to_le_bytes()); // brake
    buf[base + 15] = 7u8; // gear 7
    buf[base + 18] = 1; // DRS on
    for (i, bt) in [510u16, 515, 620, 625].iter().enumerate() {
        buf[base + 22 + i * 2..base + 24 + i * 2].copy_from_slice(&bt.to_le_bytes());
    }
    buf[base + 30..base + 34].copy_from_slice(&[90, 91, 96, 94]); // surface
    buf[base + 34..base + 38].copy_from_slice(&inner_temps); // inner
    let psi_offset = if format == 2026 { 39 } else { 40 };
    for (i, p) in pressures_psi.iter().enumerate() {
        buf[base + psi_offset + i * 4..base + psi_offset + (i + 1) * 4]
            .copy_from_slice(&p.to_le_bytes());
    }
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_status_packet(
    format: u16,
    session_uid: u64,
    player_idx: u8,
    compound: u8,
    age_laps: u8,
    fuel: f32,
    fuel_laps: f32,
    ers_j: f32,
) -> Vec<u8> {
    let (max_cars, car_size) = if format == 2026 { (24, 59) } else { (22, 55) };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * car_size];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_STATUS,
        session_uid,
        10.0,
        10,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * car_size;
    buf[base + 5..base + 9].copy_from_slice(&fuel.to_le_bytes());
    buf[base + 13..base + 17].copy_from_slice(&fuel_laps.to_le_bytes());
    buf[base + 25] = compound;
    buf[base + 26] = 17; // Medium visual
    buf[base + 27] = age_laps;
    buf[base + 37..base + 41].copy_from_slice(&ers_j.to_le_bytes());
    buf[base + 41] = 1; // Medium ERS
    buf
}

fn build_damage_packet(format: u16, session_uid: u64, player_idx: u8, wear: [f32; 4]) -> Vec<u8> {
    let max_cars = if format == 2026 { 24 } else { 22 };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * 46];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_DAMAGE,
        session_uid,
        10.0,
        11,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * 46;
    for (i, w) in wear.iter().enumerate() {
        buf[base + i * 4..base + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    buf
}

fn build_swofty_track_packet(session_uid: u64, key: &str) -> Vec<u8> {
    let mut buf = vec![0u8; 98];
    write_header(
        &mut buf,
        2025,
        PACKET_ID_SWOFTY_TRACK,
        session_uid,
        1.0,
        1,
        0,
    );
    buf[HEADER_SIZE..HEADER_SIZE + 4].copy_from_slice(&2297057032u32.to_le_bytes());
    buf[HEADER_SIZE + 4] = 250;
    let bytes = key.as_bytes();
    let len = bytes.len().min(63);
    buf[HEADER_SIZE + 5..HEADER_SIZE + 5 + len].copy_from_slice(&bytes[..len]);
    buf
}

#[test]
fn decodes_both_2025_and_2026_formats_and_swofty_track() {
    // 2025 format (22 cars)
    let m25 = build_motion_packet(2025, 42, 5.0, 100, 3, -3.25, 1.45);
    match decode_packet(&m25).unwrap() {
        DecodedPacket::Motion(h, m) => {
            assert_eq!(h.packet_format, 2025);
            assert!((m.g_force_lateral - (-3.25)).abs() < 1e-4);
            assert!((m.g_force_longitudinal - 1.45).abs() < 1e-4);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let t25 = build_telemetry_packet_with_psi(
        2025,
        42,
        5.0,
        100,
        3,
        305,
        [97, 96, 101, 100],
        [21.4, 21.5, 23.1, 23.2],
    );
    match decode_packet(&t25).unwrap() {
        DecodedPacket::CarTelemetry(_, t) => {
            assert_eq!(t.speed_kph, 305);
            assert_eq!(t.tyres_inner_temperature_c, [97, 96, 101, 100]);
            for (got, exp) in t.tyres_pressure_psi.iter().zip([21.4, 21.5, 23.1, 23.2]) {
                assert!(
                    (got - exp).abs() < 1e-4,
                    "2025 psi mismatch: {got} != {exp}"
                );
            }
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 2026 Season Pack (24 cars, player index 23, quantized int16 G-forces)
    let m26 = build_motion_packet(2026, 99, 6.0, 101, 23, -3.45, -4.12);
    match decode_packet(&m26).unwrap() {
        DecodedPacket::Motion(h, m) => {
            assert_eq!(h.packet_format, 2026);
            assert!((m.g_force_lateral - (-3.45)).abs() < 1e-3);
            assert!((m.g_force_longitudinal - (-4.12)).abs() < 1e-3);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let t26 = build_telemetry_packet(2026, 99, 6.0, 101, 23, 318, [99, 98, 105, 103]);
    match decode_packet(&t26).unwrap() {
        DecodedPacket::CarTelemetry(_, t) => {
            assert_eq!(t.speed_kph, 318);
            assert_eq!(t.tyres_inner_temperature_c, [99, 98, 105, 103]);
            for (got, exp) in t.tyres_pressure_psi.iter().zip([21.6, 21.7, 23.4, 23.5]) {
                assert!(
                    (got - exp).abs() < 1e-4,
                    "2026 psi mismatch: {got} != {exp}"
                );
            }
        }
        other => panic!("unexpected: {other:?}"),
    }

    let s26 = build_status_packet(2026, 99, 23, 18, 4, 34.5, 18.2, 2_500_000.0);
    match decode_packet(&s26).unwrap() {
        DecodedPacket::CarStatus(_, s) => {
            assert_eq!(s.player.actual_tyre_compound, 18);
            assert_eq!(s.player.tyres_age_laps, 4);
            assert!((s.player.fuel_in_tank_kg - 34.5).abs() < 1e-3);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let st200 = build_swofty_track_packet(99, "mod.sepang/sepang_gp");
    match decode_packet(&st200).unwrap() {
        DecodedPacket::SwoftyTrack(_, t) => {
            assert_eq!(t.track_key, "mod.sepang/sepang_gp");
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Verify weather forecast, safety car, and pit window decode identically in 2025 & 2026
    for fmt in [2025u16, 2026u16] {
        let sess_pkt = build_session_packet_with_weather(fmt, 99, 7, 3, 30, 2);
        match decode_packet(&sess_pkt).unwrap() {
            DecodedPacket::Session(_, s) => {
                assert_eq!(s.weather_id, 3);
                assert_eq!(s.safety_car_status_id, 2);
                assert_eq!(s.forecast_accuracy_id, 0);
                assert_eq!(s.weather_forecast.len(), 2);
                assert_eq!(s.weather_forecast[0].time_offset_min, 10);
                assert_eq!(s.weather_forecast[0].weather, "Light Rain");
                assert_eq!(s.weather_forecast[0].rain_percentage, 65);
                assert_eq!(s.weather_forecast[1].time_offset_min, 20);
                assert_eq!(s.weather_forecast[1].weather, "Heavy Rain");
                assert_eq!(s.weather_forecast[1].rain_percentage, 90);
                assert_eq!(s.pit_stop_window_ideal_lap, 11);
                assert_eq!(s.pit_stop_window_latest_lap, 14);
                assert_eq!(s.pit_stop_rejoin_position, 7);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}

#[test]
fn tracker_handles_5hz_downsampling_flashback_pit_and_valid_hotlap_selection() {
    let mut tracker = TelemetryTracker::new();
    let cfg = AddonConfig {
        sampling_mode: SamplingMode::Hz5,
        hotlap_selection: HotlapSelectionMode::FastestValid,
        recent_laps_window: 5,
        ..AddonConfig::default()
    };
    let uid = 7777u64;

    tracker.ingest(
        decode_packet(&build_session_packet(2025, uid, 7, 34)).unwrap(),
        &cfg,
    );
    let trig_init = tracker.ingest(
        decode_packet(&build_setup_packet(2025, uid, 0, 28, 55)).unwrap(),
        &cfg,
    );
    assert!(trig_init.export_summary);

    // Start Lap 1 wear = [10, 10, 12, 11]
    tracker.ingest(
        decode_packet(&build_damage_packet(2025, uid, 0, [10.0, 10.0, 12.0, 11.0])).unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_status_packet(
            2025,
            uid,
            0,
            18,
            1,
            42.0,
            24.0,
            2_400_000.0,
        ))
        .unwrap(),
        &cfg,
    );

    // Simulate an 86-second lap at 60Hz (5160 frames), with a flashback at t=40s -> rewinding distance.
    let mut t = 10.0f32;
    let total_steps = 430; // 86 seconds at 5Hz
    for step in 0..total_steps {
        let dist = step as f32 * 13.7;
        let lap_ms = step * 200;
        let s1 = if step >= 140 { 28_110 } else { 0 };
        let s2 = if step >= 310 { 35_620 } else { 0 };
        tracker.ingest(
            decode_packet(&build_motion_packet(2025, uid, t, step, 0, 2.5, -1.2)).unwrap(),
            &cfg,
        );
        tracker.ingest(
            decode_packet(&build_motion_ex_packet(2025, uid, t, step, 0)).unwrap(),
            &cfg,
        );
        tracker.ingest(
            decode_packet(&build_lap_packet(
                2025, uid, t, step, 0, 1, dist, lap_ms, 0, s1, s2, false, 0,
            ))
            .unwrap(),
            &cfg,
        );
        let peak = if step == 200 { 109 } else { 96 };
        tracker.ingest(
            decode_packet(&build_telemetry_packet(
                2025,
                uid,
                t,
                step,
                0,
                280,
                [95, 94, peak, 97],
            ))
            .unwrap(),
            &cfg,
        );
        t += 0.2;
    }

    // Inject a flashback backwards by 150m near end of lap, then continue to finish.
    let rewind_dist = 420.0 * 13.7 - 150.0;
    tracker.ingest(
        decode_packet(&build_lap_packet(
            2025,
            uid,
            t,
            999,
            0,
            1,
            rewind_dist,
            84_000,
            0,
            28_110,
            35_620,
            false,
            0,
        ))
        .unwrap(),
        &cfg,
    );
    t += 0.2;

    // End of Lap 1 wear = [13.5, 13.2, 16.5, 14.8] -> cross into Lap 2 with lapTime 87_432ms
    tracker.ingest(
        decode_packet(&build_damage_packet(2025, uid, 0, [13.5, 13.2, 16.5, 14.8])).unwrap(),
        &cfg,
    );
    let trig_lap1 = tracker.ingest(
        decode_packet(&build_lap_packet(
            2025, uid, t, 1000, 0, 2, 5.0, 100, 87_432, 0, 0, false, 0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(trig_lap1.export_summary);
    assert!(trig_lap1.export_hotlap);
    assert_eq!(trig_lap1.completed_lap, Some(1));

    // Pit entry + tyre change + setup change during Lap 2 (invalidated faster lap)
    tracker.ingest(
        decode_packet(&build_lap_packet(
            2025,
            uid,
            t + 0.5,
            1001,
            0,
            2,
            100.0,
            2000,
            87_432,
            0,
            0,
            true,
            1,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_telemetry_packet(
            2025,
            uid,
            t + 0.5,
            1001,
            0,
            80,
            [85, 85, 85, 85],
        ))
        .unwrap(),
        &cfg,
    );
    let trig_setup = tracker.ingest(
        decode_packet(&build_setup_packet(2025, uid, 0, 30, 56)).unwrap(),
        &cfg,
    );
    assert!(trig_setup.export_summary);
    let trig_tyre = tracker.ingest(
        decode_packet(&build_status_packet(
            2025,
            uid,
            0,
            19,
            0,
            38.0,
            22.0,
            3_000_000.0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(trig_tyre.export_summary);

    // Finish Lap 2 (faster 85_000 ms, but INVALID!) -> cross into Lap 3
    tracker.ingest(
        decode_packet(&build_lap_packet(
            2025,
            uid,
            t + 2.0,
            1002,
            0,
            3,
            2.0,
            50,
            85_000,
            0,
            0,
            false,
            0,
        ))
        .unwrap(),
        &cfg,
    );

    // Mid-race rain onset + VSC should trigger immediate summary.json export.
    let trig_sc = tracker.ingest(
        decode_packet(&build_session_packet_with_weather(2025, uid, 7, 3, 29, 2)).unwrap(),
        &cfg,
    );
    assert!(trig_sc.export_summary);

    let summary = tracker.build_summary(&cfg, None);
    let sess = summary.session.as_ref().unwrap();
    assert_eq!(sess.weather, "Light Rain");
    assert_eq!(sess.safety_car_status, "Virtual Safety Car");
    assert_eq!(sess.forecast_accuracy, "Perfect");
    assert_eq!(sess.weather_forecast.len(), 2);
    assert_eq!(sess.weather_forecast[0].rain_percentage, 65);
    assert_eq!(sess.pit_stop_window.as_ref().unwrap().ideal_lap, 11);
    assert_eq!(summary.total_completed_laps, 2);
    let lap1 = &summary.recent_laps[0];
    assert_eq!(lap1.lap_number, 1);
    assert!(lap1.valid);
    assert_eq!(lap1.sector1_ms, 28_110);
    assert_eq!(lap1.sector2_ms, 35_620);
    assert_eq!(lap1.sector3_ms, 23_702);
    assert!((lap1.tyres.wear_delta_pct.fl - 4.5).abs() < 0.05);
    assert_eq!(lap1.tyres.inner_temp_max_c.fl, 109);
    // Hotlap must pick Lap 1 (valid) over Lap 2 (faster but invalid).
    assert_eq!(summary.hotlap_csv_info.as_ref().unwrap().lap_number, 1);

    // Verify 5Hz trace row count (~400-450 rows) and monotonic lap_distance_m after flashback.
    let csv = tracker.render_hotlap_csv(cfg.hotlap_selection).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    let data_rows = lines.len() - 1;
    assert!(
        (400..=440).contains(&data_rows),
        "expected ~400-440 rows after 5Hz + flashback, got {data_rows}"
    );
    let mut prev_d = -1.0f32;
    for row in &lines[1..] {
        let d: f32 = row.split(',').next().unwrap().parse().unwrap();
        assert!(
            d >= prev_d - 0.1,
            "lap_distance_m not monotonic: {d} < {prev_d}"
        );
        prev_d = d;
    }
    assert!(summary.setup_and_pit_events.len() >= 3);
}

#[test]
fn command_bridge_validates_ranges_and_computes_setup_diffs() {
    let dir = temp_dir("cmd_bridge");
    let mut bridge = CommandBridge::new();

    let current_setup = match decode_packet(&build_setup_packet(2025, 1, 0, 28, 55)).unwrap() {
        DecodedPacket::CarSetup(_, s) => s,
        _ => unreachable!(),
    };

    // Valid command
    let ok_req = AiCommandRequest {
        schema_version: 1,
        command_id: Some("cmd-001".to_string()),
        source: "mcp".to_string(),
        created_at_utc: None,
        apply_mode: "next_garage_or_pit".to_string(),
        reason: "Add front bite and lower FL psi".to_string(),
        car_setup_patch: Some(CarSetupPatch {
            front_wing: Some(30),
            brake_bias_pct: Some(56),
            tyre_pressure_psi: Some(WheelPatch {
                fl: Some(22.8),
                ..Default::default()
            }),
            ..Default::default()
        }),
        pit_strategy_patch: Some(PitStrategyPatch {
            target_ers_deploy_mode: Some("Medium".to_string()),
            ..Default::default()
        }),
    };
    let rec = bridge.submit(ok_req, Some(&current_setup), &dir).unwrap();
    assert_eq!(rec.status, CommandStatus::StagedManualOrDll);
    assert!(rec.validation_errors.is_empty());
    assert!(
        rec.diffs
            .iter()
            .any(|d| d.field == "front_wing" && d.delta == "+2")
    );
    assert!(
        rec.diffs
            .iter()
            .any(|d| d.field == "tyre_pressure_psi.fl" && d.delta == "-0.2")
    );
    assert!(dir.join("command_queue.json").exists());
    assert!(dir.join("command_status.json").exists());

    // Out-of-range invalid command
    let bad_req = AiCommandRequest {
        schema_version: 1,
        command_id: Some("cmd-bad".to_string()),
        source: "mcp".to_string(),
        created_at_utc: None,
        apply_mode: "manual".to_string(),
        reason: "Invalid test".to_string(),
        car_setup_patch: Some(CarSetupPatch {
            front_wing: Some(99),
            brake_bias_pct: Some(12),
            ..Default::default()
        }),
        pit_strategy_patch: None,
    };
    let bad = bridge.submit(bad_req, Some(&current_setup), &dir).unwrap();
    assert_eq!(bad.status, CommandStatus::Rejected);
    assert_eq!(bad.validation_errors.len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let payload = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (hdr, resp_body) = text.split_once("\r\n\r\n").unwrap();
    let code: u16 = hdr
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (code, resp_body.to_string())
}

#[test]
fn end_to_end_swofty_rpc_live_udp_custom_dir_and_mcp_http_plus_stdio() {
    let bin = env!("CARGO_BIN_EXE_f1-ai-engineer-helper");
    let data_dir = temp_dir("e2e_data");
    let cache_dir = temp_dir("e2e_cache");
    let custom_export = temp_dir("e2e_custom_export");
    let udp_port = free_udp_port();
    let mcp_port = free_tcp_port();

    // Pre-write config with ephemeral test ports so we don't collide with anything.
    let init_cfg = AddonConfig {
        udp_port,
        mcp_http_port: mcp_port,
        mcp_http_enabled: true,
        sampling_mode: SamplingMode::Hz5,
        ..AddonConfig::default()
    };
    init_cfg.save(&data_dir).unwrap();

    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send_rpc = |stdin: &mut std::process::ChildStdin,
                    stdout: &mut BufReader<std::process::ChildStdout>,
                    msg: Value|
     -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            let val: Value = serde_json::from_str(&line).unwrap();
            // Skip asynchronous `invalidate` notifications if any arrive.
            if val.get("id").is_some() {
                return val;
            }
        }
    };

    // 1. Swofty `hello`
    let hello = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "id": 0,
            "method": "hello",
            "params": {
                "api": 1,
                "addon": "tasteroid.ai-engineer-telemetry",
                "data_dir": data_dir,
                "cache_dir": cache_dir,
                "profile": { "name": "default", "vanilla": false, "enabled": true },
                "launcher": "1.12.56"
            }
        }),
    );
    assert_eq!(hello["result"]["api"], 1);

    // 2. Pick a custom export folder via Swofty native folder picker event
    let pick_reply = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "id": 1,
            "method": "event",
            "params": {
                "section": "telemetry",
                "event": {
                    "picked": {
                        "id": "pick_export_dir",
                        "paths": [custom_export]
                    }
                }
            }
        }),
    );
    assert!(
        pick_reply["result"]["notice"]
            .as_str()
            .unwrap()
            .contains("updated")
    );

    // Wait briefly for UDP and HTTP MCP listeners to bind.
    thread::sleep(Duration::from_millis(200));

    // 3. Stream real F1 25 UDP packets over localhost
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = format!("127.0.0.1:{udp_port}");
    let uid = 55555u64;
    sender
        .send_to(&build_session_packet(2025, uid, 7, 35), &target)
        .unwrap();
    sender
        .send_to(&build_setup_packet(2025, uid, 0, 26, 55), &target)
        .unwrap();
    sender
        .send_to(
            &build_damage_packet(2025, uid, 0, [5.0, 5.0, 6.0, 5.5]),
            &target,
        )
        .unwrap();
    sender
        .send_to(
            &build_status_packet(2025, uid, 0, 18, 2, 40.0, 21.5, 2_800_000.0),
            &target,
        )
        .unwrap();

    // Send 15 samples at 5Hz on Lap 1, then cross finish line into Lap 2.
    for i in 0..15u32 {
        let t = 20.0 + i as f32 * 0.25;
        sender
            .send_to(&build_motion_packet(2025, uid, t, i, 0, 1.8, 0.5), &target)
            .unwrap();
        sender
            .send_to(&build_motion_ex_packet(2025, uid, t, i, 0), &target)
            .unwrap();
        sender
            .send_to(
                &build_lap_packet(
                    2025,
                    uid,
                    t,
                    i,
                    0,
                    1,
                    i as f32 * 50.0,
                    i * 250,
                    0,
                    28_000,
                    35_000,
                    false,
                    0,
                ),
                &target,
            )
            .unwrap();
        sender
            .send_to(
                &build_telemetry_packet(2025, uid, t, i, 0, 290, [96, 95, 102, 100]),
                &target,
            )
            .unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    sender
        .send_to(
            &build_damage_packet(2025, uid, 0, [8.0, 7.9, 10.2, 9.1]),
            &target,
        )
        .unwrap();
    sender
        .send_to(
            &build_lap_packet(2025, uid, 30.0, 50, 0, 2, 4.0, 100, 86_500, 0, 0, false, 0),
            &target,
        )
        .unwrap();

    // Wait for export files to appear in the custom directory.
    let latest_summary = custom_export.join("latest").join("summary.json");
    let latest_hotlap = custom_export.join("latest").join("hotlap.csv");
    for _ in 0..30 {
        if latest_summary.exists() && latest_hotlap.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        latest_summary.exists(),
        "custom latest/summary.json missing"
    );
    assert!(latest_hotlap.exists(), "custom latest/hotlap.csv missing");
    assert!(custom_export.join("mcp_config.example.json").exists());

    // 4. Verify Swofty UI view, tabs, and profile summary
    let view = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({ "id": 2, "method": "view", "params": { "section": "telemetry" } }),
    );
    assert_eq!(view["result"]["tick"], true);
    assert!(view["result"]["body"]["blocks"].is_array());

    let summary_card = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({ "id": 3, "method": "summary" }),
    );
    assert_eq!(summary_card["result"]["label"], "AI ENGINEER");

    // 5. Verify Streamable HTTP MCP (`POST /mcp`)
    let (code, init_body) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let init_json: Value = serde_json::from_str(&init_body).unwrap();
    assert_eq!(
        init_json["result"]["serverInfo"]["name"],
        "f1-25-ai-engineer-telemetry"
    );

    let (code, tools_body) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }).to_string(),
        ),
    );
    assert_eq!(code, 200);
    let tools_json: Value = serde_json::from_str(&tools_body).unwrap();
    assert_eq!(tools_json["result"]["tools"].as_array().unwrap().len(), 10);

    // 5b. Test In-Game Radio DLL heartbeat (with live MFD capabilities) + spoken radio ask -> MCP get_radio_requests -> MCP reply_to_radio -> DLL outbound poll
    let (code, _) = http_request(
        mcp_port,
        "POST",
        "/api/v1/radio/heartbeat",
        Some(
            &json!({
                "dll_version": "0.2.1",
                "voice_armed": true,
                "radio_available": true,
                "mfd_available": true,
                "cars_live_available": true,
                "fuel_mix_available": true,
                "setup_queue_available": true,
                "available_voice_commands": [
                    "Box",
                    "set full wets",
                    "set intermediates",
                    "adjust wing up",
                    "change wing down"
                ]
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);

    let (code, ask_body) = http_request(
        mcp_port,
        "POST",
        "/api/v1/radio/ask",
        Some(
            &json!({
                "source": "voice",
                "text": "银石高速弯轻微推头，帮我看最新遥测给前翼建议"
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let ask_val: Value = serde_json::from_str(&ask_body).unwrap();
    let req_id = ask_val["id"].as_str().unwrap().to_string();

    let (code, reqs_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": { "name": "get_radio_requests", "arguments": { "only_pending": true } }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let reqs_val: Value = serde_json::from_str(&reqs_call).unwrap();
    assert!(
        reqs_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&req_id)
    );

    let (code, reply_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "reply_to_radio",
                    "arguments": {
                        "request_id": req_id,
                        "radio_reply": "收到，高速弯前轮滑移角偏大，进站加2格前翼到28，本圈准备进站。",
                        "detailed_notes": "Maggotts-Becketts front slip angle peak; +2 front wing.",
                        "car_setup_patch": { "front_wing": 28 },
                        "run_game_command": "Box"
                    }
                }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let reply_val: Value = serde_json::from_str(&reply_call).unwrap();
    assert_eq!(reply_val["result"]["isError"], false);

    // Native DLL polls outbound queue and receives the reply + Box command
    let (code, out_body) = http_request(mcp_port, "GET", "/api/v1/radio/outbound", None);
    assert_eq!(code, 200);
    let out_val: Value = serde_json::from_str(&out_body).unwrap();
    assert_eq!(out_val["has_item"], true);
    assert_eq!(out_val["run_game_command"], "Box");
    assert!(out_val["text"].as_str().unwrap().contains("加2格前翼"));

    // 5c. Test MCP `execute_mfd_command` (Full Wets + Front Wing Up + Box + Brake Bias + Diff + Fuel Mix + Pit PSI)
    let (code, mfd_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": {
                    "name": "execute_mfd_command",
                    "arguments": {
                        "reason": "Heavy rain arriving; box for Full Wets with more front wing",
                        "target_tyre_compound": "Wet",
                        "next_front_wing_action": "up",
                        "box_this_lap": true,
                        "brake_bias_pct": 56,
                        "diff_on_throttle_pct": 55,
                        "target_fuel_mix": "Lean",
                        "next_tyre_pressure_psi": { "rl": 21.5, "rr": 21.5, "fl": 23.5, "fr": 23.5 },
                        "radio_reply": "收到，已切换全雨胎、前翼调高、刹车平衡56%、本圈进站。"
                    }
                }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let mfd_val: Value = serde_json::from_str(&mfd_call).unwrap();
    assert_eq!(mfd_val["result"]["isError"], false);

    let (code, mfd_out_body) = http_request(mcp_port, "GET", "/api/v1/radio/outbound", None);
    assert_eq!(code, 200);
    let mfd_out: Value = serde_json::from_str(&mfd_out_body).unwrap();
    assert_eq!(mfd_out["has_item"], true);
    let live_actions = &mfd_out["live_actions"];
    let mfd_cmd_id = live_actions["command_id"].as_str().unwrap().to_string();
    assert!(!mfd_cmd_id.is_empty());
    assert!((live_actions["brake_bias_ratio"].as_f64().unwrap() - 0.56).abs() < 0.001);
    assert!((live_actions["diff_on_throttle_ratio"].as_f64().unwrap() - 0.55).abs() < 0.001);
    assert_eq!(live_actions["fuel_mix"], "lean");
    let voice_cmds: Vec<&str> = live_actions["voice_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(voice_cmds, vec!["tyre:wet", "wing:up", "Box"]);

    // Native DLL reports execution results back -> command transitions to `applied`
    let (code, _) = http_request(
        mcp_port,
        "POST",
        "/api/v1/radio/action_result",
        Some(
            &json!({
                "command_id": mfd_cmd_id,
                "all_ok": true,
                "results": [
                    "mfd.brake_bias=56% -> ok",
                    "mfd.diff_on_throttle=55% -> ok",
                    "mfd.fuel_mix=lean -> ok",
                    "voice:'tyre:wet' ('set full wets') -> ok",
                    "voice:'wing:up' ('adjust wing up') -> ok",
                    "voice:'Box' ('Box') -> ok"
                ]
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);

    let (code, status_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 23,
                "method": "tools/call",
                "params": { "name": "get_command_status", "arguments": {} }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let status_val: Value = serde_json::from_str(&status_call).unwrap();
    let status_text = status_val["result"]["content"][0]["text"].as_str().unwrap();
    assert!(status_text.contains("set full wets"));
    assert!(status_text.contains("adjust wing up"));
    assert!(status_text.contains("\"cars_live_available\": true"));

    let (code, sum_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "get_telemetry_summary", "arguments": {} }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let sum_val: Value = serde_json::from_str(&sum_call).unwrap();
    assert_eq!(sum_val["result"]["isError"], false);
    assert!(
        sum_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Silverstone")
    );

    let (code, prop_call) = http_request(
        mcp_port,
        "POST",
        "/mcp",
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "propose_setup_change",
                    "arguments": {
                        "reason": "Increase front wing by 2 clicks for Maggotts/Becketts",
                        "car_setup_patch": { "front_wing": 28 }
                    }
                }
            })
            .to_string(),
        ),
    );
    assert_eq!(code, 200);
    let prop_val: Value = serde_json::from_str(&prop_call).unwrap();
    assert_eq!(prop_val["result"]["isError"], false);
    assert!(
        prop_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"+2\"")
    );

    // 6. Verify `--mcp` stdio bridge mode talking to the live plugin!
    let mut mcp_stdio = Command::new(bin)
        .args([
            "--mcp",
            "--api-url",
            &format!("http://127.0.0.1:{mcp_port}"),
            "--export-dir",
            &custom_export.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut s_in = mcp_stdio.stdin.take().unwrap();
        writeln!(
            s_in,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": "get_hotlap_csv", "arguments": {} }
            })
        )
        .unwrap();
    }
    let mcp_out = mcp_stdio.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let out_str = String::from_utf8_lossy(&mcp_out.stdout);
    assert!(out_str.contains("lap_distance_m,current_lap_time_ms"));

    // 7. Shut down Swofty plugin cleanly and verify `--mcp` offline file fallback works too!
    drop(stdin);
    let exit = child.wait().unwrap();
    assert!(exit.success());

    let mut mcp_offline = Command::new(bin)
        .args([
            "--mcp",
            "--api-url",
            &format!("http://127.0.0.1:{mcp_port}"),
            "--export-dir",
            &custom_export.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut s_in = mcp_offline.stdin.take().unwrap();
        writeln!(
            s_in,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": { "name": "get_telemetry_summary", "arguments": {} }
            })
        )
        .unwrap();
    }
    let offline_out = mcp_offline.wait_with_output().unwrap();
    assert!(offline_out.status.success());
    assert!(String::from_utf8_lossy(&offline_out.stdout).contains("Silverstone"));

    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_dir_all(&custom_export);
}

#[test]
fn llm_json_parsing_and_chinese_radio_sanitization_work() {
    let fenced = "```json\n{\"radio_reply\":\"前翼加两格，本圈进站换半雨胎。\",\"detailed_notes\":\"Rain 70% in 10m\",\"car_setup_patch\":{\"front_wing\":30},\"run_game_command\":\"Box\"}\n```";
    let parsed = f1_ai_engineer::llm_client::parse_llm_reply_json(fenced).unwrap();
    assert_eq!(parsed.radio_reply, "前翼加两格，本圈进站换半雨胎。");
    assert_eq!(parsed.car_setup_patch.unwrap().front_wing, Some(30));
    assert_eq!(parsed.run_game_command.as_deref(), Some("Box"));

    // Verify UTF-8 boundary safe truncation <= 240 bytes with no control chars
    let long_cn = "银石高速弯前轮过热需要降温并微调前翼与差速器\n".repeat(15);
    let safe = f1_ai_engineer::radio_hub::sanitize_for_radio(&long_cn);
    assert!(safe.len() <= 240);
    assert!(!safe.contains('\n'));
    assert!(!safe.is_empty());
}

#[test]
fn race_position_and_four_rival_time_deltas_are_computed_accurately() {
    for fmt in [2025u16, 2026u16] {
        let max_cars = if fmt == 2026 { 24 } else { 22 };
        let player_idx: u8 = 3; // Player is in P4

        // Build full-grid PacketLapData with 6 active cars (P1..P6)
        let mut lap_buf = vec![0u8; 29 + max_cars * 57 + 2];
        write_header(&mut lap_buf, fmt, 2, 777, 120.0, 100, player_idx);

        // (car_idx, pos, lap_num, front_ms, leader_ms, pit_status, num_pit_stops, penalties_s)
        let grid_specs = [
            (0usize, 1u8, 14u8, 0u32, 0u32, 0u8, 1u8, 0u8), // P1 leader
            (1, 2, 14, 2_100, 2_100, 0, 1, 0),              // P2 (-3.65s ahead of player)
            (2, 3, 14, 2_400, 4_500, 0, 1, 5),              // P3 (-1.25s ahead of player, +5s pen)
            (3, 4, 14, 1_250, 5_750, 0, 1, 0),              // P4 PLAYER
            (4, 5, 14, 850, 6_600, 1, 1, 0),                // P5 (+0.85s behind player, Pitting)
            (5, 6, 14, 2_100, 8_700, 0, 0, 0),              // P6 (+2.95s behind player)
        ];
        for (idx, pos, lap_num, front_ms, leader_ms, pit, stops, pen) in grid_specs {
            let b = 29 + idx * 57;
            let f_min = (front_ms / 60_000) as u8;
            let f_rem = (front_ms % 60_000) as u16;
            let l_min = (leader_ms / 60_000) as u8;
            let l_rem = (leader_ms % 60_000) as u16;
            lap_buf[b + 14..b + 16].copy_from_slice(&f_rem.to_le_bytes());
            lap_buf[b + 16] = f_min;
            lap_buf[b + 17..b + 19].copy_from_slice(&l_rem.to_le_bytes());
            lap_buf[b + 19] = l_min;
            lap_buf[b + 32] = pos;
            lap_buf[b + 33] = lap_num;
            lap_buf[b + 34] = pit;
            lap_buf[b + 35] = stops;
            lap_buf[b + 38] = pen;
            lap_buf[b + 44] = 4; // on track
            lap_buf[b + 45] = 2; // active
        }

        // Build full-grid PacketCarStatusData with distinct tyre compounds/ages per car
        let stride = if fmt == 2026 { 59 } else { 55 };
        let mut st_buf = vec![0u8; 29 + max_cars * stride];
        write_header(&mut st_buf, fmt, 7, 777, 120.0, 100, player_idx);
        // (car_idx, actual_compound, visual_compound, age_laps)
        let tyre_specs: [(usize, u8, u8, u8); 6] = [
            (0, 18, 18, 15), // P1 Hard 15L
            (1, 18, 18, 18), // P2 Hard 18L
            (2, 17, 17, 12), // P3 Medium 12L
            (3, 17, 17, 11), // P4 Player Medium 11L
            (4, 16, 16, 4),  // P5 Soft 4L
            (5, 17, 17, 9),  // P6 Medium 9L
        ];
        for (idx, actual, visual, age) in tyre_specs {
            let b = 29 + idx * stride;
            st_buf[b + 25] = actual;
            st_buf[b + 26] = visual;
            st_buf[b + 27] = age;
        }

        // Helper to build PacketParticipantsData (ID 4) for both 2025 (57B) and 2026 (60B).
        let build_participants = |entries: &[(usize, u16, u8, &str)]| -> Vec<u8> {
            let p_stride = if fmt == 2026 { 60 } else { 57 };
            let mut p_buf = vec![0u8; 29 + 1 + max_cars * p_stride];
            write_header(&mut p_buf, fmt, 4, 777, 120.0, 100, player_idx);
            p_buf[29] = entries.len() as u8; // m_numActiveCars
            for &(idx, team_id, race_num, name) in entries {
                let b = 30 + idx * p_stride;
                p_buf[b] = if idx == player_idx as usize { 0 } else { 1 };
                if fmt == 2026 {
                    p_buf[b + 5..b + 7].copy_from_slice(&team_id.to_le_bytes());
                    p_buf[b + 8] = race_num;
                    let bytes = name.as_bytes();
                    let n = bytes.len().min(31);
                    p_buf[b + 10..b + 10 + n].copy_from_slice(&bytes[..n]);
                } else {
                    p_buf[b + 3] = team_id as u8;
                    p_buf[b + 5] = race_num;
                    let bytes = name.as_bytes();
                    let n = bytes.len().min(31);
                    p_buf[b + 7..b + 7 + n].copy_from_slice(&bytes[..n]);
                }
            }
            p_buf
        };

        // Scenario A: Player (P4) and Teammate "LECLERC" (P1, outside P-2..P+2!) share team_id = 0
        // (also tests that zero-filled inactive trailing slots with team_id=0 are NOT matched).
        let p_buf_ahead = build_participants(&[
            (0, 0, 16, "LECLERC"),
            (1, 1, 1, "VERSTAPPEN"),
            (2, 2, 4, "NORRIS"),
            (3, 0, 44, "PLAYER"),
            (4, 3, 63, "RUSSELL"),
            (5, 2, 81, "PIASTRI"),
        ]);

        let mut tracker = TelemetryTracker::new();
        let cfg = AddonConfig::default();
        tracker.ingest(decode_packet(&p_buf_ahead).unwrap(), &cfg);
        tracker.ingest(decode_packet(&st_buf).unwrap(), &cfg);
        tracker.ingest(decode_packet(&lap_buf).unwrap(), &cfg);

        let summary = tracker.build_summary(&cfg, None);
        let rp = summary
            .race_position
            .expect("race_position should be present");
        assert_eq!(rp.current_position, 4);
        assert_eq!(rp.total_active_cars, 6);
        assert!((rp.delta_to_leader_s - 5.75).abs() < 0.01);
        assert!((rp.delta_to_car_in_front_s - 1.25).abs() < 0.01);

        // Two cars ahead: P3 NORRIS (-1.25s) and P2 VERSTAPPEN (-3.65s)
        assert_eq!(rp.cars_ahead.len(), 2);
        assert_eq!(rp.cars_ahead[0].relative_position, -1);
        assert_eq!(rp.cars_ahead[0].position, 3);
        assert_eq!(rp.cars_ahead[0].driver_name.as_deref(), Some("NORRIS"));
        assert!(!rp.cars_ahead[0].is_teammate);
        assert!((rp.cars_ahead[0].delta_seconds - (-1.25)).abs() < 0.01);
        assert_eq!(rp.cars_ahead[0].penalties_s, 5);
        assert_eq!(rp.cars_ahead[0].tyres_age_laps, Some(12));

        assert_eq!(rp.cars_ahead[1].relative_position, -2);
        assert_eq!(rp.cars_ahead[1].position, 2);
        assert_eq!(rp.cars_ahead[1].driver_name.as_deref(), Some("VERSTAPPEN"));
        assert!((rp.cars_ahead[1].delta_seconds - (-3.65)).abs() < 0.01);
        assert_eq!(rp.cars_ahead[1].tyres_age_laps, Some(18));

        // Two cars behind: P5 RUSSELL (+0.85s, Pitting) and P6 PIASTRI (+2.95s)
        assert_eq!(rp.cars_behind.len(), 2);
        assert_eq!(rp.cars_behind[0].relative_position, 1);
        assert_eq!(rp.cars_behind[0].position, 5);
        assert_eq!(rp.cars_behind[0].driver_name.as_deref(), Some("RUSSELL"));
        assert!((rp.cars_behind[0].delta_seconds - 0.85).abs() < 0.01);
        assert_eq!(rp.cars_behind[0].pit_status, "Pitting");
        assert_eq!(rp.cars_behind[0].tyres_age_laps, Some(4));

        assert_eq!(rp.cars_behind[1].relative_position, 2);
        assert_eq!(rp.cars_behind[1].position, 6);
        assert_eq!(rp.cars_behind[1].driver_name.as_deref(), Some("PIASTRI"));
        assert!((rp.cars_behind[1].delta_seconds - 2.95).abs() < 0.01);
        assert_eq!(rp.cars_behind[1].tyres_age_laps, Some(9));

        // Teammate at P1 (-3 positions, -5.75s ahead on Hard 15L)
        let tm = rp.teammate.expect("teammate should be resolved at P1");
        assert_eq!(tm.position, 1);
        assert_eq!(tm.relative_position, -3);
        assert_eq!(tm.driver_name.as_deref(), Some("LECLERC"));
        assert_eq!(tm.race_number, Some(16));
        assert!(tm.is_teammate);
        assert!((tm.delta_seconds - (-5.75)).abs() < 0.01);
        assert_eq!(tm.tyres_age_laps, Some(15));

        // Scenario B: Teammate behind at P6 (+2 positions, +2.95s behind) — verifies both
        // `teammate` field and `cars_behind[1].is_teammate == true`.
        let p_buf_behind = build_participants(&[
            (0, 1, 1, "VERSTAPPEN"),
            (1, 2, 4, "NORRIS"),
            (2, 3, 63, "RUSSELL"),
            (3, 5, 44, "PLAYER"),
            (4, 2, 81, "PIASTRI"),
            (5, 5, 16, "LECLERC"),
        ]);
        tracker.ingest(decode_packet(&p_buf_behind).unwrap(), &cfg);
        let rp2 = tracker
            .build_race_position()
            .expect("race_position should update");
        assert!(rp2.cars_behind[1].is_teammate);
        let tm2 = rp2.teammate.expect("teammate should be resolved at P6");
        assert_eq!(tm2.position, 6);
        assert_eq!(tm2.relative_position, 2);
        assert_eq!(tm2.driver_name.as_deref(), Some("LECLERC"));
        assert!((tm2.delta_seconds - 2.95).abs() < 0.01);

        // Scenario C: Mid-lap PacketLapData on the SAME lap (Lap 14) must NOT recompute deltas,
        // and decode_packet_with_options(..., false) must skip parsing the rival grid entirely.
        let mut mid_lap_buf = lap_buf.clone();
        // Change player's front delta to 9_999ms on the same Lap 14
        let pb = 29 + (player_idx as usize) * 57;
        mid_lap_buf[pb + 14..pb + 16].copy_from_slice(&9_999u16.to_le_bytes());
        if let Some(DecodedPacket::LapData(_, lp_fast)) =
            f1_ai_engineer::protocol::decode_packet_with_options(&mid_lap_buf, false)
        {
            assert!(lp_fast.grid.is_empty(), "mid-lap fast decode skips grid");
        } else {
            panic!("expected LapData packet");
        }
        // Even if full grid is passed mid-lap, tracker keeps Lap 14's cached snapshot intact.
        tracker.store_raw_lap_packet(&mid_lap_buf);
        tracker.ingest(decode_packet(&mid_lap_buf).unwrap(), &cfg);
        let rp_mid = tracker.build_race_position().unwrap();
        assert_eq!(rp_mid.current_lap_num, 14);
        assert!(
            (rp_mid.cars_ahead[0].delta_seconds - (-1.25)).abs() < 0.01,
            "mid-lap update must not recalculate cached Lap 14 deltas"
        );

        // Scenario D: On-demand refresh (triggered when contacting AI engineer via radio or MCP)
        // immediately computes fresh mid-lap deltas from the cached raw LapData bytes.
        let rp_radio = tracker
            .refresh_race_position_now()
            .expect("on-demand refresh should return updated race_position");
        assert_eq!(rp_radio.current_lap_num, 14);
        assert!(
            (rp_radio.cars_ahead[0].delta_seconds - (-9.999)).abs() < 0.01,
            "radio/MCP on-demand refresh should compute live mid-lap deltas"
        );

        // Scenario E: Crossing into Lap 15 refreshes all rival & teammate deltas automatically once.
        let mut lap15_buf = mid_lap_buf;
        lap15_buf[pb + 14..pb + 16].copy_from_slice(&4_321u16.to_le_bytes());
        for (idx, ..) in grid_specs {
            let b = 29 + idx * 57;
            lap15_buf[b + 33] = 15; // advance to Lap 15
        }
        assert_eq!(
            f1_ai_engineer::protocol::peek_lap_data_key(&lap15_buf),
            Some((777, 15))
        );
        tracker.store_raw_lap_packet(&lap15_buf);
        tracker.ingest(decode_packet(&lap15_buf).unwrap(), &cfg);
        let rp15 = tracker.build_race_position().unwrap();
        assert_eq!(rp15.current_lap_num, 15);
        assert!(
            (rp15.cars_ahead[0].delta_seconds - (-4.321)).abs() < 0.01,
            "crossing into Lap 15 should refresh cached deltas"
        );
    }
}

#[cfg(unix)]
#[test]
fn antigravity_cli_stream_json_bridge_persists_session_and_replies_to_radio() {
    use f1_ai_engineer::config::{EngineerMode, TtsProvider};
    use f1_ai_engineer::radio_service::submit_radio_question;
    use f1_ai_engineer::state::AppState;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    let tmp_dir = temp_dir("agy_mock");
    let script_path = tmp_dir.join("mock_agy.sh");
    let script = r#"#!/usr/bin/env sh
if [ "$1" = "--version" ]; then
  echo "agy 1.9.0-mock"
  exit 0
fi
printf '{"event":"init","conversation_id":"conv-f1-race-99","init":{"cwd":".","tools":[],"permission_mode":"auto"}}\n'
turn=0
while IFS= read -r line; do
  turn=$((turn + 1))
  printf '{"event":"result","result":{"conversation_id":"conv-f1-race-99","status":"SUCCESS","response":"收到第%d轮呼叫，前车差距1.2秒，本圈可Undercut。","duration_seconds":0.1,"num_turns":%d}}\n' "$turn" "$turn"
done
"#;
    std::fs::write(&script_path, script).unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    // Probe version helper
    let ver = f1_ai_engineer::agy_cli::probe_agy_cli(&script_path.display().to_string()).unwrap();
    assert!(ver.contains("1.9.0-mock"));

    let cfg = AddonConfig {
        engineer_mode: EngineerMode::AntigravityCli,
        agy_cli_path: script_path.display().to_string(),
        tts_provider: TtsProvider::TextOnly,
        ..Default::default()
    };

    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("data"),
        tmp_dir.join("cache"),
        cfg,
    )));

    // Turn 1
    submit_radio_question(
        &state,
        "voice",
        "现在前车差多少？要不要Undercut？".to_string(),
    );
    for _ in 0..50 {
        let done = state.lock().unwrap().radio_hub.agy_status.turns_completed >= 1;
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Turn 2 on the SAME warm persistent process
    submit_radio_question(&state, "voice", "好，准备这圈进站换全雨胎。".to_string());
    for _ in 0..50 {
        let done = state.lock().unwrap().radio_hub.agy_status.turns_completed >= 2;
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    {
        let mut guard = state.lock().unwrap();
        assert!(guard.radio_hub.agy_status.active);
        assert_eq!(
            guard.radio_hub.agy_status.conversation_id.as_deref(),
            Some("conv-f1-race-99")
        );
        assert_eq!(guard.radio_hub.agy_status.turns_completed, 2);
        let msg1 = guard.radio_hub.pop_outbound().expect("first radio reply");
        let msg2 = guard.radio_hub.pop_outbound().expect("second radio reply");
        assert!(msg1.text.contains("第1轮"));
        assert!(msg2.text.contains("第2轮"));
    }

    // Reset warm session cleanly
    {
        let guard = state.lock().unwrap();
        guard.agy_bridge.reset_session(Arc::clone(&state));
    }
    for _ in 0..40 {
        let active = state.lock().unwrap().radio_hub.agy_status.active;
        if !active {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!state.lock().unwrap().radio_hub.agy_status.active);
    assert!(
        state
            .lock()
            .unwrap()
            .radio_hub
            .agy_status
            .conversation_id
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[allow(clippy::too_many_arguments)]
fn build_full_status_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    fuel_mix: u8,
    fuel_in_tank: f32,
    fuel_capacity: f32,
    fuel_laps: f32,
    ers_store_j: f32,
    ers_deploy_mode: u8,
    harvested_mguk_j: f32,
    harvested_mguh_j: f32,
    harvest_limit_j: f32,
    deployed_this_lap_j: f32,
) -> Vec<u8> {
    let (max_cars, car_size) = if format == 2026 { (24, 59) } else { (22, 55) };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * car_size];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_STATUS,
        session_uid,
        session_time,
        frame_id,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * car_size;
    buf[base + 2] = fuel_mix;
    buf[base + 3] = 56; // front brake bias
    buf[base + 5..base + 9].copy_from_slice(&fuel_in_tank.to_le_bytes());
    buf[base + 9..base + 13].copy_from_slice(&fuel_capacity.to_le_bytes());
    buf[base + 13..base + 17].copy_from_slice(&fuel_laps.to_le_bytes());
    buf[base + 25] = 18; // C3
    buf[base + 26] = 17; // Medium
    buf[base + 27] = 3; // age
    buf[base + 37..base + 41].copy_from_slice(&ers_store_j.to_le_bytes());
    buf[base + 41] = ers_deploy_mode;
    buf[base + 42..base + 46].copy_from_slice(&harvested_mguk_j.to_le_bytes());
    buf[base + 46..base + 50].copy_from_slice(&harvested_mguh_j.to_le_bytes());
    if format == 2026 {
        buf[base + 50..base + 54].copy_from_slice(&harvest_limit_j.to_le_bytes());
        buf[base + 54..base + 58].copy_from_slice(&deployed_this_lap_j.to_le_bytes());
    } else {
        buf[base + 50..base + 54].copy_from_slice(&deployed_this_lap_j.to_le_bytes());
    }
    buf
}

#[derive(Clone, Copy, Default)]
struct DamageSpec {
    wear: [f32; 4],
    tyres_dmg: [u8; 4],
    brakes_dmg: [u8; 4],
    blisters: [u8; 4],
    fl_wing: u8,
    fr_wing: u8,
    rear_wing: u8,
    floor: u8,
    diffuser: u8,
    sidepod: u8,
    drs_fault: bool,
    ers_fault: bool,
    gearbox: u8,
    engine: u8,
    mguh: u8,
    es: u8,
    ce: u8,
    ice: u8,
    mguk: u8,
    tc: u8,
    blown: bool,
    seized: bool,
}

fn build_full_damage_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    spec: DamageSpec,
) -> Vec<u8> {
    let max_cars = if format == 2026 { 24 } else { 22 };
    let mut buf = vec![0u8; HEADER_SIZE + max_cars * 46];
    write_header(
        &mut buf,
        format,
        PACKET_ID_CAR_DAMAGE,
        session_uid,
        session_time,
        frame_id,
        player_idx,
    );
    let base = HEADER_SIZE + (player_idx as usize) * 46;
    for (i, w) in spec.wear.iter().enumerate() {
        buf[base + i * 4..base + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    buf[base + 16..base + 20].copy_from_slice(&spec.tyres_dmg);
    buf[base + 20..base + 24].copy_from_slice(&spec.brakes_dmg);
    buf[base + 24..base + 28].copy_from_slice(&spec.blisters);
    buf[base + 28] = spec.fl_wing;
    buf[base + 29] = spec.fr_wing;
    buf[base + 30] = spec.rear_wing;
    buf[base + 31] = spec.floor;
    buf[base + 32] = spec.diffuser;
    buf[base + 33] = spec.sidepod;
    buf[base + 34] = u8::from(spec.drs_fault);
    buf[base + 35] = u8::from(spec.ers_fault);
    buf[base + 36] = spec.gearbox;
    buf[base + 37] = spec.engine;
    // Exact official order (+38..+43): MGU-H, ES, CE, ICE, MGU-K, TC
    buf[base + 38] = spec.mguh;
    buf[base + 39] = spec.es;
    buf[base + 40] = spec.ce;
    buf[base + 41] = spec.ice;
    buf[base + 42] = spec.mguk;
    buf[base + 43] = spec.tc;
    buf[base + 44] = u8::from(spec.blown);
    buf[base + 45] = u8::from(spec.seized);
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_session_packet_ext(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    session_type_id: u8,
    total_laps: u8,
    safety_car: u8,
    paused: bool,
    sc_periods: u8,
    vsc_periods: u8,
    rf_periods: u8,
) -> Vec<u8> {
    let size = if format == 2026 { 926 } else { 753 };
    let mut buf = vec![0u8; size];
    write_header(
        &mut buf,
        format,
        PACKET_ID_SESSION,
        session_uid,
        session_time,
        frame_id,
        0,
    );
    let b = HEADER_SIZE;
    buf[b] = 0; // clear
    buf[b + 1] = 32; // track temp
    buf[b + 2] = 24; // air temp
    buf[b + 3] = total_laps;
    buf[b + 4..b + 6].copy_from_slice(&5891u16.to_le_bytes());
    buf[b + 6] = session_type_id;
    buf[b + 7] = 7; // Silverstone
    buf[b + 13] = 80;
    buf[b + 14] = u8::from(paused);
    buf[b + 124] = safety_car;
    buf[b + 676] = sc_periods;
    buf[b + 677] = vsc_periods;
    buf[b + 678] = rf_periods;
    buf
}

fn build_event_packet(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    code: &[u8; 4],
    details: &[u8],
) -> Vec<u8> {
    let mut buf = vec![0u8; 45];
    write_header(
        &mut buf,
        format,
        f1_ai_engineer::protocol::PACKET_ID_EVENT,
        session_uid,
        session_time,
        frame_id,
        0,
    );
    buf[HEADER_SIZE..HEADER_SIZE + 4].copy_from_slice(code);
    let copy_len = details.len().min(buf.len() - (HEADER_SIZE + 4));
    buf[HEADER_SIZE + 4..HEADER_SIZE + 4 + copy_len].copy_from_slice(&details[..copy_len]);
    buf
}

#[allow(clippy::too_many_arguments)]
fn build_lap_packet_ext(
    format: u16,
    session_uid: u64,
    session_time: f32,
    frame_id: u32,
    player_idx: u8,
    lap_num: u8,
    lap_distance: f32,
    last_lap_ms: u32,
    driver_status: u8,
    result_status: u8,
) -> Vec<u8> {
    let mut buf = build_lap_packet(
        format,
        session_uid,
        session_time,
        frame_id,
        player_idx,
        lap_num,
        lap_distance,
        45_000,
        last_lap_ms,
        29_000,
        35_000,
        false,
        0,
    );
    let base = HEADER_SIZE + (player_idx as usize) * 57;
    buf[base + 44] = driver_status;
    buf[base + 45] = result_status;
    buf
}

#[test]
fn car_damage_fuel_and_per_lap_ers_deployment_decoded_for_2025_and_2026() {
    let cfg = AddonConfig::default();

    // 1. Verify full 46B CarDamageData PU byte order (+38..+43 = MGU-H, ES, CE, ICE, MGU-K, TC)
    // and 2025 (55B) vs 2026 (59B) CarStatus decoding.
    let dmg_spec = DamageSpec {
        wear: [10.5, 11.2, 14.8, 15.1],
        tyres_dmg: [4, 5, 12, 8],
        brakes_dmg: [2, 3, 6, 7],
        blisters: [1, 2, 9, 10],
        fl_wing: 15,
        fr_wing: 20,
        rear_wing: 5,
        floor: 12,
        diffuser: 8,
        sidepod: 3,
        drs_fault: true,
        ers_fault: false,
        gearbox: 22,
        engine: 18,
        mguh: 11,
        es: 22,
        ce: 33,
        ice: 44,
        mguk: 55,
        tc: 66,
        blown: false,
        seized: true,
    };

    for fmt in [2025u16, 2026u16] {
        let mut tracker = TelemetryTracker::new();
        tracker.ingest(
            decode_packet(&build_session_packet_ext(
                fmt, 700, 1.0, 1, 15, 20, 0, false, 1, 2, 1,
            ))
            .unwrap(),
            &cfg,
        );
        tracker.ingest(
            decode_packet(&build_full_damage_packet(fmt, 700, 2.0, 2, 0, dmg_spec)).unwrap(),
            &cfg,
        );
        let st_pkt = build_full_status_packet(
            fmt,
            700,
            3.0,
            3,
            0, // player_idx
            2, // Rich
            40.0,
            110.0,
            18.5,
            2_000_000.0,
            3, // Overtake (2025) / Boost (2026)
            1_200_000.0,
            800_000.0,
            3_500_000.0, // 2026 harvest limit
            1_500_000.0,
        );
        tracker.ingest(decode_packet(&st_pkt).unwrap(), &cfg);
        let summary = tracker.build_summary(&cfg, None);

        let sess = summary.session.expect("session export");
        assert_eq!(sess.num_safety_car_periods, 1);
        assert_eq!(sess.num_virtual_safety_car_periods, 2);
        assert_eq!(sess.num_red_flag_periods, 1);

        let fe = summary.fuel_and_ers.expect("fuel_and_ers export");
        assert_eq!(fe.fuel_mix_id, 2);
        assert_eq!(fe.fuel_mix, "Rich");
        assert!((fe.fuel_in_tank_kg - 40.0).abs() < 0.01);
        assert!((fe.fuel_capacity_kg - 110.0).abs() < 0.01);
        assert!((fe.ers_store_pct - 50.0).abs() < 0.01);
        assert_eq!(
            fe.ers_deploy_mode,
            if fmt == 2026 { "Boost" } else { "Overtake" }
        );
        assert!((fe.ers_deployed_this_lap_mj - 1.5).abs() < 1e-3);
        assert!((fe.ers_harvested_mguk_this_lap_mj - 1.2).abs() < 1e-3);
        assert!((fe.ers_harvested_mguh_this_lap_mj - 0.8).abs() < 1e-3);
        if fmt == 2026 {
            assert!((fe.ers_harvest_limit_per_lap_mj.unwrap() - 3.5).abs() < 1e-3);
        } else {
            assert!(fe.ers_harvest_limit_per_lap_mj.is_none());
        }

        let cd = summary.car_damage.expect("car_damage export");
        assert_eq!(cd.tyres_damage_pct.rl, 4);
        assert_eq!(cd.tyres_damage_pct.rr, 5);
        assert_eq!(cd.tyres_damage_pct.fl, 12);
        assert_eq!(cd.tyres_damage_pct.fr, 8);
        assert_eq!(cd.brakes_damage_pct.fr, 7);
        assert_eq!(cd.tyre_blisters_pct.fl, 9);
        assert_eq!(cd.aero.front_left_wing_pct, 15);
        assert_eq!(cd.aero.front_right_wing_pct, 20);
        assert_eq!(cd.aero.rear_wing_pct, 5);
        assert_eq!(cd.aero.floor_pct, 12);
        assert_eq!(cd.aero.diffuser_pct, 8);
        assert_eq!(cd.aero.sidepod_pct, 3);
        assert!(cd.faults.drs_fault);
        assert!(!cd.faults.ers_fault);
        assert_eq!(cd.power_unit.gearbox_damage_pct, 22);
        assert_eq!(cd.power_unit.engine_damage_pct, 18);
        assert_eq!(cd.power_unit.mguh_wear_pct, 11);
        assert_eq!(cd.power_unit.es_wear_pct, 22);
        assert_eq!(cd.power_unit.ce_wear_pct, 33);
        assert_eq!(cd.power_unit.ice_wear_pct, 44);
        assert_eq!(cd.power_unit.mguk_wear_pct, 55);
        assert_eq!(cd.power_unit.tc_wear_pct, 66);
        assert!(!cd.power_unit.engine_blown);
        assert!(cd.power_unit.engine_seized);
    }

    // 2. Per-lap fuel/ERS stats, out-of-order CarStatus guard, and paused-menu exclusion.
    let mut tracker = TelemetryTracker::new();
    tracker.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 701, 1.0, 10, 15, 20, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    // Start Lap 1 at frame 100
    tracker.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            701,
            10.0,
            100,
            0,
            1,
            50.0,
            110.0,
            20.0,
            3_000_000.0,
            1,
            0.0,
            0.0,
            0.0,
            0.0,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 701, 10.0, 100, 0, 1, 100.0, 0, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    // Two active samples in Medium (mode 1) and two in Overtake (mode 3)
    for (frame, mode, dep, mguk, mguh, fuel) in [
        (101, 1, 500_000.0, 300_000.0, 200_000.0, 49.5),
        (102, 1, 1_000_000.0, 700_000.0, 400_000.0, 49.0),
        (103, 3, 1_800_000.0, 1_000_000.0, 600_000.0, 48.6),
        (104, 3, 2_200_000.0, 1_500_000.0, 1_000_000.0, 48.2),
    ] {
        tracker.ingest(
            decode_packet(&build_full_status_packet(
                2025,
                701,
                10.0 + frame as f32 * 0.1,
                frame,
                0,
                1,
                fuel,
                110.0,
                19.0,
                2_600_000.0,
                mode,
                mguk,
                mguh,
                0.0,
                dep,
            ))
            .unwrap(),
            &cfg,
        );
    }
    // Pause game and emit a None (mode 0) status packet — must NOT skew mode breakdown.
    tracker.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 701, 25.0, 105, 15, 20, 0, true, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            701,
            25.1,
            106,
            0,
            1,
            48.2,
            110.0,
            19.0,
            2_600_000.0,
            0,
            1_500_000.0,
            1_000_000.0,
            0.0,
            2_200_000.0,
        ))
        .unwrap(),
        &cfg,
    );
    // Resume & cross into Lap 2 at frame 200
    tracker.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 701, 30.0, 199, 15, 20, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 701, 30.1, 200, 0, 2, 10.0, 91_234, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    let lap1 = &tracker.completed_laps[0].summary.strategy;
    assert_eq!(lap1.fuel_mix, "Standard");
    assert!((lap1.fuel_used_kg - 1.8).abs() < 0.01);
    assert!((lap1.ers_deployed_mj - 2.2).abs() < 1e-3);
    assert!((lap1.ers_harvested_mguk_mj - 1.5).abs() < 1e-3);
    assert!((lap1.ers_harvested_mguh_mj - 1.0).abs() < 1e-3);
    assert!((lap1.ers_harvested_total_mj - 2.5).abs() < 1e-3);
    assert!((lap1.ers_net_energy_mj - 0.3).abs() < 1e-3);
    assert!((lap1.ers_deploy_mode_pct.none - 0.0).abs() < 0.01);
    assert!((lap1.ers_deploy_mode_pct.medium - 50.0).abs() < 0.01);
    assert!((lap1.ers_deploy_mode_pct.overtake - 50.0).abs() < 0.01);

    // Out-of-order frame from Lap 1 (frame 190 < Lap 2 start_frame_id 200) must be ignored.
    tracker.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            701,
            30.2,
            190,
            0,
            1,
            48.2,
            110.0,
            19.0,
            2_000_000.0,
            2,
            3_900_000.0,
            3_900_000.0,
            0.0,
            3_900_000.0,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            701,
            31.0,
            210,
            0,
            1,
            46.5,
            110.0,
            18.0,
            2_000_000.0,
            1,
            400_000.0,
            200_000.0,
            0.0,
            500_000.0,
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 701, 120.0, 300, 0, 3, 10.0, 90_500, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    let lap2 = &tracker.completed_laps[1].summary.strategy;
    assert!((lap2.ers_deployed_mj - 0.5).abs() < 1e-3);
    assert!((lap2.ers_harvested_total_mj - 0.6).abs() < 1e-3);
}

#[test]
fn auto_strategy_triggers_on_interval_sc_red_flag_damage_and_final_laps() {
    use f1_ai_engineer::config::{EngineerMode, TtsProvider};
    use f1_ai_engineer::radio_service::{
        execute_mfd_strategy_command, submit_external_radio_reply,
    };
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::tracker::AutoStrategyTrigger;
    use std::sync::{Arc, Mutex};

    let mut cfg = AddonConfig::default();

    // 1. Non-race session (Qualifying = 5) never triggers.
    let mut t_q = TelemetryTracker::new();
    t_q.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 801, 1.0, 1, 5, 0, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    let trig_q_sc = t_q.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 801, 2.0, 2, 5, 0, 1, false, 1, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(trig_q_sc.auto_strategy.is_none());
    let trig_q_rf = t_q.ingest(
        decode_packet(&build_event_packet(2025, 801, 3.0, 3, b"RDFL", &[])).unwrap(),
        &cfg,
    );
    assert!(trig_q_rf.auto_strategy.is_none());

    // 2. Cold-start seeding + Formation Lap suppression & 3->0 fuel/ERS reset.
    let mut t = TelemetryTracker::new();
    // Cold-start Session already under Full SC (1) + pre-existing damage must NOT trigger.
    let tr_cold_s = t.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 802, 1.0, 1, 15, 15, 1, false, 1, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(tr_cold_s.auto_strategy.is_none());
    let tr_cold_d = t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            802,
            1.1,
            2,
            0,
            DamageSpec {
                fl_wing: 30,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(tr_cold_d.auto_strategy.is_none());

    // Formation Lap (sc=3) suppresses triggers and dirty ERS values reset on 3 -> 0.
    t.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 802, 2.0, 3, 15, 15, 3, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 802, 2.1, 4, 0, 1, 50.0, 0, 4, 2,
        ))
        .unwrap(),
        &cfg,
    );
    t.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            802,
            2.2,
            5,
            0,
            1,
            40.0,
            110.0,
            16.0,
            3_000_000.0,
            1,
            900_000.0,
            500_000.0,
            0.0,
            1_000_000.0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(
        t.ingest(
            decode_packet(&build_event_packet(2025, 802, 2.5, 6, b"RDFL", &[])).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );
    // Transition out of formation lap (3 -> 0) resets fuel/ERS accumulators cleanly.
    t.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 802, 3.0, 7, 15, 15, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    t.ingest(
        decode_packet(&build_full_status_packet(
            2025,
            802,
            4.0,
            8,
            0,
            1,
            39.0,
            110.0,
            15.0,
            3_000_000.0,
            1,
            200_000.0,
            100_000.0,
            0.0,
            300_000.0,
        ))
        .unwrap(),
        &cfg,
    );

    // 3. LapInterval (default 10) & FinalLaps (5) overlap priority (total 15 -> Lap 10 has 5 remaining -> FinalLaps wins!)
    let mut tr_lap10 = None;
    for next_lap in 2..=11u8 {
        let tr = t.ingest(
            decode_packet(&build_lap_packet_ext(
                2025,
                802,
                100.0 + next_lap as f32 * 50.0,
                20 + next_lap as u32 * 10,
                0,
                next_lap,
                10.0,
                90_000,
                1,
                2,
            ))
            .unwrap(),
            &cfg,
        );
        if next_lap == 2 {
            let lap1 = &t.completed_laps[0].summary.strategy;
            assert!((lap1.ers_deployed_mj - 0.3).abs() < 1e-3);
        }
        if next_lap == 11 {
            tr_lap10 = tr.auto_strategy;
        }
    }
    assert_eq!(
        tr_lap10,
        Some(AutoStrategyTrigger::FinalLaps {
            completed_lap: 10,
            remaining_laps: 5,
            total_laps: 15
        })
    );

    // FinalLaps is single-shot on Lap 11 -> Lap 12.
    let tr_lap11 = t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 802, 700.0, 200, 0, 12, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(tr_lap11.auto_strategy.is_none());

    // Cross-line flashback back to Lap 9 prunes completed_laps >= 9 and resets final_laps_fired.
    t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 802, 705.0, 201, 0, 9, 500.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(t.completed_laps.iter().all(|l| l.summary.lap_number < 9));
    // Re-crossing Lap 10 -> 11 fires FinalLaps again.
    t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 802, 750.0, 210, 0, 10, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    let tr_refire = t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 802, 800.0, 220, 0, 11, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_refire.auto_strategy,
        Some(AutoStrategyTrigger::FinalLaps { .. })
    ));

    // 4. Short-race guard (total_laps == 5 <= final_laps_count 5) & interval=0 disables LapInterval.
    let mut t_short = TelemetryTracker::new();
    let mut cfg_short = AddonConfig {
        auto_strategy_lap_interval: 0,
        auto_strategy_final_laps_count: 5,
        ..Default::default()
    };
    t_short.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 803, 1.0, 1, 15, 5, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg_short,
    );
    t_short.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 803, 2.0, 2, 0, 1, 10.0, 0, 1, 2,
        ))
        .unwrap(),
        &cfg_short,
    );
    let tr_short = t_short.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 803, 95.0, 10, 0, 2, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert!(tr_short.auto_strategy.is_none());

    // Custom LapInterval = 3 + 30s post-emergency suppression.
    cfg_short.auto_strategy_lap_interval = 3;
    cfg_short.auto_strategy_on_final_laps = false;
    t_short.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 803, 185.0, 20, 0, 3, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg_short,
    );
    // VSC event at t=260s sets last_emergency_trigger_time_s = 260.
    let tr_vsc = t_short.ingest(
        decode_packet(&build_event_packet(2025, 803, 260.0, 25, b"SCAR", &[2, 0])).unwrap(),
        &cfg_short,
    );
    assert_eq!(
        tr_vsc.auto_strategy,
        Some(AutoStrategyTrigger::SafetyCar {
            lap: 3,
            total_laps: 5,
            is_vsc: true
        })
    );
    // Session VSC status packet within 20s is deduplicated.
    let tr_vsc_dup = t_short.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 803, 265.0, 26, 15, 5, 2, false, 0, 1, 0,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert!(tr_vsc_dup.auto_strategy.is_none());
    // Escalation VSC -> Full SC fires immediately!
    let tr_full_sc = t_short.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 803, 268.0, 27, 15, 5, 1, false, 1, 1, 0,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert_eq!(
        tr_full_sc.auto_strategy,
        Some(AutoStrategyTrigger::SafetyCar {
            lap: 3,
            total_laps: 5,
            is_vsc: false
        })
    );
    // Crossing Lap 3 -> 4 at t=275s (< 30s after emergency) suppresses LapInterval!
    let tr_suppressed = t_short.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 803, 275.0, 30, 0, 4, 10.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert!(tr_suppressed.auto_strategy.is_none());

    // RedFlag via RDFL event and deduped against Session period count fallback within 20s.
    let tr_rf = t_short.ingest(
        decode_packet(&build_event_packet(2025, 803, 300.0, 40, b"RDFL", &[])).unwrap(),
        &cfg_short,
    );
    assert!(matches!(
        tr_rf.auto_strategy,
        Some(AutoStrategyTrigger::RedFlag { .. })
    ));
    let tr_rf_dup = t_short.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 803, 305.0, 41, 15, 5, 0, false, 1, 1, 1,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert!(tr_rf_dup.auto_strategy.is_none());
    // RedFlag via num_red_flag_periods fallback after 20s cooldown.
    let tr_rf_fb = t_short.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 803, 330.0, 42, 15, 5, 0, false, 1, 1, 2,
        ))
        .unwrap(),
        &cfg_short,
    );
    assert!(matches!(
        tr_rf_fb.auto_strategy,
        Some(AutoStrategyTrigger::RedFlag { .. })
    ));

    // 5. CarDamage: aero jump, dedup, repair reset, 15s cooldown (no baseline advance while suppressed),
    // gradual tyre dmg non-trigger vs spike/puncture, DRS/ERS fault, FLBK reset, finished/DNF vs terminal.
    cfg.auto_strategy_damage_threshold_pct = 10;
    cfg.auto_strategy_damage_debounce_s = 0;
    let mut t_d = TelemetryTracker::new();
    t_d.ingest(
        decode_packet(&build_session_packet_ext(
            2025, 804, 1.0, 1, 15, 20, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    t_d.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 804, 2.0, 2, 0, 2, 100.0, 90_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    // Seed clean baseline
    assert!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                3.0,
                3,
                0,
                DamageSpec::default()
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );
    // Gradual tyre damage +1% repeatedly must NOT trigger.
    for step in 1..=12u8 {
        let tr = t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                10.0 + step as f32,
                10 + step as u32,
                0,
                DamageSpec {
                    tyres_dmg: [step, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg,
        );
        assert!(tr.auto_strategy.is_none());
    }
    // Sudden FL wing jump +15% triggers.
    let tr_wing = t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            30.0,
            30,
            0,
            DamageSpec {
                fl_wing: 15,
                tyres_dmg: [12, 0, 0, 0],
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_wing.auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ..
        })
    ));
    // Same damage again is deduplicated.
    assert!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                32.0,
                31,
                0,
                DamageSpec {
                    fl_wing: 15,
                    tyres_dmg: [12, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );
    // Further jump +15% (to 30%) within 15s cooldown is suppressed AND baseline stays at 15%.
    assert!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                35.0,
                32,
                0,
                DamageSpec {
                    fl_wing: 30,
                    tyres_dmg: [12, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );
    // After 15s cooldown expires, same 30% fires because baseline was not advanced while suppressed!
    assert!(matches!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                46.0,
                33,
                0,
                DamageSpec {
                    fl_wing: 30,
                    tyres_dmg: [12, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ..
        })
    ));
    // Repair resets FL wing downward to 0, then new +12% after cooldown fires again.
    t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            50.0,
            34,
            0,
            DamageSpec::default(),
        ))
        .unwrap(),
        &cfg,
    );
    // FLBK event resets cooldowns and ERS accumulators.
    let mut flbk_details = [0u8; 8];
    flbk_details[0..4].copy_from_slice(&30u32.to_le_bytes());
    flbk_details[4..8].copy_from_slice(&49.0f32.to_le_bytes());
    t_d.ingest(
        decode_packet(&build_event_packet(
            2025,
            804,
            51.0,
            35,
            b"FLBK",
            &flbk_details,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                52.0,
                36,
                0,
                DamageSpec {
                    fl_wing: 12,
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ..
        })
    ));
    // Puncture (== 100%) triggers even if previous was 95% (< 10% jump) once 15s cooldown elapsed.
    t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            70.0,
            40,
            0,
            DamageSpec {
                fl_wing: 12,
                tyres_dmg: [95, 0, 0, 0],
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    let tr_puncture = t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            90.0,
            41,
            0,
            DamageSpec {
                fl_wing: 12,
                tyres_dmg: [100, 0, 0, 0],
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_puncture.auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ref detail,
            ..
        }) if detail.contains("puncture")
    ));
    // DRS fault triggers after cooldown while Active.
    let tr_drs = t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            110.0,
            42,
            0,
            DamageSpec {
                fl_wing: 12,
                tyres_dmg: [100, 0, 0, 0],
                drs_fault: true,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_drs.auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ref detail,
            ..
        }) if detail.contains("DRS fault")
    ));
    // Finished (3) / DNF (4) suppress non-terminal faults (ERS fault) but allow terminal engine_blown.
    t_d.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, 804, 130.0, 45, 0, 3, 100.0, 90_000, 1, 4, // DNF
        ))
        .unwrap(),
        &cfg,
    );
    assert!(
        t_d.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                804,
                140.0,
                46,
                0,
                DamageSpec {
                    fl_wing: 12,
                    tyres_dmg: [100, 0, 0, 0],
                    drs_fault: true,
                    ers_fault: true,
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );
    let tr_blown = t_d.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            804,
            141.0,
            47,
            0,
            DamageSpec {
                fl_wing: 12,
                tyres_dmg: [100, 0, 0, 0],
                drs_fault: true,
                ers_fault: true,
                blown: true,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_blown.auto_strategy,
        Some(AutoStrategyTrigger::CarDamage { terminal: true, .. })
    ));

    // 6. Server-side MFD block when auto_strategy_allow_mfd_actions == false (and allowed when true).
    let tmp_dir = temp_dir("auto_strat_mfd");
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("data"),
        tmp_dir.join("cache"),
        AddonConfig {
            engineer_mode: EngineerMode::McpOnly,
            tts_provider: TtsProvider::TextOnly,
            auto_strategy_allow_mfd_actions: false,
            ..Default::default()
        },
    )));
    let req = {
        let mut g = state.lock().unwrap();
        g.radio_hub.create_request(
            "auto_strategy:safety_car",
            "SC deployed".to_string(),
            "Silverstone".to_string(),
            5,
            f1_ai_engineer::radio_hub::RadioRequestStatus::PendingMcp,
        )
    };
    let (out_blocked, cmd_id_blocked) = submit_external_radio_reply(
        &state,
        Some(&req.id),
        "mcp",
        "建议趁安全车进站换中性胎".to_string(),
        None,
        None,
        Some(PitStrategyPatch {
            target_tyre_compound: Some("Medium".to_string()),
            box_this_lap: Some(true),
            ..Default::default()
        }),
        vec!["Box".to_string()],
    )
    .unwrap();
    assert!(out_blocked.live_actions.is_empty());
    assert!(out_blocked.run_game_command.is_empty());
    {
        let g = state.lock().unwrap();
        let cmd = g
            .command_bridge
            .commands
            .iter()
            .find(|c| Some(c.command_id.as_str()) == cmd_id_blocked.as_deref())
            .expect("staged manual command");
        assert_eq!(cmd.apply_mode, "manual");
    }

    // execute_mfd_strategy_command blocked while active_agy_request_source is auto_strategy:*
    state.lock().unwrap().radio_hub.active_agy_request_source =
        Some("auto_strategy:red_flag".to_string());
    assert!(
        execute_mfd_strategy_command(
            &state,
            "mcp",
            "box".to_string(),
            Some(PitStrategyPatch {
                box_this_lap: Some(true),
                ..Default::default()
            }),
            vec![],
            None,
        )
        .is_err()
    );
    // Flip flag ON -> allowed!
    state.lock().unwrap().config.auto_strategy_allow_mfd_actions = true;
    let (_, out_allowed) = execute_mfd_strategy_command(
        &state,
        "mcp",
        "box".to_string(),
        Some(PitStrategyPatch {
            box_this_lap: Some(true),
            ..Default::default()
        }),
        vec![],
        None,
    )
    .unwrap();
    assert!(!out_allowed.live_actions.is_empty());
    state.lock().unwrap().radio_hub.active_agy_request_source = None;

    // 7. End-to-end mock agy CLI auto-wake from submit_auto_strategy_briefing.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script_path = tmp_dir.join("mock_agy_auto.sh");
        let script = r#"#!/usr/bin/env sh
printf '{"event":"init","conversation_id":"conv-auto-1"}\n'
while IFS= read -r line; do
  printf '{"event":"result","result":{"conversation_id":"conv-auto-1","status":"SUCCESS","response":"红旗可免费换胎并修前翼。"}}\n'
done
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let auto_state = Arc::new(Mutex::new(AppState::new(
            tmp_dir.join("data2"),
            tmp_dir.join("cache2"),
            AddonConfig {
                engineer_mode: EngineerMode::AntigravityCli,
                agy_cli_path: script_path.display().to_string(),
                tts_provider: TtsProvider::TextOnly,
                ..Default::default()
            },
        )));
        let rec = f1_ai_engineer::radio_service::submit_auto_strategy_briefing(
            &auto_state,
            AutoStrategyTrigger::RedFlag {
                lap: 8,
                total_laps: 20,
            },
        );
        assert_eq!(rec.source, "auto_strategy:red_flag");
        for _ in 0..50 {
            if auto_state
                .lock()
                .unwrap()
                .radio_hub
                .agy_status
                .turns_completed
                >= 1
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        let mut g = auto_state.lock().unwrap();
        assert_eq!(g.radio_hub.agy_status.turns_completed, 1);
        let msg = g.radio_hub.pop_outbound().expect("auto briefing reply");
        assert!(msg.text.contains("免费换胎"));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn p0_p1_fixes_regression_suite() {
    use f1_ai_engineer::command_bridge::validate_command;
    use f1_ai_engineer::config::TtsProvider;
    use f1_ai_engineer::http_server::HttpMcpServer;
    use f1_ai_engineer::mcp::handle_mcp_request;
    use f1_ai_engineer::radio_hub::{LiveGameActions, RadioHub, RadioRequestStatus};
    use f1_ai_engineer::radio_service::execute_mfd_strategy_command;
    use f1_ai_engineer::state::AppState;
    use std::sync::{Arc, Mutex};

    // 1. FIFO audio_clips eviction (18 clips -> oldest 2 evicted, newest 16 retained).
    let mut hub = RadioHub::new();
    let wav = vec![1u8; 64];
    for i in 1..=18u32 {
        hub.mark_replied(
            Some(&format!("clip-{i:02}")),
            "test",
            format!("msg {i}"),
            None,
            None,
            0,
            Some(wav.clone()),
            LiveGameActions::default(),
        );
    }
    assert_eq!(hub.audio_clips.len(), 16);
    assert!(hub.get_clip("clip-01").is_none());
    assert!(hub.get_clip("clip-02").is_none());
    for i in 3..=18u32 {
        assert!(hub.get_clip(&format!("clip-{i:02}")).is_some());
    }

    // 2. execute_mfd_strategy_command(radio_reply=Some(...)) leaves unrelated PendingMcp untouched.
    let tmp_dir = temp_dir("p0_p1_reg");
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("data"),
        tmp_dir.join("cache"),
        AddonConfig {
            tts_provider: TtsProvider::TextOnly,
            ..Default::default()
        },
    )));
    let pending_req = {
        let mut g = state.lock().unwrap();
        g.radio_hub.create_request(
            "voice",
            "How are my tyres?".to_string(),
            "Silverstone".to_string(),
            4,
            RadioRequestStatus::PendingMcp,
        )
    };
    let (_, standalone_out) = execute_mfd_strategy_command(
        &state,
        "mcp:execute_mfd_command",
        "Set brake bias".to_string(),
        Some(PitStrategyPatch {
            brake_bias_pct: Some(58),
            ..Default::default()
        }),
        vec![],
        Some("Brake bias set to 58%.".to_string()),
    )
    .unwrap();
    assert!(standalone_out.id.starts_with("msg-"));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .radio_hub
            .requests
            .iter()
            .find(|r| r.id == pending_req.id)
            .unwrap()
            .status,
        RadioRequestStatus::PendingMcp
    );

    // 3. RivalGapEntry laps_delta, result_status, and total_active_cars excluding DNF/retired cars.
    let mut lap_buf = vec![0u8; HEADER_SIZE + 22 * 57 + 2];
    write_header(&mut lap_buf, 2025, PACKET_ID_LAP_DATA, 901, 200.0, 50, 0);
    let write_car = |buf: &mut [u8], idx: usize, pos: u8, lap: u8, status: u8, leader_ms: u16| {
        let base = HEADER_SIZE + idx * 57;
        buf[base + 17..base + 19].copy_from_slice(&leader_ms.to_le_bytes());
        buf[base + 32] = pos;
        buf[base + 33] = lap;
        buf[base + 44] = 1;
        buf[base + 45] = status;
    };
    write_car(&mut lap_buf, 0, 2, 10, 2, 5_000); // player P2 Lap 10 Active
    write_car(&mut lap_buf, 1, 1, 11, 2, 0); // P1 Lap 11 Active (+1L)
    write_car(&mut lap_buf, 2, 3, 9, 4, 40_000); // P3 Lap 9 DNF (-1L)
    write_car(&mut lap_buf, 3, 4, 9, 7, 50_000); // P4 Lap 9 Retired
    let mut tracker = TelemetryTracker::new();
    tracker.ingest(
        f1_ai_engineer::protocol::decode_packet_with_options(&lap_buf, true).unwrap(),
        &AddonConfig::default(),
    );
    let rp = tracker.build_race_position().expect("race_position");
    assert_eq!(rp.total_active_cars, 2); // player + P1 (excludes DNF & Retired)
    assert_eq!(rp.cars_ahead[0].laps_delta, 1);
    assert_eq!(rp.cars_ahead[0].result_status, "Active");
    assert_eq!(rp.cars_behind[0].laps_delta, -1);
    assert_eq!(rp.cars_behind[0].result_status, "DNF");
    assert_eq!(rp.cars_behind[1].result_status, "Retired");

    // 4. AgyCliBridge::with_timeout kills hung process and recovers on next turn.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let hang_flag = tmp_dir.join("hang.flag");
        std::fs::write(&hang_flag, "1").unwrap();
        let script_path = tmp_dir.join("mock_agy_timeout.sh");
        let script = format!(
            r#"#!/usr/bin/env sh
printf '{{"event":"init","conversation_id":"conv-timeout"}}\n'
while IFS= read -r line; do
  if [ -f "{flag}" ]; then
    sleep 5
  fi
  printf '{{"event":"result","result":{{"conversation_id":"conv-timeout","status":"SUCCESS","response":"recovered ok"}}}}\n'
done
"#,
            flag = hang_flag.display()
        );
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let t_state = Arc::new(Mutex::new(AppState::new(
            tmp_dir.join("tdata"),
            tmp_dir.join("tcache"),
            AddonConfig {
                engineer_mode: f1_ai_engineer::config::EngineerMode::AntigravityCli,
                agy_cli_path: script_path.display().to_string(),
                tts_provider: TtsProvider::TextOnly,
                ..Default::default()
            },
        )));
        t_state.lock().unwrap().agy_bridge =
            f1_ai_engineer::agy_cli::AgyCliBridge::with_timeout(Duration::from_millis(250));

        let req1 = f1_ai_engineer::radio_service::submit_radio_question(
            &t_state,
            "voice",
            "hang please".to_string(),
        );
        for _ in 0..60 {
            let st = t_state
                .lock()
                .unwrap()
                .radio_hub
                .requests
                .iter()
                .find(|r| r.id == req1.id)
                .unwrap()
                .status
                .clone();
            if st == RadioRequestStatus::Error {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(
            t_state
                .lock()
                .unwrap()
                .radio_hub
                .requests
                .iter()
                .find(|r| r.id == req1.id)
                .unwrap()
                .status,
            RadioRequestStatus::Error
        );

        let _ = std::fs::remove_file(&hang_flag);
        let req2 = f1_ai_engineer::radio_service::submit_radio_question(
            &t_state,
            "voice",
            "recover now".to_string(),
        );
        for _ in 0..60 {
            if t_state.lock().unwrap().radio_hub.agy_status.turns_completed >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        let g = t_state.lock().unwrap();
        assert_eq!(g.radio_hub.agy_status.turns_completed, 1);
        assert_eq!(
            g.radio_hub
                .requests
                .iter()
                .find(|r| r.id == req2.id)
                .unwrap()
                .status,
            RadioRequestStatus::Replied
        );
    }

    // 5. HttpMcpServer accepts Transfer-Encoding: chunked on POST /mcp.
    let port = free_tcp_port();
    let http_state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("hdata"),
        tmp_dir.join("hcache"),
        AddonConfig {
            mcp_http_enabled: true,
            mcp_http_port: port,
            ..Default::default()
        },
    )));
    let srv = HttpMcpServer::start(Arc::clone(&http_state));
    for _ in 0..40 {
        if http_state.lock().unwrap().mcp_bound_port == Some(port) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let payload = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
    let mid = payload.len() / 2;
    let chunked_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        mid,
        &payload[..mid],
        payload.len() - mid,
        &payload[mid..],
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(chunked_req.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut resp_text = String::new();
    stream.read_to_string(&mut resp_text).unwrap();
    srv.shutdown();
    assert!(resp_text.contains("200 OK"), "unexpected HTTP: {resp_text}");
    assert!(
        resp_text.contains("\"id\":7"),
        "missing RPC id: {resp_text}"
    );

    // 6. MCP rejects out-of-range u8 arguments with -32602.
    let err_lap = handle_mcp_request(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "get_hotlap_csv", "arguments": { "lap_number": 256 } }
        }),
        &state,
    )
    .unwrap();
    assert_eq!(err_lap["error"]["code"], -32602);
    let err_bb = handle_mcp_request(
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "execute_mfd_command", "arguments": { "brake_bias_pct": 300 } }
        }),
        &state,
    )
    .unwrap();
    assert_eq!(err_bb["error"]["code"], -32602);

    // 7. validate_command rejects invalid target_tyre_compound and accepts wing aliases.
    let bad_comp = AiCommandRequest {
        schema_version: 1,
        command_id: None,
        source: "test".to_string(),
        created_at_utc: None,
        apply_mode: "pit_stop_only".to_string(),
        reason: "bad".to_string(),
        car_setup_patch: None,
        pit_strategy_patch: Some(PitStrategyPatch {
            target_tyre_compound: Some("Hyperspace".to_string()),
            ..Default::default()
        }),
    };
    assert!(!validate_command(&bad_comp).is_empty());
    for alias in ["more", "less", "balanced", "default", "+", "-"] {
        let ok_wing = AiCommandRequest {
            schema_version: 1,
            command_id: None,
            source: "test".to_string(),
            created_at_utc: None,
            apply_mode: "pit_stop_only".to_string(),
            reason: "alias".to_string(),
            car_setup_patch: None,
            pit_strategy_patch: Some(PitStrategyPatch {
                next_front_wing_action: Some(alias.to_string()),
                ..Default::default()
            }),
        };
        assert!(
            validate_command(&ok_wing).is_empty(),
            "wing alias '{alias}' should be valid"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[derive(Clone, Copy)]
struct TyreSetSpec {
    slot: usize,
    actual: u8,
    visual: u8,
    wear: u8,
    available: bool,
    recommended_session: u8,
    life_span: u8,
    usable_life: u8,
    lap_delta_ms: i16,
    fitted: bool,
}

fn build_tyre_sets_packet(
    format: u16,
    session_uid: u64,
    frame_id: u32,
    player_idx: u8,
    car_idx: u8,
    fitted_index: u8,
    specs: &[TyreSetSpec],
) -> Vec<u8> {
    let mut buf = vec![0u8; 231];
    write_header(
        &mut buf,
        format,
        PACKET_ID_TYRE_SETS,
        session_uid,
        12.0,
        frame_id,
        player_idx,
    );
    buf[HEADER_SIZE] = car_idx;
    for s in specs {
        let base = HEADER_SIZE + 1 + s.slot * 10;
        buf[base] = s.actual;
        buf[base + 1] = s.visual;
        buf[base + 2] = s.wear;
        buf[base + 3] = if s.available { 1 } else { 0 };
        buf[base + 4] = s.recommended_session;
        buf[base + 5] = s.life_span;
        buf[base + 6] = s.usable_life;
        buf[base + 7..base + 9].copy_from_slice(&s.lap_delta_ms.to_le_bytes());
        buf[base + 9] = if s.fitted { 1 } else { 0 };
    }
    buf[230] = fitted_index;
    buf
}

fn raw_ts26_for(
    uid: u64,
    frame_id: u32,
    player_idx: u8,
    fitted_idx: u8,
    specs: &[TyreSetSpec],
) -> Vec<u8> {
    build_tyre_sets_packet(
        2026, uid, frame_id, player_idx, player_idx, fitted_idx, specs,
    )
}

#[test]
fn decodes_live_tyres_hot_psi_and_tyre_sets_for_2025_and_2026() {
    use f1_ai_engineer::agy_cli::build_agy_radio_prompt;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use std::sync::{Arc, Mutex};

    let cfg = AddonConfig::default();

    // 1. PacketTyreSetsData decoding in both 2025 (car 3) and 2026 (car 23) + signed lap_delta_ms.
    let initial_sets = [
        TyreSetSpec {
            slot: 0,
            actual: 22, // C6
            visual: 16, // Soft
            wear: 18,
            available: true,
            recommended_session: 15, // Race
            life_span: 10,
            usable_life: 16,
            lap_delta_ms: 0,
            fitted: true,
        },
        TyreSetSpec {
            slot: 1,
            actual: 22, // C6
            visual: 16, // Soft
            wear: 0,
            available: true,
            recommended_session: 15,
            life_span: 16,
            usable_life: 16,
            lap_delta_ms: -420,
            fitted: false,
        },
        TyreSetSpec {
            slot: 2,
            actual: 22, // C6
            visual: 16, // Soft
            wear: 35,
            available: true,
            recommended_session: 7, // Qualifying 3
            life_span: 7,
            usable_life: 16,
            lap_delta_ms: 315,
            fitted: false,
        },
        TyreSetSpec {
            slot: 5,
            actual: 17, // C4
            visual: 17, // Medium
            wear: 0,
            available: true,
            recommended_session: 15,
            life_span: 24,
            usable_life: 24,
            lap_delta_ms: 190,
            fitted: false,
        },
        TyreSetSpec {
            slot: 13,
            actual: 7, // Inter
            visual: 7, // Inter
            wear: 0,
            available: true,
            recommended_session: 15,
            life_span: 30,
            usable_life: 30,
            lap_delta_ms: 4800,
            fitted: false,
        },
        TyreSetSpec {
            slot: 14,
            actual: 18, // C3
            visual: 18, // Hard
            wear: 100,
            available: false, // Spent/unavailable set should not count as spare
            recommended_session: 15,
            life_span: 0,
            usable_life: 34,
            lap_delta_ms: 1200,
            fitted: false,
        },
    ];

    let raw_ts25 = build_tyre_sets_packet(2025, 500, 1, 3, 3, 0, &initial_sets);
    match decode_packet(&raw_ts25).unwrap() {
        DecodedPacket::TyreSets(h, ts) => {
            assert_eq!(h.packet_format, 2025);
            assert_eq!(ts.car_index, 3);
            assert_eq!(ts.fitted_index, 0);
            assert_eq!(ts.sets[1].lap_delta_time_ms, -420);
            assert_eq!(ts.sets[2].lap_delta_time_ms, 315);
            assert!(ts.sets[0].fitted);
        }
        other => panic!("unexpected 2025 tyre sets: {other:?}"),
    }

    // 2026 car_idx = 23 must parse cleanly (whereas 2025 rejects car_idx = 23).
    assert!(decode_packet(&build_tyre_sets_packet(2025, 500, 1, 0, 23, 0, &[])).is_none());
    let raw_ts26 = build_tyre_sets_packet(2026, 501, 1, 23, 23, 0, &initial_sets);
    match decode_packet(&raw_ts26).unwrap() {
        DecodedPacket::TyreSets(h, ts) => {
            assert_eq!(h.packet_format, 2026);
            assert_eq!(ts.car_index, 23);
            assert_eq!(ts.sets[0].actual_tyre_compound, 22);
            assert_eq!(ts.sets[1].lap_delta_time_ms, -420);
        }
        other => panic!("unexpected 2026 tyre sets: {other:?}"),
    }

    // 2. Tracker live_tyres on Lap 1 (0 completed laps), player filtering, and structural change gating.
    let mut tracker = TelemetryTracker::new();
    let uid = 9001u64;
    let player_idx = 23u8;

    tracker.ingest(
        decode_packet(&build_session_packet(2026, uid, 7, 20)).unwrap(),
        &cfg,
    );
    // C6 actual (22), age 3
    let mut st_buf = build_status_packet(2026, uid, player_idx, 22, 3, 45.0, 20.0, 3_000_000.0);
    let st_base = HEADER_SIZE + (player_idx as usize) * 59;
    st_buf[st_base + 26] = 16; // Soft visual
    tracker.ingest(decode_packet(&st_buf).unwrap(), &cfg);
    tracker.ingest(
        decode_packet(&build_damage_packet(
            2026,
            uid,
            player_idx,
            [14.25, 13.75, 22.5, 19.125],
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_telemetry_packet_with_psi(
            2026,
            uid,
            10.0,
            100,
            player_idx,
            290,
            [96, 95, 104, 101],
            [21.8, 21.9, 23.6, 23.7],
        ))
        .unwrap(),
        &cfg,
    );
    tracker.ingest(
        decode_packet(&build_lap_packet(
            2026, uid, 10.0, 100, player_idx, 1, 200.0, 5000, 0, 0, 0, false, 0,
        ))
        .unwrap(),
        &cfg,
    );

    // Non-player TyreSets packet must be ignored.
    let trig_other = tracker.ingest(
        decode_packet(&build_tyre_sets_packet(
            2026,
            uid,
            101,
            player_idx,
            5,
            0,
            &initial_sets,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(!trig_other.export_summary);
    assert!(tracker.latest_tyre_sets.is_none());

    // First player TyreSets packet exports summary.
    let trig_first = tracker.ingest(
        decode_packet(&raw_ts26_for(uid, 102, player_idx, 0, &initial_sets)).unwrap(),
        &cfg,
    );
    assert!(trig_first.export_summary);
    assert!(tracker.latest_tyre_sets.is_some());

    // Wear-only refresh updates memory without triggering summary export.
    let mut worn_sets = initial_sets;
    worn_sets[0].wear = 21;
    worn_sets[0].life_span = 9;
    let trig_wear = tracker.ingest(
        decode_packet(&raw_ts26_for(uid, 103, player_idx, 0, &worn_sets)).unwrap(),
        &cfg,
    );
    assert!(!trig_wear.export_summary);
    assert_eq!(tracker.latest_tyre_sets.unwrap().sets[0].wear_pct, 21);

    // Changing fitted set triggers summary export.
    worn_sets[0].fitted = false;
    worn_sets[1].fitted = true;
    let trig_swap = tracker.ingest(
        decode_packet(&raw_ts26_for(uid, 104, player_idx, 1, &worn_sets)).unwrap(),
        &cfg,
    );
    assert!(trig_swap.export_summary);

    // Build summary on Lap 1 with 0 completed laps.
    let summary = tracker.build_summary(&cfg, None);
    assert_eq!(summary.total_completed_laps, 0);

    let lt = summary
        .live_tyres
        .as_ref()
        .expect("live_tyres must exist on Lap 1");
    assert_eq!(lt.actual_compound.as_deref(), Some("C6"));
    assert_eq!(lt.visual_compound.as_deref(), Some("Soft"));
    assert_eq!(lt.age_laps, Some(3));
    let wear = lt.wear_pct.unwrap();
    assert!((wear.fl - 22.5).abs() < 1e-2);
    assert!((wear.fr - 19.13).abs() < 1e-2);
    assert_eq!(lt.surface_temp_c.unwrap().fl, 96);
    assert_eq!(lt.inner_temp_c.unwrap().fl, 104);
    let psi = lt.pressure_psi.unwrap();
    assert!((psi.rl - 21.8).abs() < 1e-2);
    assert!((psi.rr - 21.9).abs() < 1e-2);
    assert!((psi.fl - 23.6).abs() < 1e-2);
    assert!((psi.fr - 23.7).abs() < 1e-2);

    let ts = summary.tyre_sets.as_ref().expect("tyre_sets must exist");
    assert_eq!(ts.fitted_index, 1);
    assert_eq!(ts.sets.len(), 6, "empty slots should be filtered out");
    assert_eq!(ts.available_summary.len(), 3, "Soft/Medium/Inter expected");

    let soft = &ts.available_summary[0];
    assert_eq!(soft.visual_compound, "Soft");
    assert_eq!(soft.actual_compound, "C6");
    assert_eq!(soft.available_total, 3);
    assert_eq!(soft.available_unfitted, 2);
    assert_eq!(soft.fresh_unfitted, 0);
    assert_eq!(soft.used_unfitted, 2);
    assert_eq!(soft.fitted_count, 1);
    assert_eq!(soft.best_unfitted_wear_pct, Some(21));
    assert_eq!(soft.max_unfitted_life_span_laps, Some(9));

    let med = &ts.available_summary[1];
    assert_eq!(med.visual_compound, "Medium");
    assert_eq!(med.fresh_unfitted, 1);
    assert_eq!(med.used_unfitted, 0);

    let inter = &ts.available_summary[2];
    assert_eq!(inter.visual_compound, "Inter");
    assert_eq!(inter.fresh_unfitted, 1);

    // 3. Verify agy prompt includes live tyres + spare sets and Swofty UI renders cleanly.
    let prompt = build_agy_radio_prompt(&cfg, "req-1", "voice", "tyre status?", &summary, false);
    assert!(prompt.contains("Tyres: Soft(C6) age 3L"));
    assert!(prompt.contains("hot PSI 23.6/23.7/21.8/21.9"));
    assert!(
        prompt.contains("Spare Sets: Soft(C6) 2(0new), Medium(C4) 1(1new), Inter(Inter) 1(1new)")
    );

    let tmp_dir = temp_dir("ui_tyre_sets");
    let app_state = AppState::new(tmp_dir.clone(), tmp_dir.clone(), cfg.clone());
    let shared = Arc::new(Mutex::new(app_state));
    shared.lock().unwrap().tracker = tracker;
    let mut ui = UiController::default();
    let view = ui.build_view(&shared).unwrap();
    let view_str = serde_json::to_string(&view).unwrap();
    assert!(view_str.contains("Live Tyre Wear, Temps & Hot Pressure"));
    assert!(view_str.contains("23.6 PSI"));
    assert!(view_str.contains("Available Tyre Sets (PacketTyreSetsData)"));

    // 4. Verify hotlap.csv ends with hot tyre pressure columns and values.
    let mut t_guard = shared.lock().unwrap();
    t_guard.tracker.ingest(
        decode_packet(&build_lap_packet(
            2026, uid, 100.0, 200, player_idx, 2, 10.0, 100, 90_000, 0, 0, false, 0,
        ))
        .unwrap(),
        &cfg,
    );
    let csv = t_guard
        .tracker
        .render_hotlap_csv(cfg.hotlap_selection)
        .expect("completed lap CSV should render");
    let mut lines = csv.lines();
    let header = lines.next().unwrap();
    assert!(
        header.ends_with("tyre_psi_rl,tyre_psi_rr,tyre_psi_fl,tyre_psi_fr"),
        "unexpected CSV header: {header}"
    );
    let row = lines.next().unwrap();
    assert!(
        row.ends_with("21.80,21.90,23.60,23.70"),
        "unexpected CSV PSI row: {row}"
    );

    // 5. Session UID switch clears latest_tyre_sets.
    t_guard.tracker.ingest(
        decode_packet(&build_session_packet(2026, uid + 1, 7, 20)).unwrap(),
        &cfg,
    );
    assert!(t_guard.tracker.latest_tyre_sets.is_none());

    drop(t_guard);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn damage_debounce_merges_multi_impact_and_custom_engineer_style_and_rate() {
    use f1_ai_engineer::agy_cli::build_agy_radio_prompt;
    use f1_ai_engineer::config::{EngineerMode, EngineerStyle, TtsProvider};
    use f1_ai_engineer::mcp::handle_mcp_request;
    use f1_ai_engineer::radio_hub::{RadioHub, sanitize_for_radio, sanitize_for_tts};
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use f1_ai_engineer::tracker::AutoStrategyTrigger;
    use std::sync::{Arc, Mutex};

    // 1. Default config & backward-compatible legacy JSON deserialization.
    let legacy: AddonConfig = serde_json::from_str(r#"{"udp_port":20777}"#).unwrap();
    assert_eq!(legacy.engineer_style, EngineerStyle::Terse);
    assert_eq!(legacy.engineer_custom_style_prompt, "");
    assert_eq!(legacy.tts_rate, 1);
    assert_eq!(legacy.auto_strategy_damage_debounce_s, 5);

    // 2. 5s sliding-window damage debounce with timer reset & final summary.
    let mut cfg = AddonConfig {
        auto_strategy_enabled: true,
        auto_strategy_on_damage: true,
        auto_strategy_on_safety_car: true,
        auto_strategy_damage_threshold_pct: 10,
        auto_strategy_damage_debounce_s: 5,
        ..AddonConfig::default()
    };
    let uid = 9501u64;
    let mut t = TelemetryTracker::new();
    t.ingest(
        decode_packet(&build_session_packet_ext(
            2025, uid, 0.5, 1, 15, 25, 0, false, 0, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    t.ingest(
        decode_packet(&build_lap_packet_ext(
            2025, uid, 1.0, 1, 0, 3, 150.0, 20_000, 1, 2,
        ))
        .unwrap(),
        &cfg,
    );
    // Cold-start clean baseline.
    assert!(
        t.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                uid,
                2.0,
                2,
                0,
                DamageSpec::default()
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // Hit 1 at t=10.0s: FL wing 15% -> queued, does NOT fire immediately.
    assert!(
        t.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                uid,
                10.0,
                10,
                0,
                DamageSpec {
                    fl_wing: 15,
                    tyres_dmg: [12, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // 10Hz repeated static packets (t=10.1..=12.5s) must NOT reset timer or fire.
    for step in 1..=25u32 {
        let tr = t.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                uid,
                10.0 + step as f32 * 0.1,
                10 + step,
                0,
                DamageSpec {
                    fl_wing: 15,
                    tyres_dmg: [12, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg,
        );
        assert!(tr.auto_strategy.is_none());
    }

    // Hit 2 at t=13.0s: Rear wing +25% + RL puncture 100% -> resets timer to t=18.0s.
    assert!(
        t.ingest(
            decode_packet(&build_full_damage_packet(
                2025,
                uid,
                13.0,
                40,
                0,
                DamageSpec {
                    fl_wing: 15,
                    rear_wing: 25,
                    tyres_dmg: [100, 0, 0, 0],
                    ..Default::default()
                },
            ))
            .unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // At t=16.0s (6s after Hit 1, only 3s after Hit 2): still MUST NOT fire.
    assert!(
        t.ingest(
            decode_packet(&build_motion_packet(2025, uid, 16.0, 50, 0, 1.0, 0.5)).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // At t=18.0s (5s after Hit 2): flushes ONCE via Motion packet with full merged detail & final damage.
    let tr_flush = t.ingest(
        decode_packet(&build_motion_packet(2025, uid, 18.0, 60, 0, 0.8, 0.2)).unwrap(),
        &cfg,
    );
    match tr_flush.auto_strategy {
        Some(AutoStrategyTrigger::CarDamage {
            ref detail,
            terminal,
            ..
        }) => {
            assert!(!terminal);
            assert!(detail.contains("FL wing 15% (+15%)"), "detail={detail}");
            assert!(detail.contains("Rear wing 25% (+25%)"), "detail={detail}");
            assert!(
                detail.contains("RL tyre puncture (100%)"),
                "detail={detail}"
            );
        }
        other => panic!("expected merged CarDamage at t=18.0s, got {other:?}"),
    }
    let summary_after = t.build_summary(&cfg, None);
    let cd = summary_after.car_damage.as_ref().unwrap();
    assert_eq!(cd.aero.front_left_wing_pct, 15);
    assert_eq!(cd.aero.rear_wing_pct, 25);
    assert_eq!(cd.tyres_damage_pct.rl, 100);

    // No duplicate trigger on subsequent packets.
    assert!(
        t.ingest(
            decode_packet(&build_motion_packet(2025, uid, 19.0, 61, 0, 0.8, 0.2)).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // 3. Edge case: Flashback cancels pending damage & restores pre-burst baseline.
    t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            40.0,
            100,
            0,
            DamageSpec {
                fl_wing: 30,
                rear_wing: 25,
                tyres_dmg: [100, 0, 0, 0],
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    let mut flbk = [0u8; 8];
    flbk[0..4].copy_from_slice(&90u32.to_le_bytes());
    flbk[4..8].copy_from_slice(&38.0f32.to_le_bytes());
    t.ingest(
        decode_packet(&build_event_packet(2025, uid, 41.0, 101, b"FLBK", &flbk)).unwrap(),
        &cfg,
    );
    assert!(
        t.ingest(
            decode_packet(&build_motion_packet(2025, uid, 48.0, 102, 0, 0.0, 0.0)).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // 4. Edge case: Pit repair rollback cancels pending damage.
    t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            50.0,
            110,
            0,
            DamageSpec {
                fl_wing: 30,
                rear_wing: 25,
                tyres_dmg: [100, 0, 0, 0],
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            51.0,
            111,
            0,
            DamageSpec::default(),
        ))
        .unwrap(),
        &cfg,
    );
    assert!(
        t.ingest(
            decode_packet(&build_motion_packet(2025, uid, 58.0, 112, 0, 0.0, 0.0)).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // 5. Edge case: Safety Car absorbs pending damage (no second damage briefing at +5s).
    t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            60.0,
            120,
            0,
            DamageSpec {
                fr_wing: 20,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    let tr_sc = t.ingest(
        decode_packet(&build_session_packet_ext(
            2025, uid, 61.0, 121, 15, 25, 1, false, 1, 0, 0,
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_sc.auto_strategy,
        Some(AutoStrategyTrigger::SafetyCar { is_vsc: false, .. })
    ));
    assert!(
        t.ingest(
            decode_packet(&build_motion_packet(2025, uid, 70.0, 125, 0, 0.0, 0.0)).unwrap(),
            &cfg
        )
        .auto_strategy
        .is_none()
    );

    // 6. Edge case: Terminal engine_blown fires IMMEDIATELY merging pending burst.
    t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            90.0,
            130,
            0,
            DamageSpec {
                fr_wing: 20,
                sidepod: 18,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    let tr_term = t.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid,
            91.0,
            131,
            0,
            DamageSpec {
                fr_wing: 20,
                sidepod: 18,
                blown: true,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    match tr_term.auto_strategy {
        Some(AutoStrategyTrigger::CarDamage {
            terminal: true,
            ref detail,
            ..
        }) => {
            assert!(detail.contains("Sidepod 18%"), "detail={detail}");
            assert!(detail.contains("Engine blown"), "detail={detail}");
        }
        other => panic!("expected immediate terminal CarDamage, got {other:?}"),
    }

    // 7. Edge case: Anti-starvation cap (3 * 5s = 15s) flushes continuous impacts.
    let mut t_cap = TelemetryTracker::new();
    t_cap.ingest(
        decode_packet(&build_session_packet_ext(
            2025,
            uid + 1,
            0.5,
            1,
            15,
            25,
            0,
            false,
            0,
            0,
            0,
        ))
        .unwrap(),
        &cfg,
    );
    t_cap.ingest(
        decode_packet(&build_lap_packet_ext(
            2025,
            uid + 1,
            1.0,
            1,
            0,
            3,
            150.0,
            20_000,
            1,
            2,
        ))
        .unwrap(),
        &cfg,
    );
    t_cap.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid + 1,
            2.0,
            2,
            0,
            DamageSpec::default(),
        ))
        .unwrap(),
        &cfg,
    );
    assert!(
        t_cap
            .ingest(
                decode_packet(&build_full_damage_packet(
                    2025,
                    uid + 1,
                    10.0,
                    10,
                    0,
                    DamageSpec {
                        fl_wing: 12,
                        ..Default::default()
                    },
                ))
                .unwrap(),
                &cfg
            )
            .auto_strategy
            .is_none()
    );
    for (idx, ts) in [14.0f32, 18.0, 22.0].iter().enumerate() {
        let dmg = DamageSpec {
            fl_wing: 12 + (idx as u8 + 1) * 12,
            ..Default::default()
        };
        assert!(
            t_cap
                .ingest(
                    decode_packet(&build_full_damage_packet(
                        2025,
                        uid + 1,
                        *ts,
                        11 + idx as u32,
                        0,
                        dmg
                    ))
                    .unwrap(),
                    &cfg
                )
                .auto_strategy
                .is_none()
        );
    }
    let tr_cap = t_cap.ingest(
        decode_packet(&build_full_damage_packet(
            2025,
            uid + 1,
            25.0,
            20,
            0,
            DamageSpec {
                fl_wing: 60,
                ..Default::default()
            },
        ))
        .unwrap(),
        &cfg,
    );
    assert!(matches!(
        tr_cap.auto_strategy,
        Some(AutoStrategyTrigger::CarDamage {
            terminal: false,
            ref detail,
            ..
        }) if detail.contains("FL wing 60% (+60%)")
    ));

    // 8. Engineer styles, sanitize_for_tts vs 240B subtitle cap, MCP metadata, and Settings UI submit.
    cfg.engineer_style = EngineerStyle::Friendly;
    cfg.engineer_custom_style_prompt = "叫我车手老板".to_string();
    cfg.tts_rate = 2;
    let prompt_zh =
        build_agy_radio_prompt(&cfg, "r1", "voice", "现在什么情况", &summary_after, false);
    assert!(prompt_zh.contains("亲和"));
    assert!(prompt_zh.contains("叫我车手老板"));

    cfg.engineer_language = "en".to_string();
    cfg.engineer_style = EngineerStyle::Technical;
    let prompt_en = build_agy_radio_prompt(&cfg, "r2", "voice", "status?", &summary_after, false);
    assert!(prompt_en.contains("technical English"));
    assert!(prompt_en.contains("叫我车手老板"));

    cfg.engineer_style = EngineerStyle::Custom;
    cfg.engineer_custom_style_prompt = "Speak like Bono".to_string();
    assert!(cfg.engineer_style_instruction().contains("Speak like Bono"));

    // Long Chinese text (> 240 UTF-8 bytes) stays intact for TTS while subtitle truncates safely to <= 240B.
    let long_zh = "左前胎目前磨损达到百分之六十五，胎芯温度偏高到一百零八度，而且后车正在以每圈零点四秒的速度追近，建议你在本圈末尾准时进站换上全新的中性胎并保持冷静节奏，进站后注意限速八十公里，出站前两圈小心冷胎打滑。";
    assert!(long_zh.len() > 240);
    assert_eq!(sanitize_for_tts(long_zh, 260), long_zh);
    let sub = sanitize_for_radio(long_zh);
    assert!(sub.len() <= 240);

    let mut hub = RadioHub::new();
    let out_item = hub.enqueue_standalone_radio(
        "test",
        long_zh.to_string(),
        None,
        0,
        None,
        Default::default(),
    );
    assert!(out_item.text.len() <= 240);

    let tmp_dir = temp_dir("ui_style_debounce");
    let shared = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("data"),
        tmp_dir.join("cache"),
        AddonConfig {
            engineer_mode: EngineerMode::McpOnly,
            tts_provider: TtsProvider::TextOnly,
            engineer_style: EngineerStyle::Technical,
            engineer_custom_style_prompt: "Focus on tyre deltas".to_string(),
            tts_rate: 3,
            auto_strategy_damage_debounce_s: 7,
            ..AddonConfig::default()
        },
    )));
    let mcp_req = handle_mcp_request(
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "get_radio_requests", "arguments": {} }
        }),
        &shared,
    )
    .unwrap();
    let body_text = mcp_req["result"]["content"][0]["text"].as_str().unwrap();
    let body_json: Value = serde_json::from_str(body_text).unwrap();
    assert_eq!(body_json["engineer_style"], "technical");
    assert_eq!(
        body_json["engineer_custom_style_prompt"],
        "Focus on tyre deltas"
    );
    assert!(
        body_json["style_instruction"]
            .as_str()
            .unwrap()
            .contains("Focus on tyre deltas")
    );

    let mut ui = UiController::default();
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "ai_voice_settings_form",
                "values": {
                    "engineer_style": "friendly",
                    "engineer_custom_style_prompt": "Warm & calm",
                    "tts_rate": "2"
                }
            }
        }),
    )
    .unwrap();
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "auto_strategy_settings_form",
                "values": {
                    "auto_strategy_damage_debounce_s": 6
                }
            }
        }),
    )
    .unwrap();
    let saved = AddonConfig::load(&tmp_dir.join("data"));
    assert_eq!(saved.engineer_style, EngineerStyle::Friendly);
    assert_eq!(saved.engineer_custom_style_prompt, "Warm & calm");
    assert_eq!(saved.tts_rate, 2);
    assert_eq!(saved.auto_strategy_damage_debounce_s, 6);

    // 9. Verify every rendered UI tab only emits icons in Swofty Launcher's allowlist.
    const SWOFTY_ICONS: &[&str] = &[
        "activity",
        "arrow-right-left",
        "chevron-down",
        "chevron-up",
        "circle-alert",
        "circle-check",
        "copy",
        "eraser",
        "folder-open",
        "gamepad",
        "layers",
        "lock",
        "map",
        "package",
        "pencil",
        "play",
        "plus",
        "puzzle",
        "settings",
        "shield-check",
        "trash",
        "upload",
        "calendar",
        "car",
        "clock",
        "cloud-rain",
        "flag",
        "gauge",
        "history",
        "info",
        "refresh",
        "save",
        "search",
        "timer",
        "trending-down",
        "trending-up",
        "triangle-alert",
        "trophy",
        "undo",
        "user",
        "users",
        "wallet",
        "wrench",
        "zap",
    ];
    fn assert_valid_icons(val: &serde_json::Value, tab: &str) {
        match val {
            serde_json::Value::Object(map) => {
                if let Some(icon) = map.get("icon").and_then(|v| v.as_str()) {
                    assert!(
                        SWOFTY_ICONS.contains(&icon),
                        "tab '{tab}' emitted unsupported Swofty icon '{icon}'"
                    );
                }
                for child in map.values() {
                    assert_valid_icons(child, tab);
                }
            }
            serde_json::Value::Array(arr) => {
                for child in arr {
                    assert_valid_icons(child, tab);
                }
            }
            _ => {}
        }
    }
    for tab in ["live", "laps", "radio", "commands", "settings"] {
        ui.active_tab = tab.to_string();
        let view = ui.build_view(&shared).unwrap();
        assert_valid_icons(&view, tab);
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn conditional_settings_ui_cli_api_verification_and_local_tts_voices() {
    use f1_ai_engineer::agy_cli::parse_agy_models_output;
    use f1_ai_engineer::config::{CliProvider, EngineerMode, SttProvider, TtsProvider};
    use f1_ai_engineer::llm_client::verify_llm_api_and_list_models;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use f1_ai_engineer::voice_io::parse_local_tts_voices_output;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    // 1. Parse tabular `agy models` output (including ANSI codes) & JSON fallback.
    let parsed_cli_models = parse_agy_models_output(
        "\x1b[32mgemini-4-hydrogen-low\x1b[0m   Gemini Hydrogen (Low)\n\
         gemini-helium-low       Gemini Helium (Low)\n\
         gemini-4-neon-high      Gemini Neon (High)\n\
         gemini-4-hydrogen-low   Duplicate Ignored\n",
    );
    assert_eq!(parsed_cli_models.len(), 3);
    assert_eq!(parsed_cli_models[0].id, "gemini-4-hydrogen-low");
    assert_eq!(
        parsed_cli_models[0].label,
        "Gemini Hydrogen (Low) [gemini-4-hydrogen-low]"
    );
    let parsed_json_models = parse_agy_models_output(
        r#"[{"id":"gemini-4-carbon-low","displayName":"Gemini Carbon (Low)"}]"#,
    );
    assert_eq!(parsed_json_models.len(), 1);
    assert_eq!(parsed_json_models[0].id, "gemini-4-carbon-low");

    // 2. Parse SAPI + OneCore Windows local TTS voice output.
    let parsed_voices = parse_local_tts_voices_output(
        "sapi\tMicrosoft Huihui Desktop\tMicrosoft Huihui Desktop\tzh-CN\tFemale\n\
         onecore\tonecore:Microsoft Kangkang\tMicrosoft Kangkang\tzh-CN\tMale\n\
         sapi\tMicrosoft David Desktop\tMicrosoft David Desktop\ten-US\tMale\n",
    );
    assert_eq!(parsed_voices.len(), 3);
    assert_eq!(parsed_voices[1].id, "onecore:Microsoft Kangkang");
    assert!(parsed_voices[1].label.contains("Male"));
    assert!(parsed_voices[1].label.contains("OneCore"));

    // 3. Conditional Settings UI rendering per EngineerMode & STT/TTS providers.
    let tmp_dir = temp_dir("v043_conditional_ui");
    let shared = Arc::new(Mutex::new(AppState::new(
        tmp_dir.join("data"),
        tmp_dir.join("cache"),
        AddonConfig {
            engineer_mode: EngineerMode::AntigravityCli,
            stt_provider: SttProvider::WindowsNative,
            tts_provider: TtsProvider::WindowsSapi,
            ..AddonConfig::default()
        },
    )));
    let mut ui = UiController {
        active_tab: "settings".to_string(),
        ..UiController::default()
    };

    // CLI mode: shows CLI card & verify_cli_models, hides API card & Cloud STT/TTS fields.
    let cli_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
    assert!(cli_view.contains("cli_settings_form"));
    assert!(cli_view.contains("verify_cli_models"));
    assert!(cli_view.contains("tts_local_voice"));
    assert!(!cli_view.contains("api_settings_form"));
    assert!(!cli_view.contains("llm_api_key"));
    assert!(!cli_view.contains("stt_base_url"));
    assert!(!cli_view.contains("tts_base_url"));

    // DeepSeek API mode: shows API card & verify_llm_api, hides CLI card.
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "ai_mode_settings_form",
                "values": { "engineer_mode": "deepseek_api" }
            }
        }),
    )
    .unwrap();
    let api_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
    assert!(api_view.contains("api_settings_form"));
    assert!(api_view.contains("verify_llm_api"));
    assert!(!api_view.contains("cli_settings_form"));
    assert!(!api_view.contains("agy_cli_path"));

    // MCP Only mode: hides both CLI and API cards, shows MCP endpoints card.
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "ai_mode_settings_form",
                "values": { "engineer_mode": "mcp_only" }
            }
        }),
    )
    .unwrap();
    let mcp_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
    assert!(mcp_view.contains("External MCP Server Endpoints"));
    assert!(!mcp_view.contains("cli_settings_form"));
    assert!(!mcp_view.contains("api_settings_form"));

    // 4. End-to-end API verification (`verify_llm_api`) via local mock HTTP server.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.contains("Bearer sk-valid-test") {
                let body = r#"{"data":[{"id":"deepseek-reasoner"},{"id":"deepseek-chat"}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                let body = r#"{"error":"invalid_api_key"}"#;
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base_url = format!("http://{addr}/v1");
    let bad_err = verify_llm_api_and_list_models(&base_url, "sk-wrong").unwrap_err();
    assert!(
        bad_err.contains("401"),
        "expected 401 error, got: {bad_err}"
    );

    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "ai_mode_settings_form",
                "values": { "engineer_mode": "deepseek_api" }
            }
        }),
    )
    .unwrap();
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "api_settings_form",
                "values": {
                    "llm_base_url": base_url,
                    "llm_api_key": "sk-valid-test"
                }
            }
        }),
    )
    .unwrap();
    let verify_notice = ui
        .handle_event(&shared, &json!({ "click": { "id": "verify_llm_api" } }))
        .unwrap();
    assert!(
        verify_notice["notice"]
            .as_str()
            .unwrap()
            .contains("loaded 2 model(s)"),
        "unexpected notice: {verify_notice}"
    );
    let verified_api_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
    assert!(verified_api_view.contains("deepseek-reasoner"));
    assert!(verified_api_view.contains("Verified · 2 model(s)"));
    server_thread.join().unwrap();

    // 5. End-to-end CLI verification (`verify_cli_models`) with a fake executable script on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_agy = tmp_dir.join("fake_agy.sh");
        std::fs::write(
            &fake_agy,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo 'agy 1.6.2'\n  exit 0\nfi\nif [ \"$1\" = \"models\" ]; then\n  echo 'gemini-4-hydrogen-low   Gemini Hydrogen (Low)'\n  echo 'gemini-helium-low       Gemini Helium (Low)'\n  exit 0\nfi\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_agy).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_agy, perms).unwrap();

        ui.handle_event(
            &shared,
            &json!({
                "submit": {
                    "form": "ai_mode_settings_form",
                    "values": { "engineer_mode": "antigravity_cli" }
                }
            }),
        )
        .unwrap();
        ui.handle_event(
            &shared,
            &json!({
                "submit": {
                    "form": "cli_settings_form",
                    "values": {
                        "cli_provider": "antigravity",
                        "agy_cli_path": fake_agy.display().to_string()
                    }
                }
            }),
        )
        .unwrap();
        let cli_notice = ui
            .handle_event(&shared, &json!({ "click": { "id": "verify_cli_models" } }))
            .unwrap();
        assert!(
            cli_notice["notice"]
                .as_str()
                .unwrap()
                .contains("loaded 2 model(s)"),
            "unexpected cli notice: {cli_notice}"
        );
        let cli_verified_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
        assert!(cli_verified_view.contains("Gemini Hydrogen (Low) [gemini-4-hydrogen-low]"));
        assert!(cli_verified_view.contains("Gemini Helium (Low) [gemini-helium-low]"));
    }

    // 6. Local TTS voice selection persistence & STT/TTS conditional rendering.
    {
        let mut guard = shared.lock().unwrap();
        guard.local_tts_voices = parsed_voices;
    }
    let voice_view = serde_json::to_string(&ui.build_view(&shared).unwrap()).unwrap();
    assert!(voice_view.contains("onecore:Microsoft Kangkang"));
    ui.handle_event(
        &shared,
        &json!({
            "submit": {
                "form": "voice_io_settings_form",
                "values": {
                    "tts_provider": "windows_sapi",
                    "tts_local_voice": "onecore:Microsoft Kangkang",
                    "tts_rate": "2"
                }
            }
        }),
    )
    .unwrap();
    let reloaded = AddonConfig::load(&tmp_dir.join("data"));
    assert_eq!(reloaded.cli_provider, CliProvider::Antigravity);
    assert_eq!(reloaded.tts_local_voice, "onecore:Microsoft Kangkang");
    assert_eq!(reloaded.tts_rate, 2);

    // Exhaustively validate Swofty icons across every EngineerMode & STT/TTS provider combination.
    const SWOFTY_ICONS: &[&str] = &[
        "activity",
        "arrow-right-left",
        "chevron-down",
        "chevron-up",
        "circle-alert",
        "circle-check",
        "copy",
        "eraser",
        "folder-open",
        "gamepad",
        "layers",
        "lock",
        "map",
        "package",
        "pencil",
        "play",
        "plus",
        "puzzle",
        "settings",
        "shield-check",
        "trash",
        "upload",
        "calendar",
        "car",
        "clock",
        "cloud-rain",
        "flag",
        "gauge",
        "history",
        "info",
        "refresh",
        "save",
        "search",
        "timer",
        "trending-down",
        "trending-up",
        "triangle-alert",
        "trophy",
        "undo",
        "user",
        "users",
        "wallet",
        "wrench",
        "zap",
    ];
    fn check_icons(val: &serde_json::Value, ctx: &str) {
        match val {
            serde_json::Value::Object(map) => {
                if let Some(icon) = map.get("icon").and_then(|v| v.as_str()) {
                    assert!(
                        SWOFTY_ICONS.contains(&icon),
                        "{ctx} emitted unsupported Swofty icon '{icon}'"
                    );
                }
                for child in map.values() {
                    check_icons(child, ctx);
                }
            }
            serde_json::Value::Array(arr) => {
                for child in arr {
                    check_icons(child, ctx);
                }
            }
            _ => {}
        }
    }
    for mode in [
        EngineerMode::AntigravityCli,
        EngineerMode::DeepseekApi,
        EngineerMode::McpOnly,
        EngineerMode::Both,
    ] {
        for cli_provider in f1_ai_engineer::config::CliProvider::ALL {
            for (stt, tts) in [
                (SttProvider::WindowsNative, TtsProvider::WindowsSapi),
                (SttProvider::OpenaiCompatible, TtsProvider::OpenaiCompatible),
                (SttProvider::WhisperCli, TtsProvider::TextOnly),
                (SttProvider::NativeMultimodalAudio, TtsProvider::WindowsSapi),
            ] {
                {
                    let mut g = shared.lock().unwrap();
                    g.config.engineer_mode = mode;
                    g.config.cli_provider = cli_provider;
                    g.config.stt_provider = stt;
                    g.config.tts_provider = tts;
                }
                for tab in ["live", "laps", "radio", "commands", "settings"] {
                    ui.active_tab = tab.to_string();
                    let view = ui.build_view(&shared).unwrap();
                    check_icons(
                        &view,
                        &format!("{mode:?}/{cli_provider:?}/{stt:?}/{tts:?}/{tab}"),
                    );
                }
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_voice_capture_wav_and_stt_diagnostics() {
    use std::sync::{Arc, Mutex};

    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use f1_ai_engineer::voice_io::{build_pcm16_mono_wav, sanitize_stt_transcript};

    // 1. Validate 44-byte RIFF/WAVE PCM header (16 kHz, 16-bit mono)
    let pcm = [0x01u8, 0x02, 0xFE, 0xFF, 0x10, 0x00];
    let wav = build_pcm16_mono_wav(16_000, &pcm);
    assert_eq!(wav.len(), 44 + pcm.len());
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(
        u32::from_le_bytes(wav[4..8].try_into().unwrap()),
        36 + pcm.len() as u32
    );
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(&wav[12..16], b"fmt ");
    assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
    assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
    assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
    assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2); // block align
    assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16); // bits
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(
        u32::from_le_bytes(wav[40..44].try_into().unwrap()),
        pcm.len() as u32
    );
    assert_eq!(&wav[44..], &pcm);

    // 2. Validate whisper noise marker filtering & 236-byte UTF-8 boundary clamping
    assert_eq!(sanitize_stt_transcript("  [BLANK_AUDIO]\r\n"), "");
    assert_eq!(sanitize_stt_transcript("(music)\n[静音]\n（叹气）"), "");
    assert_eq!(
        sanitize_stt_transcript("[BLANK_AUDIO]\n  现在轮胎磨损怎么样？ \n 这圈需要进站吗 \n"),
        "现在轮胎磨损怎么样？ 这圈需要进站吗"
    );
    let long_zh = "轮胎温度偏高帮我看看这圈要不要进站换中性胎".repeat(10);
    let clamped = sanitize_stt_transcript(&long_zh);
    assert!(clamped.len() <= 236);
    assert!(!clamped.is_empty());

    // 3. Validate Radio & AI UI renders Last Mic Capture, Last Heard Mic Speech, and Last Mic / STT Error
    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_mic_diag_ui_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let mut app = AppState::new(tmp_dir.clone(), tmp_dir.clone(), AddonConfig::default());
    app.radio_hub.last_mic_status = Some("2.4s · peak 28% · whisper_cli".to_string());
    app.radio_hub.last_heard_text = Some("这圈轮胎磨损怎么样".to_string());
    app.radio_hub.last_stt_error = Some("sample stt diagnostic".to_string());
    let shared = Arc::new(Mutex::new(app));

    let mut ui = UiController {
        active_tab: "radio".to_string(),
        ..UiController::default()
    };
    let view = ui.build_view(&shared).unwrap();
    let view_str = view.to_string();
    assert!(view_str.contains("Last Mic Capture"));
    assert!(view_str.contains("2.4s · peak 28% · whisper_cli"));
    assert!(view_str.contains("Last Heard Mic Speech"));
    assert!(view_str.contains("这圈轮胎磨损怎么样"));
    assert!(view_str.contains("Last Mic / STT Error"));
    assert!(view_str.contains("sample stt diagnostic"));
    assert!(view_str.contains("test_mic_stt"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_cli_auto_register_mcp_and_permissions_all_providers() {
    use f1_ai_engineer::agy_cli::{
        check_cli_mcp_status_in_home, register_cli_mcp_and_permissions_in_home,
    };
    use f1_ai_engineer::config::CliProvider;

    let fake_home = std::env::temp_dir().join(format!(
        "f1_25_mcp_autoreg_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(fake_home.join(".gemini").join("antigravity-cli")).unwrap();
    std::fs::create_dir_all(fake_home.join(".claude")).unwrap();
    std::fs::create_dir_all(fake_home.join(".codex")).unwrap();

    // Pre-populate unrelated user settings to guarantee non-destructive merges.
    std::fs::write(
        fake_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json"),
        r#"{ "statusLine": { "enabled": true }, "permissions": { "allow": ["Bash(git status)"] } }"#,
    )
    .unwrap();
    std::fs::write(
        fake_home.join(".claude").join("settings.json"),
        r#"{ "theme": "dark", "permissions": { "allow": ["Read"] } }"#,
    )
    .unwrap();
    std::fs::write(
        fake_home.join(".codex").join("config.toml"),
        "model = \"gpt-5.3-codex\"\n\n[mcp_servers.other]\nurl = \"https://example.com/mcp\"\n",
    )
    .unwrap();
    std::fs::write(
        fake_home.join(".gemini").join("settings.json"),
        r#"{ "theme": "Default", "mcpServers": { "other": { "httpUrl": "https://other.test/mcp" } } }"#,
    )
    .unwrap();

    for provider in CliProvider::ALL {
        let before = check_cli_mcp_status_in_home(provider, "f1-25-ai-engineer", 20779, &fake_home);
        assert!(
            !before.mcp_registered,
            "{provider:?} should not be registered initially"
        );

        let after = register_cli_mcp_and_permissions_in_home(
            provider,
            None,
            "f1-25-ai-engineer",
            20779,
            &fake_home,
        )
        .unwrap();
        assert!(after.mcp_registered, "{provider:?} should be registered");
        assert!(after.url_matches, "{provider:?} URL should match 20779");
        assert!(
            after.permissions_allowed,
            "{provider:?} scoped permissions should be allowed"
        );

        // Idempotency: running a second time should not duplicate entries.
        let again = register_cli_mcp_and_permissions_in_home(
            provider,
            None,
            "f1-25-ai-engineer",
            20779,
            &fake_home,
        )
        .unwrap();
        assert!(again.mcp_registered && again.url_matches && again.permissions_allowed);

        // Updating port should detect mismatch and update cleanly.
        let mismatch =
            check_cli_mcp_status_in_home(provider, "f1-25-ai-engineer", 20888, &fake_home);
        assert!(mismatch.mcp_registered && !mismatch.url_matches);
        let updated = register_cli_mcp_and_permissions_in_home(
            provider,
            None,
            "f1-25-ai-engineer",
            20888,
            &fake_home,
        )
        .unwrap();
        assert!(updated.mcp_registered && updated.url_matches);
    }

    // Verify unrelated user keys were preserved and rules were not duplicated.
    let agy_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            fake_home
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(agy_settings["statusLine"]["enabled"], true);
    assert_eq!(
        agy_settings["permissions"]["allow"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let claude_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fake_home.join(".claude").join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(claude_settings["theme"], "dark");
    assert_eq!(
        claude_settings["permissions"]["allow"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let codex_toml = std::fs::read_to_string(fake_home.join(".codex").join("config.toml")).unwrap();
    assert!(codex_toml.contains("model = \"gpt-5.3-codex\""));
    assert!(codex_toml.contains("[mcp_servers.other]"));
    assert!(codex_toml.contains("http://127.0.0.1:20888/mcp"));

    let gemini_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fake_home.join(".gemini").join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(gemini_settings["theme"], "Default");
    assert_eq!(
        gemini_settings["mcpServers"]["other"]["httpUrl"],
        "https://other.test/mcp"
    );
    assert_eq!(
        gemini_settings["mcpServers"]["f1-25-ai-engineer"]["trust"],
        true
    );

    let _ = std::fs::remove_dir_all(&fake_home);
}

#[test]
fn test_native_multimodal_audio_passthrough_and_silence_filter() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use f1_ai_engineer::config::{EngineerMode, SttProvider, TtsProvider};
    use f1_ai_engineer::http_server::HttpMcpServer;
    use f1_ai_engineer::llm_client::{build_engineer_chat_body, parse_llm_reply_json};
    use f1_ai_engineer::radio_hub::RadioRequestStatus;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::tracker::TelemetryTracker;
    use f1_ai_engineer::voice_io::{
        base64_encode, build_pcm16_mono_wav, compute_pcm16_energy, is_audio_clip_speech_like,
    };

    // 1. Base64 RFC 4648 test vectors
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");

    // 2. Energy & silence filter
    let silent_pcm = vec![0u8; 32_000]; // 1.0s silence
    let (s_peak, s_rms) = compute_pcm16_energy(&silent_pcm);
    assert_eq!((s_peak, s_rms), (0, 0));
    assert!(!is_audio_clip_speech_like(1000, s_peak, s_rms));

    let mut speech_pcm = Vec::with_capacity(32_000);
    for i in 0..16_000 {
        let val: i16 = if i % 2 == 0 { 4000 } else { -4000 };
        speech_pcm.extend_from_slice(&val.to_le_bytes());
    }
    let (v_peak, v_rms) = compute_pcm16_energy(&speech_pcm);
    assert_eq!(v_peak, 4000);
    assert_eq!(v_rms, 4000);
    assert!(is_audio_clip_speech_like(1000, v_peak, v_rms));
    assert!(!is_audio_clip_speech_like(100, v_peak, v_rms)); // too short

    // 3. Request payload contains input_audio + heard_transcript schema
    let mut cfg = AddonConfig {
        engineer_mode: EngineerMode::DeepseekApi,
        stt_provider: SttProvider::NativeMultimodalAudio,
        tts_provider: TtsProvider::TextOnly,
        llm_model: "gemini-2.5-flash".to_string(),
        llm_api_key: "test-key".to_string(),
        ..AddonConfig::default()
    };
    let wav = build_pcm16_mono_wav(16_000, &speech_pcm);
    let summary = TelemetryTracker::new().build_summary(&cfg, None);
    let body = build_engineer_chat_body(&cfg, "", &summary, None, &[], true, Some(&wav));
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("heard_transcript")
    );
    let user_parts = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(user_parts[1]["type"], "input_audio");
    assert_eq!(user_parts[1]["input_audio"]["format"], "wav");
    assert_eq!(user_parts[1]["input_audio"]["data"], base64_encode(&wav));

    let parsed = parse_llm_reply_json(
        r#"{"heard_transcript":"轮胎温度怎么样","radio_reply":"前胎偏热，注意缓进弯","detailed_notes":"FL 105C"}"#,
    )
    .unwrap();
    assert_eq!(parsed.heard_transcript, "轮胎温度怎么样");
    assert_eq!(parsed.radio_reply, "前胎偏热，注意缓进弯");

    // 4. End-to-end POST /api/v1/radio/listen with mock OpenAI-compatible audio endpoint
    let mock_llm = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_port = mock_llm.local_addr().unwrap().port();
    let received_audio = Arc::new(Mutex::new(false));
    let received_clone = Arc::clone(&received_audio);
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = mock_llm.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len: usize = 0;
            let mut header_end: Option<usize> = None;
            while let Ok(n) = stream.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(he) = header_end
                    && req_buf.len() >= he + content_len
                {
                    break;
                }
            }
            let req_text = String::from_utf8_lossy(&req_buf);
            if req_text.contains("\"input_audio\"") && req_text.contains("\"format\":\"wav\"") {
                *received_clone.lock().unwrap() = true;
            }
            let reply_json = serde_json::json!({
                "choices": [{
                    "message": {
                        "content": r#"{"heard_transcript":"这圈进站换半雨胎吗","radio_reply":"确认，这圈进站换半雨胎","detailed_notes":"雨势增强"}"#
                    }
                }]
            })
            .to_string();
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply_json.len(),
                reply_json
            );
            let _ = stream.write_all(http_resp.as_bytes());
        }
    });

    let probe_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_port = probe_listener.local_addr().unwrap().port();
    drop(probe_listener);

    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_audio_passthrough_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    std::fs::write(tmp_dir.join("voice_capture.wav"), &wav).unwrap();

    cfg.mcp_http_port = api_port;
    cfg.llm_base_url = format!("http://127.0.0.1:{mock_port}/v1");

    let shared = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.clone(),
        cfg,
    )));
    let server = HttpMcpServer::start(Arc::clone(&shared));
    std::thread::sleep(Duration::from_millis(120));

    let resp: serde_json::Value =
        ureq::post(&format!("http://127.0.0.1:{api_port}/api/v1/radio/listen"))
            .send_json(serde_json::json!({ "listening": false }))
            .unwrap()
            .into_json()
            .unwrap();
    assert_eq!(resp["handled_directly"], true);
    assert_eq!(resp["heard_text"], "AI Radio Audio");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let g = shared.lock().unwrap();
            g.radio_hub
                .requests
                .last()
                .is_some_and(|r| r.status == RadioRequestStatus::Replied)
        };
        if done || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    assert!(*received_audio.lock().unwrap());
    {
        let g = shared.lock().unwrap();
        let req = g.radio_hub.requests.last().unwrap();
        assert_eq!(req.status, RadioRequestStatus::Replied);
        assert_eq!(req.prompt_text, "这圈进站换半雨胎吗");
        assert_eq!(req.radio_reply.as_deref(), Some("确认，这圈进站换半雨胎"));
        assert_eq!(
            g.radio_hub.last_heard_text.as_deref(),
            Some("这圈进站换半雨胎吗")
        );
    }

    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_multi_cli_parsers_and_headless_bridge_session_resume() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use f1_ai_engineer::agy_cli::{
        AgyCliBridge, parse_claude_json_output, parse_codex_jsonl_output, parse_gemini_json_output,
    };
    use f1_ai_engineer::config::{CliProvider, EngineerMode, TtsProvider};
    use f1_ai_engineer::radio_hub::RadioRequestStatus;
    use f1_ai_engineer::state::AppState;

    // 1. Unit-test output parsers for Claude Code, Codex, and Gemini CLI
    let claude_ok = parse_claude_json_output(
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Box this lap for inters.","session_id":"claude-sess-42"}"#,
    )
    .unwrap();
    assert_eq!(claude_ok.conversation_id.as_deref(), Some("claude-sess-42"));
    assert_eq!(claude_ok.response_text, "Box this lap for inters.");
    assert!(parse_claude_json_output(r#"{"is_error":true,"result":"auth expired"}"#).is_err());

    let codex_ok = parse_codex_jsonl_output(
        "{\"type\":\"thread.started\",\"thread_id\":\"codex-th-7\"}\n\
         {\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Stay out two more laps.\"}}\n\
         {\"type\":\"turn.completed\"}\n",
    )
    .unwrap();
    assert_eq!(codex_ok.conversation_id.as_deref(), Some("codex-th-7"));
    assert_eq!(codex_ok.response_text, "Stay out two more laps.");
    assert!(
        parse_codex_jsonl_output(r#"{"type":"turn.failed","error":{"message":"rate limit"}}"#)
            .is_err()
    );

    let gemini_ok = parse_gemini_json_output(
        "Loaded cached credentials.\n{\"session_id\":\"gem-99\",\"response\":\"Tyres look good, push now.\"}\n",
    )
    .unwrap();
    assert_eq!(gemini_ok.conversation_id.as_deref(), Some("gem-99"));
    assert_eq!(gemini_ok.response_text, "Tyres look good, push now.");
    assert!(parse_gemini_json_output(r#"{"error":{"message":"quota exceeded"}}"#).is_err());

    // 2. End-to-end mock headless Claude Code CLI run verifying session resume across 2 turns
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir = std::env::temp_dir().join(format!(
            "f1_25_multi_cli_mock_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let mock_claude = tmp_dir.join("mock_claude.sh");
        let args_log = tmp_dir.join("claude_args.log");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\ncat >/dev/null\necho '{{\"type\":\"result\",\"is_error\":false,\"session_id\":\"claude-race-1\",\"result\":\"Copy, pace is strong.\"}}'\n",
            args_log.display()
        );
        std::fs::write(&mock_claude, script).unwrap();
        let mut perms = std::fs::metadata(&mock_claude).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_claude, perms).unwrap();

        let cfg = AddonConfig {
            engineer_mode: EngineerMode::AntigravityCli,
            cli_provider: CliProvider::ClaudeCode,
            agy_cli_path: mock_claude.display().to_string(),
            agy_model: "haiku".to_string(),
            tts_provider: TtsProvider::TextOnly,
            ..AddonConfig::default()
        };
        let state = Arc::new(Mutex::new(AppState::new(
            tmp_dir.clone(),
            tmp_dir.clone(),
            cfg.clone(),
        )));
        let bridge = AgyCliBridge::with_timeout(Duration::from_secs(10));

        for turn in 1..=2 {
            let req = {
                let mut g = state.lock().unwrap();
                g.radio_hub.create_request(
                    "voice",
                    format!("Turn {turn} pace check"),
                    "Spa".to_string(),
                    turn as u8,
                    RadioRequestStatus::ProcessingLlm,
                )
            };
            bridge
                .send_turn(
                    req.id.clone(),
                    "voice".to_string(),
                    format!("Turn {turn} prompt"),
                    cfg.clone(),
                    Arc::clone(&state),
                )
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let done = {
                    let g = state.lock().unwrap();
                    g.radio_hub
                        .requests
                        .iter()
                        .any(|r| r.id == req.id && r.status == RadioRequestStatus::Replied)
                };
                if done || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }

        let g = state.lock().unwrap();
        assert_eq!(g.radio_hub.agy_status.turns_completed, 2);
        assert_eq!(
            g.radio_hub.agy_status.conversation_id.as_deref(),
            Some("claude-race-1")
        );
        assert_eq!(
            g.radio_hub.requests.last().unwrap().responder.as_deref(),
            Some("claude-cli")
        );
        let logged = std::fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("--allowedTools mcp__f1-25-ai-engineer__*"));
        assert!(!lines[0].contains("--resume"));
        assert!(lines[1].contains("--resume claude-race-1"));

        drop(g);
        drop(bridge);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

#[test]
fn setup_diffs_dedup_session_wing_filter_and_grouped_commands_ui() {
    use std::sync::{Arc, Mutex};

    use f1_ai_engineer::command_bridge::{
        AiCommandRequest, CarSetupPatch, DiffCategory, PitStrategyPatch, classify_diff_field,
        compute_diffs,
    };
    use f1_ai_engineer::mcp::handle_mcp_request;
    use f1_ai_engineer::protocol::types::{CarSetupSnapshot, WheelValues};
    use f1_ai_engineer::radio_hub::LiveGameActions;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;

    let baseline = CarSetupSnapshot {
        front_wing: 22,
        rear_wing: 18,
        on_throttle_diff_pct: 30,
        off_throttle_diff_pct: 55,
        front_camber: -3.5,
        rear_camber: -2.0,
        front_toe: 0.0,
        rear_toe: 0.1,
        front_suspension: 41,
        rear_suspension: 1,
        front_anti_roll_bar: 15,
        rear_anti_roll_bar: 9,
        front_ride_height: 25,
        rear_ride_height: 55,
        brake_pressure_pct: 100,
        brake_bias_pct: 58,
        engine_braking_pct: 50,
        tyre_pressure_psi: WheelValues {
            rl: 22.0,
            rr: 22.0,
            fl: 24.5,
            fr: 24.5,
        },
        ballast: 0,
        fuel_load_kg: 12.0,
        next_front_wing_value: 22.0,
    };

    // 1. compute_diffs deduplicates live MFD fields when present in both patches
    let req_both = AiCommandRequest {
        schema_version: 1,
        command_id: None,
        source: "mcp".to_string(),
        created_at_utc: None,
        apply_mode: "next_garage_or_pit".to_string(),
        reason: "Fix understeer".to_string(),
        car_setup_patch: Some(CarSetupPatch {
            front_wing: Some(25),
            front_anti_roll_bar: Some(13),
            rear_anti_roll_bar: Some(11),
            front_ride_height: Some(27),
            rear_toe: Some(0.15),
            brake_bias_pct: Some(56),
            on_throttle_diff_pct: Some(45),
            off_throttle_diff_pct: Some(50),
            ..Default::default()
        }),
        pit_strategy_patch: Some(PitStrategyPatch {
            brake_bias_pct: Some(56),
            diff_on_throttle_pct: Some(45),
            diff_off_throttle_pct: Some(50),
            next_front_wing_action: Some("up".to_string()),
            target_ers_deploy_mode: Some("Hotlap".to_string()),
            ..Default::default()
        }),
    };
    let diffs_both = compute_diffs(&req_both, Some(&baseline));
    let fields: Vec<&str> = diffs_both.iter().map(|d| d.field.as_str()).collect();
    assert!(fields.contains(&"mfd.brake_bias_pct"));
    assert!(fields.contains(&"mfd.diff_on_throttle_pct"));
    assert!(fields.contains(&"mfd.diff_off_throttle_pct"));
    assert!(!fields.contains(&"brake_bias_pct"));
    assert!(!fields.contains(&"on_throttle_diff_pct"));
    assert!(!fields.contains(&"off_throttle_diff_pct"));
    assert!(fields.contains(&"front_wing"));
    assert!(fields.contains(&"front_anti_roll_bar"));
    assert!(fields.contains(&"pit.target_ers_deploy_mode"));

    // Still emitted when only present in car_setup_patch
    let req_setup_only = AiCommandRequest {
        schema_version: 1,
        command_id: None,
        source: "mcp".to_string(),
        created_at_utc: None,
        apply_mode: "next_garage_or_pit".to_string(),
        reason: "Brake bias only".to_string(),
        car_setup_patch: Some(CarSetupPatch {
            brake_bias_pct: Some(55),
            ..Default::default()
        }),
        pit_strategy_patch: None,
    };
    let diffs_setup_only = compute_diffs(&req_setup_only, Some(&baseline));
    assert_eq!(diffs_setup_only.len(), 1);
    assert_eq!(diffs_setup_only[0].field, "brake_bias_pct");

    // 2. garage_only_field_names and classify_diff_field
    let garage_fields = req_both
        .car_setup_patch
        .as_ref()
        .unwrap()
        .garage_only_field_names();
    assert!(garage_fields.contains(&"front_wing"));
    assert!(garage_fields.contains(&"front_anti_roll_bar"));
    assert!(garage_fields.contains(&"rear_anti_roll_bar"));
    assert!(garage_fields.contains(&"front_ride_height"));
    assert!(garage_fields.contains(&"rear_toe"));
    assert!(!garage_fields.contains(&"brake_bias_pct"));

    assert_eq!(
        classify_diff_field("mfd.brake_bias_pct", "next_garage_or_pit"),
        DiffCategory::LiveMfdOrPit
    );
    assert_eq!(
        classify_diff_field("brake_bias_pct", "next_garage_or_pit"),
        DiffCategory::LiveMfdOrPit
    );
    assert_eq!(
        classify_diff_field("brake_bias_pct", "manual"),
        DiffCategory::GarageManual
    );
    assert_eq!(
        classify_diff_field("front_anti_roll_bar", "next_garage_or_pit"),
        DiffCategory::GarageManual
    );
    assert_eq!(
        classify_diff_field("pit.target_ers_deploy_mode", "next_garage_or_pit"),
        DiffCategory::Advisory
    );

    // 3. LiveGameActions::filter_for_session strips wing:* outside Race sessions
    let mut actions_practice = LiveGameActions::from_patches(
        Some("cmd-1"),
        req_both.car_setup_patch.as_ref(),
        req_both.pit_strategy_patch.as_ref(),
        Some(&baseline),
        &["Box".to_string()],
        true,
    );
    assert!(
        actions_practice
            .voice_commands
            .iter()
            .any(|c| c == "wing:up")
    );
    let skipped = actions_practice.filter_for_session(Some(false));
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].contains("wing:up"));
    assert!(
        !actions_practice
            .voice_commands
            .iter()
            .any(|c| c == "wing:up")
    );
    assert!(actions_practice.voice_commands.iter().any(|c| c == "Box"));
    assert!((actions_practice.brake_bias_ratio - 0.56).abs() < 1e-4);

    let mut actions_race = LiveGameActions::from_patches(
        Some("cmd-2"),
        req_both.car_setup_patch.as_ref(),
        req_both.pit_strategy_patch.as_ref(),
        Some(&baseline),
        &[],
        true,
    );
    let skipped_race = actions_race.filter_for_session(Some(true));
    assert!(skipped_race.is_empty());
    assert!(actions_race.voice_commands.iter().any(|c| c == "wing:up"));

    // 4. MCP propose_setup_change in Practice (session_type_id = 1) filters wing:up and returns execution_note
    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_setup_boundary_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.clone(),
        AddonConfig::default(),
    )));
    {
        let mut g = state.lock().unwrap();
        let uid = 0x55AA_1234_5678_9ABCu64;
        // session_type = 1 (Practice 1)
        let pkt = decode_packet(&build_session_packet_ext(
            2025, uid, 10.0, 1, 1, 0, 0, false, 0, 0, 0,
        ))
        .unwrap();
        let cfg = g.config.clone();
        g.tracker.ingest(pkt, &cfg);
        g.tracker.car_setup = Some(baseline.clone());
    }

    let mcp_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {
            "name": "propose_setup_change",
            "arguments": {
                "reason": "Melbourne P1 understeer fix",
                "apply_mode": "next_garage_or_pit",
                "car_setup_patch": {
                    "front_wing": 25,
                    "front_anti_roll_bar": 13,
                    "brake_bias_pct": 56
                },
                "pit_strategy_patch": {
                    "brake_bias_pct": 56,
                    "next_front_wing_action": "up",
                    "target_ers_deploy_mode": "Hotlap"
                }
            }
        }
    });
    let mcp_resp = handle_mcp_request(&mcp_req, &state).unwrap();
    let content_text = mcp_resp["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(content_text).unwrap();
    assert_eq!(payload["queued_for_in_game_execution"], true);
    let live_voice = payload["live_actions"]["voice_commands"]
        .as_array()
        .unwrap();
    assert!(
        !live_voice.iter().any(|v| v.as_str() == Some("wing:up")),
        "wing:up should be stripped in Practice"
    );
    let skipped_arr = payload["skipped_live_actions"].as_array().unwrap();
    assert_eq!(skipped_arr.len(), 1);
    let manual_fields = payload["manual_garage_setup_fields"].as_array().unwrap();
    assert!(
        manual_fields
            .iter()
            .any(|v| v.as_str() == Some("front_wing"))
    );
    assert!(
        manual_fields
            .iter()
            .any(|v| v.as_str() == Some("front_anti_roll_bar"))
    );
    assert!(
        payload["execution_note"]
            .as_str()
            .unwrap()
            .contains("CANNOT be auto-written")
    );

    // 5. AI Commands tab renders grouped diff sections, manual hint, and smart execution log tone
    let cmd_id = payload["command"]["command_id"]
        .as_str()
        .unwrap()
        .to_string();
    {
        let mut g = state.lock().unwrap();
        let commands_dir = g.config.commands_dir(&g.data_dir);
        g.command_bridge
            .record_execution_result(
                &cmd_id,
                vec![
                    "mfd.brake_bias=56% -> ok".to_string(),
                    "voice:'wing:up' -> not active".to_string(),
                ],
                false,
                &commands_dir,
            )
            .unwrap();
    }

    let mut ui = UiController {
        active_tab: "commands".to_string(),
        ..UiController::default()
    };
    let view = ui.build_view(&state).unwrap();
    let view_str = serde_json::to_string(&view).unwrap();
    assert!(view_str.contains("LIVE MFD / PIT STOP (AUTO-EXECUTED IN-GAME)"));
    assert!(view_str.contains("GARAGE SETUP (MANUAL IN CAR SETUP SCREEN)"));
    assert!(view_str.contains("DRIVER WHEEL / ADVISORY"));
    assert!(view_str.contains("Garage Car Setup sliders cannot be auto-written"));
    assert!(view_str.contains("\"tone\":\"warn\""));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_mute_stock_engineer_radio_config_ui_and_heartbeat_sync() {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use f1_ai_engineer::http_server::HttpMcpServer;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;

    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_mute_stock_radio_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let free_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    // 1. Default is false; UI exposes the toggle and persists it to config.json
    let cfg = AddonConfig {
        mcp_http_enabled: true,
        mcp_http_port: free_port,
        ..AddonConfig::default()
    };
    assert!(!cfg.mute_stock_engineer_radio);
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.clone(),
        cfg,
    )));
    let mut ui = UiController {
        active_tab: "settings".to_string(),
        ..UiController::default()
    };
    let view = ui.build_view(&state).unwrap();
    let view_str = serde_json::to_string(&view).unwrap();
    assert!(view_str.contains("mute_stock_engineer_radio"));
    assert!(view_str.contains("Mute Stock Race Engineer Radio (F1 25)"));

    // Toggle ON via form event
    ui.handle_event(
        &state,
        &serde_json::json!({
            "submit": {
                "form": "voice_io_settings_form",
                "values": {
                    "mute_stock_engineer_radio": true
                }
            }
        }),
    )
    .unwrap();

    let reloaded = AddonConfig::load(&tmp_dir);
    assert!(reloaded.mute_stock_engineer_radio);

    // 2. Heartbeat endpoint returns live mute_stock_engineer_radio flag for native DLL sync
    let server = HttpMcpServer::start(Arc::clone(&state));
    let url = format!("http://127.0.0.1:{free_port}/api/v1/radio/heartbeat");
    let deadline = Instant::now() + Duration::from_secs(3);
    let resp_on: serde_json::Value = loop {
        match ureq::post(&url).send_json(serde_json::json!({
            "dll_version": "0.5.1",
            "voice_armed": true,
            "radio_available": true,
            "mfd_available": true,
            "cars_live_available": true,
            "fuel_mix_available": true,
            "setup_queue_available": true,
            "available_voice_commands": []
        })) {
            Ok(r) => break r.into_json().unwrap(),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => panic!("heartbeat request failed: {e}"),
        }
    };
    assert_eq!(resp_on["ok"], true);
    assert_eq!(resp_on["mute_stock_engineer_radio"], true);

    // Toggle OFF via form event and verify heartbeat flips back to false
    ui.handle_event(
        &state,
        &serde_json::json!({
            "submit": {
                "form": "voice_io_settings_form",
                "values": {
                    "mute_stock_engineer_radio": false
                }
            }
        }),
    )
    .unwrap();
    let resp_off: serde_json::Value = ureq::post(&url)
        .send_json(serde_json::json!({ "dll_version": "0.5.1" }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(resp_off["mute_stock_engineer_radio"], false);

    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn auto_strategy_weather_live_transitions_forecast_alerts_and_ui() {
    use std::sync::{Arc, Mutex};

    use f1_ai_engineer::config::EngineerMode;
    use f1_ai_engineer::radio_service::submit_auto_strategy_briefing;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use f1_ai_engineer::tracker::AutoStrategyTrigger;

    let build_wx_session = |uid: u64,
                            t: f32,
                            frame: u32,
                            session_type: u8,
                            weather_id: u8,
                            forecasts: &[(u8, u8, u8, u8)]| {
        let mut buf =
            build_session_packet_ext(2025, uid, t, frame, session_type, 30, 0, false, 0, 0, 0);
        let b = HEADER_SIZE;
        buf[b] = weather_id;
        buf[b + 126] = forecasts.len() as u8;
        for (i, &(st_id, offset_min, fw_id, rain_pct)) in forecasts.iter().enumerate() {
            let s = b + 127 + i * 8;
            buf[s] = st_id;
            buf[s + 1] = offset_min;
            buf[s + 2] = fw_id;
            buf[s + 3] = 28;
            buf[s + 4] = 2;
            buf[s + 5] = 21;
            buf[s + 6] = 2;
            buf[s + 7] = rain_pct;
        }
        decode_packet(&buf).unwrap()
    };

    let cfg = AddonConfig {
        auto_strategy_enabled: true,
        auto_strategy_on_weather: true,
        auto_strategy_weather_lead_min: 10,
        ..AddonConfig::default()
    };
    let uid = 0x7777_8888_9999_0001u64;
    let mut tracker = TelemetryTracker::new();

    // Seed race lap 5 (active on track) and first Session packet (Clear) -> cold start never fires
    assert!(
        tracker
            .ingest(
                decode_packet(&build_lap_packet_ext(
                    2025, uid, 100.0, 10, 0, 5, 1200.0, 45_000, 1, 2
                ))
                .unwrap(),
                &cfg
            )
            .auto_strategy
            .is_none()
    );
    assert!(
        tracker
            .ingest(
                build_wx_session(uid, 101.0, 11, 15, 0, &[(15, 20, 3, 70)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );

    // 1. Dry cloud-cover changes (0 -> 1 -> 2) and forecast outside lead window (20m > 10m) or other session (1) do NOT fire
    assert!(
        tracker
            .ingest(
                build_wx_session(uid, 105.0, 12, 15, 1, &[(15, 20, 3, 70), (1, 5, 4, 90)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );
    assert!(
        tracker
            .ingest(
                build_wx_session(uid, 110.0, 13, 15, 2, &[(15, 15, 3, 60)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );

    // 2. Forecast enters lead window (10m <= 10m, Light Rain 65%) -> fires forecast early warning once
    let tr_fc = tracker.ingest(
        build_wx_session(uid, 120.0, 14, 15, 2, &[(15, 10, 3, 65)]),
        &cfg,
    );
    assert_eq!(
        tr_fc.auto_strategy,
        Some(AutoStrategyTrigger::WeatherChange {
            lap: 5,
            total_laps: 30,
            is_forecast: true,
            from_weather: "Overcast".to_string(),
            to_weather: "Light Rain".to_string(),
            lead_time_min: 10,
            rain_percentage: 65,
        })
    );
    assert_eq!(
        tr_fc.auto_strategy.as_ref().unwrap().source_tag(),
        "auto_strategy:weather"
    );

    // Subsequent packet with same Light Rain forecast (now 5m) is deduplicated (no spam)
    assert!(
        tracker
            .ingest(
                build_wx_session(uid, 122.0, 15, 15, 2, &[(15, 5, 3, 75)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );

    // 3. Rain physically begins (Overcast 2 -> Light Rain 3) -> fires live transition!
    let tr_live_rain = tracker.ingest(
        build_wx_session(uid, 160.0, 16, 15, 3, &[(15, 0, 3, 80), (15, 10, 3, 80)]),
        &cfg,
    );
    assert_eq!(
        tr_live_rain.auto_strategy,
        Some(AutoStrategyTrigger::WeatherChange {
            lap: 5,
            total_laps: 30,
            is_forecast: false,
            from_weather: "Overcast".to_string(),
            to_weather: "Light Rain".to_string(),
            lead_time_min: 0,
            rain_percentage: 80,
        })
    );

    // 4. Cooldown blocks immediate flickering within 45s
    assert!(
        tracker
            .ingest(build_wx_session(uid, 180.0, 17, 15, 4, &[]), &cfg)
            .auto_strategy
            .is_none()
    );

    // 5. After cooldown, Heavy Rain (4) -> Storm (5) stays in HeavyRain tier (no redundant alert)
    assert!(
        tracker
            .ingest(build_wx_session(uid, 240.0, 18, 15, 5, &[]), &cfg)
            .auto_strategy
            .is_none()
    );

    // 6. Noisy overcast forecast with 70% rain while in Storm does NOT falsely trigger drying alert
    assert!(
        tracker
            .ingest(
                build_wx_session(uid, 260.0, 19, 15, 5, &[(15, 10, 2, 70)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );

    // 7. Genuine drying forecast (Overcast with 20% rain in 10m, past 120s forecast cooldown) fires drying alert!
    let tr_drying = tracker.ingest(
        build_wx_session(uid, 270.0, 20, 15, 5, &[(15, 10, 2, 20)]),
        &cfg,
    );
    assert_eq!(
        tr_drying.auto_strategy,
        Some(AutoStrategyTrigger::WeatherChange {
            lap: 5,
            total_laps: 30,
            is_forecast: true,
            from_weather: "Storm".to_string(),
            to_weather: "Overcast".to_string(),
            lead_time_min: 10,
            rain_percentage: 20,
        })
    );

    // 8. Practice session (session_type = 1) never triggers weather auto-strategy
    let mut practice_tracker = TelemetryTracker::new();
    practice_tracker.ingest(build_wx_session(uid + 1, 10.0, 1, 1, 0, &[]), &cfg);
    assert!(
        practice_tracker
            .ingest(
                build_wx_session(uid + 1, 70.0, 2, 1, 3, &[(1, 5, 4, 90)]),
                &cfg
            )
            .auto_strategy
            .is_none()
    );

    // 9. Radio prompt formatting (ZH + EN) & Settings UI toggle/persistence
    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_weather_auto_strategy_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.clone(),
        AddonConfig {
            engineer_mode: EngineerMode::McpOnly,
            engineer_language: "zh".to_string(),
            ..cfg
        },
    )));

    let rec_fc = submit_auto_strategy_briefing(&state, tr_fc.auto_strategy.unwrap());
    assert_eq!(rec_fc.source, "auto_strategy:weather");
    assert!(rec_fc.prompt_text.contains("天气预报预警"));
    assert!(rec_fc.prompt_text.contains("65%"));

    {
        state.lock().unwrap().config.engineer_language = "en".to_string();
    }
    let rec_live = submit_auto_strategy_briefing(&state, tr_live_rain.auto_strategy.unwrap());
    assert_eq!(rec_live.source, "auto_strategy:weather");
    assert!(rec_live.prompt_text.contains("LIVE WEATHER CHANGE"));
    assert!(rec_live.prompt_text.contains("Overcast -> Light Rain"));

    let mut ui = UiController {
        active_tab: "settings".to_string(),
        ..UiController::default()
    };
    let settings_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(settings_view.contains("auto_strategy_on_weather"));
    assert!(settings_view.contains("auto_strategy_weather_lead_min"));

    ui.handle_event(
        &state,
        &serde_json::json!({
            "submit": {
                "form": "auto_strategy_settings_form",
                "values": {
                    "auto_strategy_on_weather": true,
                    "auto_strategy_weather_lead_min": 15
                }
            }
        }),
    )
    .unwrap();
    let reloaded = AddonConfig::load(&tmp_dir);
    assert!(reloaded.auto_strategy_on_weather);
    assert_eq!(reloaded.auto_strategy_weather_lead_min, 15);

    ui.active_tab = "radio".to_string();
    let radio_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(radio_view.contains("Wx:ON (≤15m)"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_tts_volume_pct_ui_persistence_and_outbound_audio_gain() {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use f1_ai_engineer::config::TtsProvider;
    use f1_ai_engineer::http_server::HttpMcpServer;
    use f1_ai_engineer::radio_hub::LiveGameActions;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;

    let tmp_dir = std::env::temp_dir().join(format!(
        "f1_25_tts_volume_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let free_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let mut cfg = AddonConfig {
        mcp_http_enabled: true,
        mcp_http_port: free_port,
        tts_provider: TtsProvider::WindowsSapi,
        ..AddonConfig::default()
    };
    assert_eq!(cfg.tts_volume_pct, 100);

    // Clamp bounds check
    cfg.tts_volume_pct = 5;
    cfg.sanitize();
    assert_eq!(cfg.tts_volume_pct, 20);
    cfg.tts_volume_pct = 999;
    cfg.sanitize();
    assert_eq!(cfg.tts_volume_pct, 400);
    cfg.tts_volume_pct = 100;

    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.clone(),
        cfg,
    )));
    let mut ui = UiController {
        active_tab: "settings".to_string(),
        ..UiController::default()
    };
    let settings_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(settings_view.contains("tts_volume_pct"));
    assert!(settings_view.contains("Radio Voice Volume (Gain)"));

    // Save 240% via form submit
    ui.handle_event(
        &state,
        &serde_json::json!({
            "submit": {
                "form": "voice_io_settings_form",
                "values": {
                    "tts_volume_pct": 240
                }
            }
        }),
    )
    .unwrap();
    let reloaded = AddonConfig::load(&tmp_dir);
    assert_eq!(reloaded.tts_volume_pct, 240);

    // Radio & AI tab displays updated volume
    ui.active_tab = "radio".to_string();
    let radio_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(radio_view.contains("vol 240%"));

    // Enqueue an outbound radio reply and verify GET /api/v1/radio/outbound returns audio_gain = 2.4
    {
        let mut g = state.lock().unwrap();
        g.radio_hub.enqueue_standalone_radio(
            "test",
            "Box this lap for inters.".to_string(),
            None,
            0,
            Some(vec![0u8; 64]),
            LiveGameActions::default(),
        );
    }

    let server = HttpMcpServer::start(Arc::clone(&state));
    let url = format!("http://127.0.0.1:{free_port}/api/v1/radio/outbound");
    let deadline = Instant::now() + Duration::from_secs(3);
    let resp: serde_json::Value = loop {
        match ureq::get(&url).call() {
            Ok(r) => break r.into_json().unwrap(),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => panic!("outbound request failed: {e}"),
        }
    };
    assert_eq!(resp["has_item"], true);
    let gain = resp["audio_gain"].as_f64().unwrap();
    assert!((gain - 2.4).abs() < 1e-3, "expected ~2.4 gain, got {gain}");

    // Hidden in TextOnly mode
    {
        state.lock().unwrap().config.tts_provider = TtsProvider::TextOnly;
    }
    ui.active_tab = "settings".to_string();
    let text_only_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(!text_only_view.contains("tts_volume_pct"));

    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_persona_manager_import_switch_8000_limit_and_external_open() {
    use f1_ai_engineer::config::{AddonConfig, EngineerStyle};
    use f1_ai_engineer::memory::{
        DEFAULT_PERSONA_ID, MAX_CUSTOM_PERSONA_CHARS, list_personas, load_active_persona_text,
    };
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::UiController;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    let tmp_dir = std::env::temp_dir().join(format!("f1_persona_mgr_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // 1. Verify 8,000-char prompt cap (Chinese chars > 600 preserved, > 8,000 capped cleanly)
    let mut cfg = AddonConfig {
        engineer_custom_style_prompt: "赛".repeat(8_250),
        ..Default::default()
    };
    cfg.sanitize();
    assert_eq!(
        cfg.engineer_custom_style_prompt.chars().count(),
        MAX_CUSTOM_PERSONA_CHARS
    );

    let ui_cfg = AddonConfig {
        mcp_http_enabled: false,
        ..Default::default()
    };
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.join("cache"),
        ui_cfg,
    )));
    let mut ui = UiController {
        active_tab: "settings".to_string(),
        ..Default::default()
    };

    // 1b. Verify persona cards default to OFF (classic style mode hides persona card controls)
    assert!(!state.lock().unwrap().config.persona_cards_enabled);
    assert_eq!(
        state.lock().unwrap().config.effective_persona_id(),
        DEFAULT_PERSONA_ID
    );
    let classic_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(classic_view.contains("persona_cards_enabled"));
    assert!(classic_view.contains("Classic Style"));
    assert!(!classic_view.contains("pick_persona_md"));
    assert!(!classic_view.contains("active_persona_id"));
    assert!(!classic_view.contains("open_persona_file"));

    // Enable Persona Cards via settings toggle
    ui.handle_event(
        &state,
        &json!({
            "submit": {
                "form": "persona_memory_settings_form",
                "values": {
                    "persona_cards_enabled": true,
                    "race_memory_enabled": true,
                    "race_memory_auto_capture": true
                }
            }
        }),
    )
    .unwrap();
    assert!(state.lock().unwrap().config.persona_cards_enabled);

    // 2. Clicking Edit Persona (.md) on default creates a starter template and returns {"open": path}
    let open_default = ui
        .handle_event(&state, &json!({ "click": { "id": "open_persona_file" } }))
        .unwrap();
    let default_md_path = open_default["open"].as_str().expect("open path expected");
    assert!(std::path::Path::new(default_md_path).exists());
    assert!(default_md_path.ends_with("persona.md"));

    // 3. Clicking Open Memory Folder creates memory/ + driver_profile.md and returns {"open": dir}
    let open_mem = ui
        .handle_event(
            &state,
            &json!({ "click": { "id": "open_persona_memory_dir" } }),
        )
        .unwrap();
    let mem_dir_str = open_mem["open"].as_str().expect("open memory dir expected");
    assert!(
        std::path::Path::new(mem_dir_str)
            .join("driver_profile.md")
            .exists()
    );

    // 4. Import a multi-line Chinese + English persona .md (> 600 chars, < 8,000 chars)
    let src_md = tmp_dir.join("博诺人设.md");
    let persona_body = format!(
        "---\nname: 博诺 Bono\n---\n\n# 博诺赛道工程师\n- 称呼车手为老板。\n- {}\n",
        "专注轮胎核心温度与进站窗口。".repeat(80)
    );
    std::fs::write(&src_md, &persona_body).unwrap();

    let picked_resp = ui
        .handle_event(
            &state,
            &json!({
                "picked": {
                    "id": "pick_persona_md",
                    "paths": [src_md.display().to_string()]
                }
            }),
        )
        .unwrap();
    assert!(
        picked_resp["notice"]
            .as_str()
            .unwrap()
            .contains("博诺 Bono")
    );

    let (active_id, active_style, export_dir) = {
        let g = state.lock().unwrap();
        (
            g.config.active_persona_id.clone(),
            g.config.engineer_style,
            g.config.effective_export_dir(&g.data_dir),
        )
    };
    assert_ne!(active_id, DEFAULT_PERSONA_ID);
    assert_eq!(active_style, EngineerStyle::Custom);

    let loaded = load_active_persona_text(&export_dir, &active_id, "");
    assert!(loaded.from_file);
    assert_eq!(loaded.display_name, "博诺 Bono");
    assert!(loaded.raw_char_count > 600);
    assert!(!loaded.truncated);
    assert!(loaded.text.contains("称呼车手为老板"));

    // Settings view should list both default and imported persona + Delete button
    let settings_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(settings_view.contains("Engineer Persona Cards & Race Memory"));
    assert!(settings_view.contains("delete_active_persona"));

    // Turning Persona Cards back OFF hides persona controls & routes effective_persona_id back to default
    ui.handle_event(
        &state,
        &json!({
            "submit": {
                "form": "persona_memory_settings_form",
                "values": {
                    "persona_cards_enabled": false,
                    "race_memory_enabled": true,
                    "race_memory_auto_capture": true
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(
        state.lock().unwrap().config.effective_persona_id(),
        DEFAULT_PERSONA_ID
    );
    let reverted_view = serde_json::to_string(&ui.build_view(&state).unwrap()).unwrap();
    assert!(!reverted_view.contains("delete_active_persona"));
    assert!(!reverted_view.contains("pick_persona_md"));

    // Re-enable to finish reload + switch + delete assertions
    ui.handle_event(
        &state,
        &json!({
            "submit": {
                "form": "persona_memory_settings_form",
                "values": {
                    "persona_cards_enabled": true,
                    "active_persona_id": active_id,
                    "race_memory_enabled": true,
                    "race_memory_auto_capture": true
                }
            }
        }),
    )
    .unwrap();

    // 5. Reload Persona reflects live edits saved in an external editor
    let active_md = f1_ai_engineer::memory::persona_md_path(&export_dir, &active_id);
    std::fs::write(
        &active_md,
        "---\nname: 博诺 V2\n---\n\n# 更新后的人设\n永远优先报雨战窗口。\n",
    )
    .unwrap();
    let reload_resp = ui
        .handle_event(&state, &json!({ "click": { "id": "reload_persona_md" } }))
        .unwrap();
    assert!(reload_resp["notice"].as_str().unwrap().contains("博诺 V2"));

    // 6. Switch back to default via form, then switch back and delete to trash/recycle bin
    ui.handle_event(
        &state,
        &json!({
            "submit": {
                "form": "persona_memory_settings_form",
                "values": {
                    "active_persona_id": DEFAULT_PERSONA_ID,
                    "race_memory_enabled": true,
                    "race_memory_auto_capture": true
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(
        state.lock().unwrap().config.active_persona_id,
        DEFAULT_PERSONA_ID
    );

    ui.handle_event(
        &state,
        &json!({
            "submit": {
                "form": "persona_memory_settings_form",
                "values": {
                    "active_persona_id": active_id,
                    "race_memory_enabled": true,
                    "race_memory_auto_capture": true
                }
            }
        }),
    )
    .unwrap();
    let del_resp = ui
        .handle_event(
            &state,
            &json!({ "click": { "id": "delete_active_persona" } }),
        )
        .unwrap();
    assert!(del_resp["notice"].as_str().unwrap().contains("Recycle Bin"));
    assert_eq!(
        state.lock().unwrap().config.active_persona_id,
        DEFAULT_PERSONA_ID
    );
    assert_eq!(list_personas(&export_dir).len(), 1);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_persona_scoped_race_memory_capture_bm25_search_and_mcp() {
    use f1_ai_engineer::config::AddonConfig;
    use f1_ai_engineer::http_server::HttpMcpServer;
    use f1_ai_engineer::memory::{
        CompoundSessionStats, SessionMemorySnapshot, append_durable_note, append_session_summary,
        execute_race_memory_tool, import_persona_markdown,
    };
    use f1_ai_engineer::radio_service::submit_external_radio_reply;
    use f1_ai_engineer::state::AppState;
    use serde_json::{Value, json};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let tmp_dir =
        std::env::temp_dir().join(format!("f1_race_memory_mcp_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let free_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut cfg = AddonConfig {
        mcp_http_enabled: true,
        mcp_http_port: free_port,
        tts_provider: f1_ai_engineer::config::TtsProvider::TextOnly,
        ..Default::default()
    };
    let export_root = cfg.effective_export_dir(&tmp_dir);

    // Import Persona B ("bono") so we can verify strict isolation against "default".
    let bono_src = tmp_dir.join("bono.md");
    std::fs::write(&bono_src, "# Bono\nStay calm and push.").unwrap();
    let bono = import_persona_markdown(&export_root, &bono_src, true).unwrap();

    // Write session summary + Chinese durable note ONLY into `bono` memory space.
    append_session_summary(
        &export_root,
        &bono.id,
        &SessionMemorySnapshot {
            track_name: "Silverstone".to_string(),
            session_type: "FP2".to_string(),
            weather: "Light Cloud".to_string(),
            track_temp_c: 31,
            completed_laps: 12,
            fastest_valid_lap_ms: Some(87_412),
            fastest_s1_ms: Some(28_410),
            fastest_s2_ms: Some(35_120),
            fastest_s3_ms: Some(23_882),
            compound_stats: vec![CompoundSessionStats {
                compound: "Soft".to_string(),
                laps: 12,
                avg_wear_pct_per_lap: Some(4.8),
                avg_core_temp_c: Some(98.0),
                avg_hot_psi: Some(23.4),
            }],
            avg_fuel_kg_per_lap: Some(1.72),
            avg_ers_net_mj_per_lap: Some(-0.15),
            pit_stops: 1,
            sc_periods: 0,
            vsc_periods: 0,
            red_flag_periods: 0,
            final_position: Some(3),
            total_cars: Some(20),
            raw_archive_hint: Some("sessions/2026-12-28_silverstone_FP2/".to_string()),
        },
        false,
    )
    .unwrap();

    let note1 = append_durable_note(
        &export_root,
        &bono.id,
        "track",
        Some("Silverstone"),
        "银石1号弯重刹容易锁死右前胎，正赛建议把刹车平衡往后调1%",
        &["braking".to_string(), "setup".to_string()],
        false,
    )
    .unwrap();
    assert!(note1.saved);
    assert!(!note1.duplicate);

    // Duplicate note should be deduplicated cleanly.
    let note_dup = append_durable_note(
        &export_root,
        &bono.id,
        "track",
        Some("Silverstone"),
        "银石1号弯重刹容易锁死右前胎，正赛建议把刹车平衡往后调1%",
        &["braking".to_string()],
        false,
    )
    .unwrap();
    assert!(!note_dup.saved);
    assert!(note_dup.duplicate);

    // Verify default persona CANNOT see bono's memories (strict isolation).
    let default_search = execute_race_memory_tool(
        &export_root,
        "default",
        Some("Silverstone"),
        &json!({ "action": "search", "query": "银石 锁死 Soft" }),
        false,
    )
    .unwrap();
    assert_eq!(default_search["hits"].as_array().unwrap().len(), 0);

    // Switch runtime state to `bono` (with persona cards enabled) and query via live HTTP /mcp endpoint.
    cfg.persona_cards_enabled = true;
    cfg.active_persona_id = bono.id.clone();
    let state = Arc::new(Mutex::new(AppState::new(
        tmp_dir.clone(),
        tmp_dir.join("cache"),
        cfg,
    )));
    // Also verify auto-capture on external radio reply writes to bono's weekend log.
    submit_external_radio_reply(
        &state,
        None,
        "mcp:test",
        "Copy, boxing lap 18 for Mediums.".to_string(),
        None,
        None,
        None,
        vec![],
    )
    .unwrap();

    let server = HttpMcpServer::start(Arc::clone(&state));
    let mcp_url = format!("http://127.0.0.1:{free_port}/mcp");
    let deadline = Instant::now() + Duration::from_secs(3);
    let search_resp: Value = loop {
        match ureq::post(&mcp_url)
            .set("Content-Type", "application/json")
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "race_memory",
                    "arguments": {
                        "action": "search",
                        "query": "银石 锁死 刹车平衡",
                        "track": "Silverstone"
                    }
                }
            })) {
            Ok(r) => break r.into_json().unwrap(),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => panic!("MCP search request failed: {e}"),
        }
    };
    assert_eq!(search_resp["result"]["isError"], false);
    let inner_text = search_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let inner_json: Value = serde_json::from_str(inner_text).unwrap();
    let hits = inner_json["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "expected BM25 Chinese hit in bono memory");
    let hit_id = hits[0]["entry_id"].as_str().unwrap().to_string();

    // Progressive step 3: `read` expands the matched entry_id.
    let read_resp: Value = ureq::post(&mcp_url)
        .set("Content-Type", "application/json")
        .send_json(json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "race_memory",
                "arguments": {
                    "action": "read",
                    "entry_id": hit_id
                }
            }
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        read_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("刹车平衡往后调1%")
    );

    // Also verify `f1://memory/index` MCP resource returns bono's index.
    let res_resp: Value = ureq::post(&mcp_url)
        .set("Content-Type", "application/json")
        .send_json(json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "resources/read",
            "params": { "uri": "f1://memory/index" }
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let res_text = res_resp["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(res_text.contains(&bono.id));
    assert!(res_text.contains("track:silverstone"));

    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_llm_api_function_calling_race_memory_and_fallback() {
    use f1_ai_engineer::config::AddonConfig;
    use f1_ai_engineer::llm_client::{MemoryQueryContext, query_engineer_llm_with_memory};
    use f1_ai_engineer::memory::append_durable_note;
    use f1_ai_engineer::tracker::TelemetryTracker;
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let tmp_dir =
        std::env::temp_dir().join(format!("f1_llm_fc_memory_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // Pre-seed Silverstone memory note for active persona.
    append_durable_note(
        &tmp_dir,
        "default",
        "track",
        Some("Silverstone"),
        "FP2 soft tyre wear was 4.9% per lap; target pit lap 17.",
        &["tyre_wear".to_string()],
        true,
    )
    .unwrap();

    // Helper to read one HTTP request body from a raw TcpStream.
    fn read_http_json(stream: &mut std::net::TcpStream) -> Value {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(hend) = header_end
                && buf.len() >= hend + content_len
            {
                break;
            }
        }
        let hend = header_end.unwrap_or(0);
        serde_json::from_slice(&buf[hend..hend + content_len]).unwrap_or_else(|_| json!({}))
    }

    // Scenario A: 2-round Function Calling (round 1 returns tool_call -> round 2 sees tool result & replies).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let round_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&round_counter);
    let server_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_json(&mut stream);
            let round = counter_clone.fetch_add(1, Ordering::SeqCst);
            let resp_body = if round == 0 {
                assert_eq!(req["tools"][0]["function"]["name"], "race_memory");
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_mem_1",
                                "type": "function",
                                "function": {
                                    "name": "race_memory",
                                    "arguments": "{\"action\":\"search\",\"query\":\"FP2 soft wear\",\"track\":\"Silverstone\"}"
                                }
                            }]
                        }
                    }]
                })
            } else {
                // Verify the local Rust tool result was appended as role="tool"
                let msgs = req["messages"].as_array().unwrap();
                let tool_msg = msgs
                    .iter()
                    .find(|m| m["role"] == "tool")
                    .expect("expected tool result message on round 2");
                assert!(
                    tool_msg["content"]
                        .as_str()
                        .unwrap()
                        .contains("4.9% per lap")
                );
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "{\"radio_reply\":\"FP2 soft wear was 4.9% per lap, boxing lap 17.\",\"detailed_notes\":\"Recalled from memory.\",\"memory_note\":{\"target\":\"driver_profile\",\"text\":\"Prefers early undercut at Silverstone\",\"tags\":[\"strategy\"]}}"
                        }
                    }]
                })
            };
            let body_str = resp_body.to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            stream.write_all(http.as_bytes()).unwrap();
        }
    });

    let mut cfg = AddonConfig {
        llm_base_url: format!("http://127.0.0.1:{port}/v1"),
        llm_api_key: "test-key".to_string(),
        engineer_language: "en".to_string(),
        ..Default::default()
    };
    let tracker = TelemetryTracker::new();
    let summary = tracker.build_summary(&cfg, None);
    let mctx = MemoryQueryContext {
        export_root: tmp_dir.clone(),
        persona_id: "default".to_string(),
        current_track: Some("Silverstone".to_string()),
        hot_memory_context: Some("Memory Index: track(Silverstone)=1".to_string()),
        resolved_style_instruction: Some("Speak concisely.".to_string()),
        enable_memory_tool: true,
    };

    let reply = query_engineer_llm_with_memory(
        &cfg,
        "What was my FP2 soft wear?",
        &summary,
        None,
        &[],
        false,
        None,
        Some(&mctx),
    )
    .unwrap();
    server_thread.join().unwrap();
    assert_eq!(round_counter.load(Ordering::SeqCst), 2);
    assert!(reply.radio_reply.contains("4.9% per lap"));
    assert_eq!(reply.memory_note.as_ref().unwrap().target, "driver_profile");

    // Scenario B: Provider rejects `tools` with HTTP 400 -> automatic graceful retry without `tools`.
    let fb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fb_port = fb_listener.local_addr().unwrap().port();
    let fb_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = fb_listener.accept().unwrap();
            let req = read_http_json(&mut stream);
            let http = if req.get("tools").is_some() {
                let err = "{\"error\":\"tools not supported\"}";
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                )
            } else {
                let ok = json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "{\"radio_reply\":\"Fallback reply OK.\",\"detailed_notes\":\"\"}"
                        }
                    }]
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    ok.len(),
                    ok
                )
            };
            stream.write_all(http.as_bytes()).unwrap();
        }
    });

    cfg.llm_base_url = format!("http://127.0.0.1:{fb_port}/v1");
    let fb_reply = query_engineer_llm_with_memory(
        &cfg,
        "Gap ahead?",
        &summary,
        None,
        &[],
        false,
        None,
        Some(&mctx),
    )
    .unwrap();
    fb_thread.join().unwrap();
    assert_eq!(fb_reply.radio_reply, "Fallback reply OK.");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_swofty_launcher_locale_auto_follow_zh_and_en() {
    use std::sync::{Arc, Mutex};

    use f1_ai_engineer::config::EngineerMode;
    use f1_ai_engineer::state::AppState;
    use f1_ai_engineer::swofty_ui::{UiController, build_profile_summary, detect_swofty_ui_is_zh};

    let swofty_root = std::env::temp_dir().join(format!(
        "f1_25_swofty_locale_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let addon_data_dir = swofty_root
        .join("addon-data")
        .join("tasteroid.ai-engineer-telemetry");
    let cache_dir = swofty_root.join("cache");
    std::fs::create_dir_all(&addon_data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    // 1. No Swofty config.json yet -> English default
    assert!(!detect_swofty_ui_is_zh(&addon_data_dir));

    // 2. Swofty Launcher set to Simplified Chinese ("zh-CN")
    let launcher_cfg_path = swofty_root.join("config.json");
    std::fs::write(&launcher_cfg_path, r#"{ "language": "zh-CN" }"#).unwrap();
    assert!(detect_swofty_ui_is_zh(&addon_data_dir));

    let cfg = AddonConfig {
        engineer_mode: EngineerMode::Both,
        persona_cards_enabled: true,
        ..AddonConfig::default()
    };
    let shared = Arc::new(Mutex::new(AppState::new(
        addon_data_dir.clone(),
        cache_dir.clone(),
        cfg,
    )));

    let mut ui = UiController::default();
    // Before first render (default last_rendered_zh=false), language change is detected.
    assert!(ui.check_language_changed(&shared));

    const SWOFTY_ICONS: &[&str] = &[
        "activity",
        "arrow-right-left",
        "chevron-down",
        "chevron-up",
        "circle-alert",
        "circle-check",
        "copy",
        "eraser",
        "folder-open",
        "gamepad",
        "layers",
        "lock",
        "map",
        "package",
        "pencil",
        "play",
        "plus",
        "puzzle",
        "settings",
        "shield-check",
        "trash",
        "upload",
        "calendar",
        "car",
        "clock",
        "cloud-rain",
        "flag",
        "gauge",
        "history",
        "info",
        "refresh",
        "save",
        "search",
        "timer",
        "trending-down",
        "trending-up",
        "triangle-alert",
        "trophy",
        "undo",
        "user",
        "users",
        "wallet",
        "wrench",
        "zap",
    ];
    fn assert_icons_valid(val: &serde_json::Value, ctx: &str) {
        match val {
            serde_json::Value::Object(map) => {
                if let Some(icon) = map.get("icon").and_then(|v| v.as_str()) {
                    assert!(
                        SWOFTY_ICONS.contains(&icon),
                        "{ctx} emitted unsupported Swofty icon '{icon}'"
                    );
                }
                for child in map.values() {
                    assert_icons_valid(child, ctx);
                }
            }
            serde_json::Value::Array(arr) => {
                for child in arr {
                    assert_icons_valid(child, ctx);
                }
            }
            _ => {}
        }
    }

    // Verify all 5 tabs render Simplified Chinese & valid icons
    let expected_zh = [
        ("live", "实时轮胎磨损、胎温与热胎压"),
        ("laps", "尚无已完成圈速"),
        ("radio", "游戏内语音电台与 AI 工程师"),
        ("commands", "AI 赛道工程师 MCP 与实时 MFD 桥接"),
        ("settings", "工程师角色卡与赛事记忆"),
    ];
    for (tab, needle) in expected_zh {
        ui.active_tab = tab.to_string();
        let view = ui.build_view(&shared).unwrap();
        assert_icons_valid(&view, &format!("zh/{tab}"));
        let text = serde_json::to_string(&view).unwrap();
        assert!(
            text.contains(needle),
            "zh/{tab} missing expected localized text '{needle}'"
        );
        assert!(text.contains("实时遥测"));
        assert!(text.contains("设置"));
    }
    assert!(!ui.check_language_changed(&shared));

    // Verify profile summary & action notice in Chinese
    let summary_zh = build_profile_summary(&shared);
    assert_eq!(summary_zh["label"], "AI 赛道工程师");
    let notice_zh = ui
        .handle_event(
            &shared,
            &serde_json::json!({
                "submit": {
                    "form": "settings_form",
                    "values": { "udp_port": 20777 }
                }
            }),
        )
        .unwrap();
    assert_eq!(notice_zh["notice"], "设置已保存。");

    // 3. Switch Swofty Launcher language to a non-Chinese locale ("de") -> auto-switch to English
    std::fs::write(&launcher_cfg_path, r#"{ "language": "de" }"#).unwrap();
    assert!(!detect_swofty_ui_is_zh(&addon_data_dir));
    assert!(ui.check_language_changed(&shared));

    let expected_en = [
        ("live", "Live Tyre Wear, Temps & Hot Pressure"),
        ("laps", "No completed laps yet"),
        ("radio", "In-Game Voice Radio & AI Engineer"),
        ("commands", "AI Race Engineer MCP & Live MFD Bridge"),
        ("settings", "Engineer Persona Cards & Race Memory"),
    ];
    for (tab, needle) in expected_en {
        ui.active_tab = tab.to_string();
        let view = ui.build_view(&shared).unwrap();
        assert_icons_valid(&view, &format!("en/{tab}"));
        let text = serde_json::to_string(&view).unwrap();
        assert!(
            text.contains(needle),
            "en/{tab} missing expected English text '{needle}'"
        );
    }
    assert!(!ui.check_language_changed(&shared));

    let summary_en = build_profile_summary(&shared);
    assert_eq!(summary_en["label"], "AI ENGINEER");
    let notice_en = ui
        .handle_event(
            &shared,
            &serde_json::json!({
                "submit": {
                    "form": "settings_form",
                    "values": { "udp_port": 20777 }
                }
            }),
        )
        .unwrap();
    assert_eq!(notice_en["notice"], "Settings saved.");

    // 4. Switch to "zh-TW" -> also detected as Chinese
    std::fs::write(&launcher_cfg_path, r#"{ "language": "zh-TW" }"#).unwrap();
    assert!(detect_swofty_ui_is_zh(&addon_data_dir));
    assert!(ui.check_language_changed(&shared));

    let _ = std::fs::remove_dir_all(&swofty_root);
}
