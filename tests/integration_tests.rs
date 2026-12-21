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
    PACKET_ID_SESSION, PACKET_ID_SWOFTY_TRACK, decode_packet, header::HEADER_SIZE,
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
    assert_eq!(tools_json["result"]["tools"].as_array().unwrap().len(), 9);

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
