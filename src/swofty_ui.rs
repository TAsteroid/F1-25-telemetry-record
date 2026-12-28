use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde_json::{Value, json};

use crate::agy_cli::{
    check_cli_mcp_status, probe_cli_and_models, register_cli_mcp_and_permissions,
};
use crate::command_bridge::{
    CommandBridge, CommandStatus, DiffCategory, classify_diff_field, poll_pending_command_file,
};
use crate::config::{
    CliProvider, EngineerMode, EngineerStyle, HotlapSelectionMode, SamplingMode, SttProvider,
    TtsProvider,
};
use crate::exporter::{export_telemetry, write_mcp_config_example};
use crate::llm_client::verify_llm_api_and_list_models;
use crate::protocol::types::{
    actual_tyre_compound_name, ers_deploy_mode_name_for_format, forecast_accuracy_name,
    format_lap_time_ms, fuel_mix_name, safety_car_status_name, session_type_name,
    visual_tyre_compound_name, weather_name,
};
use crate::radio_hub::RadioRequestStatus;
use crate::radio_service::submit_radio_question;
use crate::state::AppState;
use crate::voice_io::{
    list_local_tts_voices, start_mic_recording, stop_mic_and_transcribe_detailed,
};

/// UI state owned by the Swofty RPC loop (active tab & last rendered version).
pub struct UiController {
    pub active_tab: String,
    pub last_rendered_version: u64,
}

impl Default for UiController {
    fn default() -> Self {
        Self {
            active_tab: "live".to_string(),
            last_rendered_version: 0,
        }
    }
}

impl UiController {
    pub fn build_view(&mut self, state: &Arc<Mutex<AppState>>) -> Result<Value, String> {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        self.last_rendered_version = guard.ui_version_value();

        let cfg = &guard.config;
        let export_dir = cfg.effective_export_dir(&guard.data_dir);
        let commands_dir = cfg.commands_dir(&guard.data_dir);
        let engine_connected = CommandBridge::is_engine_bridge_connected(&commands_dir);
        let pending_cmds = guard
            .command_bridge
            .commands
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    CommandStatus::StagedManualOrDll | CommandStatus::QueuedForEngineBridge
                )
            })
            .count();

        let is_receiving = guard
            .tracker
            .last_packet_utc
            .is_some_and(|t| Utc::now().signed_duration_since(t).num_seconds() <= 5);

        let udp_pill = if guard.udp_error.is_some() {
            json!({ "text": "UDP Error", "tone": "bad", "dot": true })
        } else if is_receiving {
            json!({
                "text": format!("LIVE · F1 {} (:{})", guard.tracker.udp_format, cfg.udp_port),
                "tone": "good",
                "dot": true
            })
        } else if let Some(port) = guard.udp_bound_port {
            json!({
                "text": format!("LISTENING :{port}"),
                "tone": "accent",
                "dot": true
            })
        } else {
            json!({ "text": "Starting UDP…", "tone": "muted", "dot": true })
        };

        let mcp_pill = if !cfg.mcp_http_enabled {
            json!({ "text": "MCP HTTP Off", "tone": "muted" })
        } else if guard.mcp_error.is_some() {
            json!({ "text": "MCP Port Error", "tone": "bad", "dot": true })
        } else if let Some(port) = guard.mcp_bound_port {
            json!({ "text": format!("MCP :{port}"), "tone": "good", "dot": true })
        } else {
            json!({ "text": "Starting MCP…", "tone": "muted" })
        };

        let track_title = guard.tracker.current_track_display();
        let subtitle_line = match &guard.tracker.session {
            Some(s) => format!(
                "{} · {} · Track {}°C / Air {}°C · {} m",
                session_type_name(s.session_type_id),
                weather_name(s.weather_id),
                s.track_temperature_c,
                s.air_temperature_c,
                s.track_length_m
            ),
            None => format!(
                "Waiting for F1 25 / F1 26 UDP packets on port {} (Sampling: {})",
                cfg.udp_port,
                cfg.sampling_mode.as_str()
            ),
        };

        let mut hero_pills = vec![udp_pill, mcp_pill];
        if let Some(s) = &guard.tracker.session
            && (s.safety_car_status_id == 1 || s.safety_car_status_id == 2)
        {
            hero_pills.push(json!({
                "text": safety_car_status_name(s.safety_car_status_id),
                "tone": "warn",
                "icon": "triangle-alert"
            }));
        }

        let hero = json!({
            "hero": {
                "title": track_title,
                "subtitle": subtitle_line,
                "art": { "monogram": "F1" },
                "pills": hero_pills,
                "facts": [
                    { "label": "Export Dir", "value": export_dir.display().to_string() },
                    { "label": "Sampling", "value": cfg.sampling_mode.as_str() },
                    { "label": "Packets", "value": guard.tracker.packets_received.to_string() },
                    { "label": "Completed Laps", "value": guard.tracker.completed_laps.len().to_string() }
                ],
                "buttons": [
                    { "id": "export_now", "label": "Export Now", "icon": "save", "style": "primary" },
                    { "id": "open_exports", "label": "Open Folder", "icon": "folder-open" },
                    { "id": "clear_session", "label": "Reset Session", "icon": "refresh" }
                ]
            }
        });

        let pending_radio = guard.radio_hub.pending_count();
        let mut tab_items = vec![
            json!({ "id": "live", "label": "Live", "icon": "gauge" }),
            json!({
                "id": "laps",
                "label": "Laps & Hotlap",
                "icon": "timer",
                "badge": guard.tracker.completed_laps.len().to_string()
            }),
            json!({
                "id": "radio",
                "label": "Radio & AI",
                "icon": "activity",
                "badge": pending_radio.to_string()
            }),
            json!({
                "id": "commands",
                "label": "AI Commands",
                "icon": "wrench",
                "badge": pending_cmds.to_string()
            }),
            json!({ "id": "settings", "label": "Settings", "icon": "settings" }),
        ];
        if guard.tracker.completed_laps.is_empty() {
            tab_items[1].as_object_mut().unwrap().remove("badge");
        }
        if pending_radio == 0 {
            tab_items[2].as_object_mut().unwrap().remove("badge");
        }
        if pending_cmds == 0 {
            tab_items[3].as_object_mut().unwrap().remove("badge");
        }

        let tabs = json!({
            "tabs": {
                "id": "page",
                "items": tab_items,
                "active": self.active_tab
            }
        });

        let mut blocks = vec![hero];

        if let Some(err) = &guard.udp_error {
            blocks
                .push(json!({ "text": { "text": format!("UDP warning: {err}"), "tone": "bad" } }));
        }
        if let Some(err) = &guard.mcp_error {
            blocks.push(
                json!({ "text": { "text": format!("MCP HTTP warning: {err}"), "tone": "bad" } }),
            );
        }
        if let Some(err) = &guard.last_export_error {
            blocks.push(
                json!({ "text": { "text": format!("Export warning: {err}"), "tone": "warn" } }),
            );
        }

        blocks.push(tabs);

        match self.active_tab.as_str() {
            "laps" => blocks.extend(build_laps_tab(&guard)),
            "radio" => blocks.extend(build_radio_tab(&guard)),
            "commands" => blocks.extend(build_commands_tab(&guard, engine_connected)),
            "settings" => blocks.extend(build_settings_tab(&guard)),
            _ => blocks.extend(build_live_tab(&guard)),
        }

        let header_subtitle = format!(
            "UDP :{} · {} · {} lap(s)",
            cfg.udp_port,
            cfg.sampling_mode.as_str(),
            guard.tracker.completed_laps.len()
        );

        Ok(json!({
            "subtitle": header_subtitle,
            "tick": true,
            "body": { "blocks": blocks }
        }))
    }

    pub fn handle_event(
        &mut self,
        state: &Arc<Mutex<AppState>>,
        event: &Value,
    ) -> Result<Value, String> {
        if event.get("startup").is_some() {
            return Ok(json!("none"));
        }

        if let Some(tab) = event["tab"]["tab"].as_str() {
            self.active_tab = tab.to_string();
            return Ok(json!("reload"));
        }

        if let Some(picked) = event.get("picked") {
            let id = picked["id"].as_str().unwrap_or_default();
            if id == "pick_export_dir" {
                let paths: Vec<String> =
                    serde_json::from_value(picked["paths"].clone()).unwrap_or_default();
                if let Some(chosen) = paths.into_iter().next() {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.config.custom_export_dir = chosen.trim().to_string();
                    guard.config.sanitize();
                    let cfg = guard.config.clone();
                    let data_dir = guard.data_dir.clone();
                    cfg.save(&data_dir)?;
                    let _ = write_mcp_config_example(&cfg, &data_dir);
                    let commands_dir = cfg.commands_dir(&data_dir);
                    let _ = guard.command_bridge.persist(&commands_dir);
                    guard.bump_ui_version();
                    return Ok(json!({
                        "notice": format!("Telemetry export folder updated to: {}", cfg.effective_export_dir(&data_dir).display())
                    }));
                }
            } else if id == "pick_persona_md" {
                let paths: Vec<String> =
                    serde_json::from_value(picked["paths"].clone()).unwrap_or_default();
                if let Some(chosen) = paths.into_iter().next() {
                    let (export_root, is_en) = {
                        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            guard.config.effective_export_dir(&guard.data_dir),
                            guard.config.engineer_language == "en",
                        )
                    };
                    let imported = crate::memory::import_persona_markdown(
                        &export_root,
                        std::path::Path::new(chosen.trim()),
                        is_en,
                    )?;
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.config.persona_cards_enabled = true;
                    guard.config.active_persona_id = imported.id.clone();
                    guard.config.engineer_style = EngineerStyle::Custom;
                    guard.config.sanitize();
                    let cfg = guard.config.clone();
                    let data_dir = guard.data_dir.clone();
                    cfg.save(&data_dir)?;
                    guard.agy_bridge.reset_session(Arc::clone(state));
                    guard.bump_ui_version();
                    let trunc_note = if imported.truncated {
                        format!(
                            " (capped at {} / {} chars)",
                            crate::memory::MAX_CUSTOM_PERSONA_CHARS,
                            imported.raw_char_count
                        )
                    } else {
                        format!(" ({} chars)", imported.raw_char_count)
                    };
                    return Ok(json!({
                        "notice": format!(
                            "Imported persona '{}' [{}]{trunc_note}, switched Reply Style to Custom, and initialized isolated memory space at {}.",
                            imported.display_name,
                            imported.id,
                            imported.memory_dir.display()
                        )
                    }));
                }
            }
            return Ok(json!("none"));
        }

        if let Some(submit) = event.get("submit") {
            match submit["form"].as_str() {
                Some("settings_form") => return apply_settings_submit(state, &submit["values"]),
                Some("persona_memory_settings_form") => {
                    return apply_persona_memory_settings_submit(state, &submit["values"]);
                }
                Some(
                    "ai_mode_settings_form"
                    | "cli_settings_form"
                    | "api_settings_form"
                    | "voice_io_settings_form"
                    | "ai_voice_settings_form",
                ) => {
                    return apply_ai_voice_settings_submit(state, &submit["values"]);
                }
                Some("auto_strategy_settings_form") => {
                    return apply_auto_strategy_settings_submit(state, &submit["values"]);
                }
                Some("radio_ask_form") => {
                    let prompt = submit["values"]["prompt"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if prompt.is_empty() {
                        return Ok(
                            json!({ "notice": "Please enter a question for the AI Race Engineer." }),
                        );
                    }
                    let rec = submit_radio_question(state, "ui", prompt);
                    return Ok(json!({
                        "notice": format!("Sent radio request {} (status: {:?}).", rec.id, rec.status)
                    }));
                }
                _ => return Ok(json!("none")),
            }
        }

        if let Some(click_id) = event["click"]["id"].as_str() {
            return handle_click(state, click_id);
        }

        Ok(json!("none"))
    }
}

fn build_live_tab(guard: &AppState) -> Vec<Value> {
    let lap_num = guard
        .tracker
        .latest_lap
        .map(|l| {
            if l.car_position > 0 {
                format!("P{} · Lap {}", l.car_position, l.current_lap_num)
            } else {
                format!("Lap {}", l.current_lap_num)
            }
        })
        .unwrap_or_else(|| "No Lap".to_string());
    let cur_time = guard
        .tracker
        .latest_lap
        .map(|l| format_lap_time_ms(l.current_lap_time_ms))
        .unwrap_or_else(|| "--:--.---".to_string());
    let cur_dist = guard
        .tracker
        .latest_lap
        .map(|l| {
            format!(
                "{:.0} m · {} samples",
                l.lap_distance_m.max(0.0),
                guard.tracker.current_trace_samples()
            )
        })
        .unwrap_or_else(|| "Waiting for car on track".to_string());

    let (compound_str, age_hint) = match guard.tracker.latest_status {
        Some(st) => (
            format!(
                "{} ({})",
                actual_tyre_compound_name(st.actual_tyre_compound),
                visual_tyre_compound_name(st.visual_tyre_compound)
            ),
            format!("Age: {} laps", st.tyres_age_laps),
        ),
        None => ("-".to_string(), "No status packet yet".to_string()),
    };

    let (fuel_val, fuel_hint) = match guard.tracker.latest_status {
        Some(st) => (
            format!("{:.1} kg", st.fuel_in_tank_kg),
            format!(
                "{:+.2} laps rem · {}",
                st.fuel_remaining_laps,
                fuel_mix_name(st.fuel_mix)
            ),
        ),
        None => ("-".to_string(), "Fuel telemetry pending".to_string()),
    };

    let (ers_val, ers_progress, ers_hint) = match guard.tracker.latest_status {
        Some(st) => {
            let pct = (st.ers_store_energy_j / 4_000_000.0).clamp(0.0, 1.0);
            let dep_mj = st.ers_deployed_this_lap_j / 1_000_000.0;
            let harv_mj = (st.ers_harvested_mguk_j + st.ers_harvested_mguh_j) / 1_000_000.0;
            (
                format!("{:.0}%", pct * 100.0),
                pct,
                format!(
                    "{} · Dep {:.2} / Harv {:.2} MJ",
                    ers_deploy_mode_name_for_format(st.ers_deploy_mode, guard.tracker.udp_format),
                    dep_mj,
                    harv_mj
                ),
            )
        }
        None => ("-".to_string(), 0.0, "ERS pending".to_string()),
    };

    let tiles = json!({
        "tiles": [
            { "label": lap_num, "value": cur_time, "hint": cur_dist, "icon": "timer" },
            { "label": "Tyre Compound", "value": compound_str, "hint": age_hint, "icon": "car" },
            { "label": "Fuel", "value": fuel_val, "hint": fuel_hint, "icon": "gauge" },
            { "label": "ERS Store", "value": ers_val, "hint": ers_hint, "progress": ers_progress, "tone": "accent", "icon": "zap" }
        ]
    });

    // Four-wheel wear + surface/inner temps + dynamic hot PSI meters
    let wear = guard
        .tracker
        .latest_damage
        .map(|d| d.tyres_wear_pct)
        .unwrap_or([0.0; 4]);
    let surf = guard
        .tracker
        .latest_telemetry
        .map(|t| t.tyres_surface_temperature_c)
        .unwrap_or([0; 4]);
    let inner = guard
        .tracker
        .latest_telemetry
        .map(|t| t.tyres_inner_temperature_c)
        .unwrap_or([0; 4]);
    let psi = guard
        .tracker
        .latest_telemetry
        .map(|t| t.tyres_pressure_psi)
        .unwrap_or([0.0; 4]);
    let wheel_labels = [("FL", 2), ("FR", 3), ("RL", 0), ("RR", 1)];
    let meters: Vec<Value> = wheel_labels
        .iter()
        .map(|(label, idx)| {
            let w = wear[*idx];
            let surf_t = surf[*idx];
            let temp = inner[*idx];
            let p = psi[*idx];
            let tone = if w >= 65.0 || temp >= 108 {
                "bad"
            } else if w >= 40.0 || temp >= 102 {
                "warn"
            } else {
                "good"
            };
            let text = if p.is_finite() && p > 0.0 {
                format!("{w:.1}% · {temp}°C core ({surf_t}°C surf) · {p:.1} PSI")
            } else {
                format!("{w:.1}% wear · {temp}°C core")
            };
            json!({
                "label": format!("{label} Tyre"),
                "value": w,
                "max": 100.0,
                "text": text,
                "tone": tone
            })
        })
        .collect();

    let setup_facts: Vec<Value> = match &guard.tracker.car_setup {
        Some(s) => vec![
            json!({ "label": "Wings (F / R)", "value": format!("{} / {}", s.front_wing, s.rear_wing) }),
            json!({ "label": "Diff (On / Off)", "value": format!("{}% / {}%", s.on_throttle_diff_pct, s.off_throttle_diff_pct) }),
            json!({ "label": "Camber (F / R)", "value": format!("{:.2}° / {:.2}°", s.front_camber, s.rear_camber) }),
            json!({ "label": "Toe (F / R)", "value": format!("{:.2}° / {:.2}°", s.front_toe, s.rear_toe) }),
            json!({ "label": "Suspension (F / R)", "value": format!("{} / {}", s.front_suspension, s.rear_suspension) }),
            json!({ "label": "ARB (F / R)", "value": format!("{} / {}", s.front_anti_roll_bar, s.rear_anti_roll_bar) }),
            json!({ "label": "Ride Height (F / R)", "value": format!("{} / {}", s.front_ride_height, s.rear_ride_height) }),
            json!({ "label": "Brakes (Press / Bias / EB)", "value": format!("{}% / {}% / {}%", s.brake_pressure_pct, s.brake_bias_pct, s.engine_braking_pct) }),
            json!({ "label": "Tyre PSI (FL/FR/RL/RR)", "value": format!("{:.1} / {:.1} / {:.1} / {:.1}", s.tyre_pressure_psi.fl, s.tyre_pressure_psi.fr, s.tyre_pressure_psi.rl, s.tyre_pressure_psi.rr) }),
        ],
        None => vec![json!({
            "label": "Car Setup",
            "value": "Waiting for PacketCarSetupData (enter track or garage in F1 25)"
        })],
    };

    let grid = json!({
        "grid": {
            "columns": [1, 1],
            "blocks": [
                {
                    "card": {
                        "title": "Live Tyre Wear, Temps & Hot Pressure",
                        "blocks": [{ "meters": meters }]
                    }
                },
                {
                    "card": {
                        "title": "Active Car Setup (PacketCarSetupData)",
                        "blocks": [{ "facts": setup_facts }]
                    }
                }
            ]
        }
    });

    let mut out = vec![tiles, grid];

    if let Some(ts) = guard.tracker.build_tyre_sets() {
        let mut set_facts = Vec::new();
        if let Some(fitted) = ts
            .sets
            .iter()
            .find(|s| s.index == ts.fitted_index || s.fitted)
        {
            set_facts.push(json!({
                "label": "Fitted Set",
                "value": format!(
                    "#{} · {} ({}) · {}% wear · {} / {} laps life",
                    fitted.index,
                    fitted.visual_compound,
                    fitted.actual_compound,
                    fitted.wear_pct,
                    fitted.life_span_laps,
                    fitted.usable_life_laps
                )
            }));
        }
        for c in &ts.available_summary {
            let fitted_tag = if c.fitted_count > 0 { " [Fitted]" } else { "" };
            let detail = if c.available_unfitted > 0 {
                let best_wear = c
                    .best_unfitted_wear_pct
                    .map(|w| format!(" · best {w}% wear"))
                    .unwrap_or_default();
                let max_life = c
                    .max_unfitted_life_span_laps
                    .map(|l| format!(" · max {l}L life"))
                    .unwrap_or_default();
                format!(
                    "{} spare ({} fresh / {} used){best_wear}{max_life}{fitted_tag}",
                    c.available_unfitted, c.fresh_unfitted, c.used_unfitted
                )
            } else {
                format!("0 spare{fitted_tag}")
            };
            set_facts.push(json!({
                "label": format!("{} ({})", c.visual_compound, c.actual_compound),
                "value": detail
            }));
        }
        if !set_facts.is_empty() {
            out.push(json!({
                "card": {
                    "title": "Available Tyre Sets (PacketTyreSetsData)",
                    "blocks": [{ "facts": set_facts }]
                }
            }));
        }
    }

    if let Some(d) = guard.tracker.latest_damage {
        let mut fault_flags = Vec::new();
        if d.drs_fault {
            fault_flags.push("DRS FAULT");
        }
        if d.ers_fault {
            fault_flags.push("ERS FAULT");
        }
        if d.engine_blown {
            fault_flags.push("ENGINE BLOWN");
        }
        if d.engine_seized {
            fault_flags.push("ENGINE SEIZED");
        }
        let faults_text = if fault_flags.is_empty() {
            "None (OK)".to_string()
        } else {
            fault_flags.join(" · ")
        };
        let damage_facts = vec![
            json!({
                "label": "Aero (FLW / FRW / RW)",
                "value": format!("{}% / {}% / {}%", d.front_left_wing_damage_pct, d.front_right_wing_damage_pct, d.rear_wing_damage_pct)
            }),
            json!({
                "label": "Body (Floor / Diffuser / Sidepod)",
                "value": format!("{}% / {}% / {}%", d.floor_damage_pct, d.diffuser_damage_pct, d.sidepod_damage_pct)
            }),
            json!({
                "label": "Tyre Damage (FL/FR/RL/RR)",
                "value": format!("{}% / {}% / {}% / {}%", d.tyres_damage_pct[2], d.tyres_damage_pct[3], d.tyres_damage_pct[0], d.tyres_damage_pct[1])
            }),
            json!({
                "label": "Blisters / Brakes (FL/FR/RL/RR)",
                "value": format!(
                    "Blister {}·{}·{}·{}% | Brake {}·{}·{}·{}%",
                    d.tyre_blisters_pct[2], d.tyre_blisters_pct[3], d.tyre_blisters_pct[0], d.tyre_blisters_pct[1],
                    d.brakes_damage_pct[2], d.brakes_damage_pct[3], d.brakes_damage_pct[0], d.brakes_damage_pct[1]
                )
            }),
            json!({
                "label": "System Faults",
                "value": faults_text
            }),
            json!({
                "label": "Gearbox / Engine Dmg",
                "value": format!("GBX {}% · ENG {}%", d.gearbox_damage_pct, d.engine_damage_pct)
            }),
            json!({
                "label": "PU Wear (ICE / MGU-H / MGU-K)",
                "value": format!("{}% / {}% / {}%", d.engine_ice_wear_pct, d.engine_mguh_wear_pct, d.engine_mguk_wear_pct)
            }),
            json!({
                "label": "PU Wear (ES / CE / TC)",
                "value": format!("{}% / {}% / {}%", d.engine_es_wear_pct, d.engine_ce_wear_pct, d.engine_tc_wear_pct)
            }),
        ];
        out.push(json!({
            "card": {
                "title": "Car Damage & Power Unit Durability",
                "blocks": [{ "facts": damage_facts }]
            }
        }));
    }

    if let Some(rp) = guard.tracker.build_race_position() {
        let format_rival_value = |rival: &crate::tracker::RivalGapEntry| -> String {
            let name_prefix = rival
                .driver_name
                .as_deref()
                .map(|n| format!("{n} · "))
                .unwrap_or_default();
            let lap_tag = if rival.laps_delta != 0 {
                format!(" ({:+}L)", rival.laps_delta)
            } else {
                String::new()
            };
            let status_tag = if !rival.result_status.is_empty() && rival.result_status != "Active" {
                format!(" · {}", rival.result_status)
            } else {
                String::new()
            };
            format!(
                "{}{:+.3}s{} · {} (age {}L) · {} · {} stops{}{}",
                name_prefix,
                rival.delta_seconds,
                lap_tag,
                rival.visual_tyre_compound.as_deref().unwrap_or("?"),
                rival.tyres_age_laps.unwrap_or(0),
                rival.pit_status,
                rival.num_pit_stops,
                status_tag,
                if rival.penalties_s > 0 {
                    format!(" · +{}s pen", rival.penalties_s)
                } else {
                    String::new()
                }
            )
        };
        let mut gap_facts = vec![json!({
            "label": "Current Position",
            "value": format!(
                "P{} / {} · Leader +{:.3}s · Stops: {} · Penalties: {}s",
                rp.current_position,
                rp.total_active_cars,
                rp.delta_to_leader_s,
                rp.num_pit_stops,
                rp.penalties_s
            )
        })];
        for rival in rp.cars_ahead.iter().rev() {
            let tm_tag = if rival.is_teammate {
                " ★ Teammate"
            } else {
                ""
            };
            gap_facts.push(json!({
                "label": format!("Ahead P{} ({}){}", rival.position, rival.relative_position, tm_tag),
                "value": format_rival_value(rival)
            }));
        }
        for rival in &rp.cars_behind {
            let tm_tag = if rival.is_teammate {
                " ★ Teammate"
            } else {
                ""
            };
            gap_facts.push(json!({
                "label": format!("Behind P{} (+{}){}", rival.position, rival.relative_position, tm_tag),
                "value": format_rival_value(rival)
            }));
        }
        if let Some(tm) = &rp.teammate {
            let rel_str = if tm.relative_position > 0 {
                format!("+{}", tm.relative_position)
            } else {
                format!("{}", tm.relative_position)
            };
            gap_facts.push(json!({
                "label": format!("Teammate P{} ({})", tm.position, rel_str),
                "value": format_rival_value(tm)
            }));
        }
        out.push(json!({
            "card": {
                "title": format!(
                    "Race Position, Rival Gaps & Teammate (Lap {} Snapshot)",
                    rp.current_lap_num
                ),
                "blocks": [{ "facts": gap_facts }]
            }
        }));
    }

    if let Some(s) = &guard.tracker.session {
        let mut strategy_facts = vec![json!({
            "label": "Safety Car / Track Status",
            "value": format!(
                "{} (SC: {} · VSC: {} · RF: {})",
                safety_car_status_name(s.safety_car_status_id),
                s.num_safety_car_periods,
                s.num_virtual_safety_car_periods,
                s.num_red_flag_periods
            )
        })];

        if s.pit_stop_window_ideal_lap > 0 || s.pit_stop_window_latest_lap > 0 {
            strategy_facts.push(json!({
                "label": "Game Pit Window",
                "value": format!(
                    "Ideal Lap {} · Latest Lap {} · Rejoin P{}",
                    s.pit_stop_window_ideal_lap,
                    s.pit_stop_window_latest_lap,
                    s.pit_stop_rejoin_position
                )
            }));
        }

        let current_sess_forecast: Vec<_> = s
            .weather_forecast
            .iter()
            .filter(|f| f.session_type_id == s.session_type_id)
            .take(6)
            .collect();
        let display_forecast: Vec<_> = if current_sess_forecast.is_empty() {
            s.weather_forecast.iter().take(6).collect()
        } else {
            current_sess_forecast
        };

        if !display_forecast.is_empty() {
            let line = display_forecast
                .iter()
                .map(|f| {
                    format!(
                        "+{}m {} ({}% rain, {}°C)",
                        f.time_offset_min, f.weather, f.rain_percentage, f.track_temperature_c
                    )
                })
                .collect::<Vec<_>>()
                .join("  →  ");
            strategy_facts.push(json!({
                "label": format!("Weather Forecast ({})", forecast_accuracy_name(s.forecast_accuracy_id)),
                "value": line
            }));
        }

        out.push(json!({
            "card": {
                "title": "Race Weather Forecast & Strategy Context",
                "blocks": [{ "facts": strategy_facts }]
            }
        }));
    }

    out
}

fn build_laps_tab(guard: &AppState) -> Vec<Value> {
    if guard.tracker.completed_laps.is_empty() {
        return vec![json!({
            "card": {
                "title": "No completed laps yet",
                "blocks": [
                    { "text": { "text": "Drive a lap in F1 25 with UDP Telemetry enabled (Port 20777, Format 2025 or 2026). Completed laps will automatically appear here and export summary.json + hotlap.csv.", "tone": "muted" } }
                ]
            }
        })];
    }

    let selected_lap_num = guard
        .tracker
        .select_hotlap(guard.config.hotlap_selection)
        .map(|(l, _)| l.summary.lap_number);

    let columns = vec![
        json!({ "key": "lap", "title": "Lap", "sort": true, "width": 64 }),
        json!({ "key": "time", "title": "Lap Time", "sort": true, "width": 105 }),
        json!({ "key": "sectors", "title": "S1 / S2 / S3", "width": 175 }),
        json!({ "key": "compound", "title": "Tyre", "width": 95 }),
        json!({ "key": "wear", "title": "Max ΔWear", "width": 95 }),
        json!({ "key": "temp", "title": "Peak Core", "width": 95 }),
        json!({ "key": "status", "title": "Status", "width": 115 }),
    ];

    let rows: Vec<Value> = guard
        .tracker
        .completed_laps
        .iter()
        .rev()
        .map(|lap| {
            let s = &lap.summary;
            let is_hotlap = selected_lap_num == Some(s.lap_number);
            let max_delta = s
                .tyres
                .wear_delta_pct
                .rl
                .max(s.tyres.wear_delta_pct.rr)
                .max(s.tyres.wear_delta_pct.fl)
                .max(s.tyres.wear_delta_pct.fr);
            let peak_temp = s
                .tyres
                .inner_temp_max_c
                .rl
                .max(s.tyres.inner_temp_max_c.rr)
                .max(s.tyres.inner_temp_max_c.fl)
                .max(s.tyres.inner_temp_max_c.fr);
            let (status_text, status_tone) = if is_hotlap {
                ("HOTLAP CSV", "good")
            } else if !s.valid {
                ("Invalid", "warn")
            } else {
                ("Valid", "muted")
            };

            let sectors_text = format!(
                "{:.2} / {:.2} / {:.2}",
                s.sector1_ms as f64 / 1000.0,
                s.sector2_ms as f64 / 1000.0,
                s.sector3_ms as f64 / 1000.0
            );

            json!({
                "id": format!("lap_{}", s.lap_number),
                "title": format!("Lap {} · {}", s.lap_number, s.lap_time_str),
                "subtitle": format!("{} samples ({})", s.sample_count, s.sampling_mode),
                "cells": [
                    { "text": format!("{}", s.lap_number) },
                    { "text": s.lap_time_str },
                    { "text": sectors_text, "tone": "muted" },
                    { "text": format!("{} ({}L)", s.tyres.actual_compound, s.tyres.age_laps) },
                    { "text": format!("+{max_delta:.2}%") },
                    { "text": format!("{peak_temp}°C") },
                    { "text": status_text, "tone": status_tone, "pill": true }
                ],
                "detail": [
                    {
                        "stats": [
                            { "label": "Lap Time", "value": s.lap_time_str },
                            { "label": "Samples", "value": format!("{} ({})", s.sample_count, s.sampling_mode) }
                        ]
                    },
                    {
                        "facts": [
                            { "label": "Valid Lap", "value": if s.valid { "Yes" } else { "No (Invalidated)" } },
                            { "label": "Wear End (FL/FR/RL/RR)", "value": format!("{:.1}% / {:.1}% / {:.1}% / {:.1}%", s.tyres.wear_end_pct.fl, s.tyres.wear_end_pct.fr, s.tyres.wear_end_pct.rl, s.tyres.wear_end_pct.rr) },
                            { "label": "Wear Delta (FL/FR/RL/RR)", "value": format!("+{:.2}% / +{:.2}% / +{:.2}% / +{:.2}%", s.tyres.wear_delta_pct.fl, s.tyres.wear_delta_pct.fr, s.tyres.wear_delta_pct.rl, s.tyres.wear_delta_pct.rr) },
                            { "label": "Core Max (FL/FR/RL/RR)", "value": format!("{}°C / {}°C / {}°C / {}°C", s.tyres.inner_temp_max_c.fl, s.tyres.inner_temp_max_c.fr, s.tyres.inner_temp_max_c.rl, s.tyres.inner_temp_max_c.rr) },
                            { "label": "Core Avg (FL/FR/RL/RR)", "value": format!("{:.1}°C / {:.1}°C / {:.1}°C / {:.1}°C", s.tyres.inner_temp_avg_c.fl, s.tyres.inner_temp_avg_c.fr, s.tyres.inner_temp_avg_c.rl, s.tyres.inner_temp_avg_c.rr) },
                            { "label": "Fuel", "value": format!("{:.2} kg ({:+.2} laps) · {} · Used {:.2} kg", s.strategy.fuel_in_tank_kg, s.strategy.fuel_remaining_laps, if s.strategy.fuel_mix.is_empty() { "-" } else { s.strategy.fuel_mix.as_str() }, s.strategy.fuel_used_kg) },
                            { "label": "ERS", "value": format!("{:.1}% ({}) · Dep {:.2} / Harv {:.2} / Net {:+.2} MJ (N:{:.0}% M:{:.0}% H:{:.0}% O:{:.0}%)", s.strategy.ers_store_pct, s.strategy.ers_deploy_mode, s.strategy.ers_deployed_mj, s.strategy.ers_harvested_total_mj, s.strategy.ers_net_energy_mj, s.strategy.ers_deploy_mode_pct.none, s.strategy.ers_deploy_mode_pct.medium, s.strategy.ers_deploy_mode_pct.hotlap, s.strategy.ers_deploy_mode_pct.overtake) }
                        ]
                    },
                    {
                        "buttons": [
                            {
                                "id": format!("select_lap:{}", s.lap_number),
                                "label": "Export This Lap as hotlap.csv",
                                "icon": "save",
                                "style": "primary"
                            }
                        ]
                    }
                ]
            })
        })
        .collect();

    vec![json!({
        "table": {
            "id": "laps_table",
            "columns": columns,
            "rows": rows,
            "compact": true
        }
    })]
}

fn build_commands_tab(guard: &AppState, engine_connected: bool) -> Vec<Value> {
    let engine_connected = engine_connected || guard.radio_hub.is_dll_connected();
    let export_dir = guard.config.effective_export_dir(&guard.data_dir);
    let mcp_url = format!("http://127.0.0.1:{}/mcp", guard.config.mcp_http_port);
    let pending_file = export_dir.join("commands").join("pending_setup.json");

    let bridge_card = json!({
        "card": {
            "title": "AI Race Engineer MCP & Live MFD Bridge",
            "pills": [
                if engine_connected {
                    json!({ "text": "Native DLL Live MFD Connected", "tone": "good", "dot": true })
                } else {
                    json!({ "text": "Staging Mode (Start F1 25 via Swofty for Live MFD)", "tone": "accent", "dot": true })
                }
            ],
            "blocks": [
                {
                    "facts": [
                        { "label": "Streamable HTTP MCP", "value": mcp_url },
                        { "label": "Live In-Game MFD Tools", "value": "execute_mfd_command · reply_to_radio · propose_setup_change" },
                        { "label": "File Command Inbox", "value": pending_file.display().to_string() },
                        { "label": "Engine Bridge Queue", "value": export_dir.join("commands").join("command_queue.json").display().to_string() }
                    ]
                },
                {
                    "buttons": [
                        { "id": "write_mcp_config", "label": "Generate mcp_config.example.json", "icon": "save" },
                        { "id": "reload_pending_file", "label": "Reload pending_setup.json", "icon": "refresh" },
                        { "id": "mark_all_applied", "label": "Mark All Applied", "icon": "circle-check" },
                        { "id": "clear_commands", "label": "Clear Queue", "icon": "trash" }
                    ]
                }
            ]
        }
    });

    if guard.command_bridge.commands.is_empty() {
        return vec![
            bridge_card,
            json!({
                "card": {
                    "title": "No AI setup or MFD commands yet",
                    "blocks": [{
                        "text": {
                            "text": "Ask your AI Race Engineer (Antigravity MCP or DeepSeek Radio) to call `execute_mfd_command` / `propose_setup_change` or drop a JSON patch into commands/pending_setup.json. Live MFD/pit actions execute directly in F1 25; garage setup diffs appear here.",
                            "tone": "muted"
                        }
                    }]
                }
            }),
        ];
    }

    let columns = vec![
        json!({ "key": "id", "title": "Command ID", "width": 150 }),
        json!({ "key": "mode", "title": "Apply Mode", "width": 130 }),
        json!({ "key": "changes", "title": "Diff Summary" }),
        json!({ "key": "status", "title": "Status", "width": 130 }),
    ];

    let rows: Vec<Value> = guard
        .command_bridge
        .commands
        .iter()
        .rev()
        .map(|cmd| {
            let (st_text, st_tone) = match cmd.status {
                CommandStatus::StagedManualOrDll => ("Staged", "accent"),
                CommandStatus::QueuedForEngineBridge => ("Queued (DLL)", "good"),
                CommandStatus::Applied => ("Applied", "muted"),
                CommandStatus::Rejected => ("Rejected", "bad"),
            };

            let summary_diff = if !cmd.validation_errors.is_empty() {
                cmd.validation_errors.join("; ")
            } else if cmd.diffs.is_empty() {
                cmd.reason.clone()
            } else {
                cmd.diffs
                    .iter()
                    .take(4)
                    .map(|d| format!("{}: {}→{} ({})", d.field, d.current_value, d.proposed_value, d.delta))
                    .collect::<Vec<_>>()
                    .join(" · ")
            };

            let mut live_diff_facts: Vec<Value> = Vec::new();
            let mut garage_diff_facts: Vec<Value> = Vec::new();
            let mut advisory_diff_facts: Vec<Value> = Vec::new();
            for d in &cmd.diffs {
                let fact = json!({
                    "label": d.field,
                    "value": format!("{} -> {} ({})", d.current_value, d.proposed_value, d.delta)
                });
                match classify_diff_field(&d.field, &cmd.apply_mode) {
                    DiffCategory::LiveMfdOrPit => live_diff_facts.push(fact),
                    DiffCategory::GarageManual => garage_diff_facts.push(fact),
                    DiffCategory::Advisory => advisory_diff_facts.push(fact),
                }
            }

            let mut detail_blocks = vec![
                json!({
                    "facts": [
                        { "label": "Source", "value": cmd.source },
                        { "label": "Apply Mode", "value": cmd.apply_mode },
                        { "label": "Reason", "value": if cmd.reason.is_empty() { "-" } else { &cmd.reason } }
                    ]
                }),
            ];
            if !cmd.validation_errors.is_empty() {
                detail_blocks.push(json!({
                    "text": { "text": format!("Validation errors: {}", cmd.validation_errors.join(" | ")), "tone": "bad" }
                }));
            }
            if !cmd.execution_results.is_empty() {
                let has_warning = cmd.execution_results.iter().any(|line| {
                    let low = line.to_ascii_lowercase();
                    low.contains("not active")
                        || low.contains("unavailable")
                        || low.contains("failed")
                });
                let log_tone = if has_warning { "warn" } else { "good" };
                detail_blocks.push(json!({ "label": "IN-GAME EXECUTION LOG" }));
                detail_blocks.push(json!({
                    "text": { "text": cmd.execution_results.join("\n"), "tone": log_tone }
                }));
            }
            if !live_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": "LIVE MFD / PIT STOP (AUTO-EXECUTED IN-GAME)" }));
                detail_blocks.push(json!({ "facts": live_diff_facts }));
            }
            if !garage_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": "GARAGE SETUP (MANUAL IN CAR SETUP SCREEN)" }));
                detail_blocks.push(json!({ "facts": garage_diff_facts }));
            }
            if !advisory_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": "DRIVER WHEEL / ADVISORY" }));
                detail_blocks.push(json!({ "facts": advisory_diff_facts }));
            }
            if matches!(
                cmd.status,
                CommandStatus::StagedManualOrDll | CommandStatus::QueuedForEngineBridge
            ) {
                if !garage_diff_facts.is_empty() {
                    detail_blocks.push(json!({
                        "text": {
                            "text": "Garage Car Setup sliders cannot be auto-written into F1 25's Car Setup menu — apply the Garage Setup values manually in the garage, then click Mark as Applied.",
                            "tone": "warn"
                        }
                    }));
                }
                detail_blocks.push(json!({
                    "buttons": [{
                        "id": format!("apply_cmd:{}", cmd.command_id),
                        "label": "Mark as Applied",
                        "icon": "circle-check",
                        "style": "primary"
                    }]
                }));
            }

            json!({
                "id": cmd.command_id,
                "title": cmd.command_id,
                "subtitle": cmd.reason,
                "cells": [
                    { "text": cmd.command_id },
                    { "text": cmd.apply_mode, "tone": "muted" },
                    { "text": summary_diff },
                    { "text": st_text, "tone": st_tone, "pill": true }
                ],
                "detail": detail_blocks
            })
        })
        .collect();

    vec![
        bridge_card,
        json!({
            "table": {
                "id": "commands_table",
                "columns": columns,
                "rows": rows,
                "compact": true
            }
        }),
    ]
}

fn build_settings_tab(guard: &AppState) -> Vec<Value> {
    let cfg = &guard.config;
    let effective_dir = cfg.effective_export_dir(&guard.data_dir);

    let folder_card = json!({
        "card": {
            "title": "Telemetry Storage Location",
            "blocks": [
                {
                    "facts": [
                        { "label": "Active Export Folder", "value": effective_dir.display().to_string() },
                        { "label": "Latest Files", "value": "latest/summary.json & latest/hotlap.csv" }
                    ]
                },
                {
                    "buttons": [
                        {
                            "id": "pick_export_dir",
                            "label": "Choose Folder…",
                            "icon": "folder-open",
                            "style": "primary",
                            "kind": {
                                "pick": {
                                    "title": "Select telemetry export folder",
                                    "extensions": [],
                                    "folders": true,
                                    "multiple": false
                                }
                            }
                        },
                        {
                            "id": "reset_export_dir",
                            "label": "Use Default Folder",
                            "icon": "undo"
                        },
                        {
                            "id": "open_exports",
                            "label": "Open in Explorer",
                            "icon": "folder-open"
                        }
                    ]
                }
            ]
        }
    });

    let form = json!({
        "card": {
            "title": "Capture, Sampling & MCP Server Settings",
            "blocks": [{
                "form": {
                    "id": "settings_form",
                    "columns": 2,
                    "apply": "Save Settings",
                    "fields": [
                        {
                            "number": {
                                "id": "udp_port",
                                "label": "F1 25 UDP Port",
                                "value": cfg.udp_port,
                                "min": 1024,
                                "max": 65535,
                                "step": 1,
                                "help": "Match Telemetry Settings -> UDP Port in F1 25 (default 20777)."
                            }
                        },
                        {
                            "select": {
                                "id": "sampling_mode",
                                "label": "Hotlap Sampling Rate",
                                "value": cfg.sampling_mode.as_str(),
                                "options": [
                                    { "value": "5hz", "label": SamplingMode::Hz5.label() },
                                    { "value": "10hz", "label": SamplingMode::Hz10.label() },
                                    { "value": "distance_12m", "label": SamplingMode::Distance12m.label() },
                                    { "value": "distance_15m", "label": SamplingMode::Distance15m.label() }
                                ],
                                "help": "Controls row density of hotlap.csv (default: 5 Hz)."
                            }
                        },
                        {
                            "number": {
                                "id": "recent_laps_window",
                                "label": "Recent Laps in summary.json",
                                "value": cfg.recent_laps_window,
                                "min": 1,
                                "max": 20,
                                "step": 1,
                                "unit": "laps",
                                "help": "How many recent completed laps to include in summary.json (recommended 3-5)."
                            }
                        },
                        {
                            "select": {
                                "id": "hotlap_selection",
                                "label": "Auto hotlap.csv Selection",
                                "value": cfg.hotlap_selection.as_str(),
                                "options": [
                                    { "value": "fastest_valid", "label": "Fastest Valid Lap (fallback: latest)" },
                                    { "value": "latest_completed", "label": "Latest Completed Lap" }
                                ]
                            }
                        },
                        {
                            "text": {
                                "id": "custom_export_dir",
                                "label": "Custom Export Directory Path",
                                "value": cfg.custom_export_dir,
                                "placeholder": "Leave empty for Swofty default exports folder",
                                "help": "You can also pick a folder using the Choose Folder button above."
                            }
                        },
                        {
                            "text": {
                                "id": "udp_forward_addr",
                                "label": "Optional UDP Forward Target",
                                "value": cfg.udp_forward_addr,
                                "placeholder": "e.g. 127.0.0.1:20778 (blank = disabled)",
                                "help": "Forward raw UDP packets to SimHub or another dashboard app."
                            }
                        },
                        {
                            "toggle": {
                                "id": "mcp_http_enabled",
                                "label": "Enable Built-in MCP Server (127.0.0.1)",
                                "value": cfg.mcp_http_enabled,
                                "help": "Exposes Streamable HTTP MCP at /mcp and REST /api/v1/* on localhost."
                            }
                        },
                        {
                            "number": {
                                "id": "mcp_http_port",
                                "label": "MCP / Local API Port",
                                "value": cfg.mcp_http_port,
                                "min": 1024,
                                "max": 65535,
                                "step": 1,
                                "help": "Default 20779 -> http://127.0.0.1:20779/mcp"
                            }
                        },
                        {
                            "toggle": {
                                "id": "save_per_lap_csv",
                                "label": "Archive Individual Per-Lap CSVs",
                                "value": cfg.save_per_lap_csv,
                                "help": "Also save sessions/<session>/laps/lap_XX.csv for every completed lap."
                            }
                        },
                        {
                            "toggle": {
                                "id": "watch_command_file",
                                "label": "Watch commands/pending_setup.json",
                                "value": cfg.watch_command_file,
                                "help": "Automatically ingest and validate AI setup JSON files dropped into commands/."
                            }
                        }
                    ]
                }
            }]
        }
    });

    let ai_mode_card = json!({
        "card": {
            "title": "AI Race Engineer — Mode, Language & Reply Style",
            "blocks": [{
                "form": {
                    "id": "ai_mode_settings_form",
                    "columns": 2,
                    "apply": "Save Mode & Style",
                    "fields": [
                        {
                            "select": {
                                "id": "engineer_mode",
                                "label": "AI Engineer Mode",
                                "value": cfg.engineer_mode.as_str(),
                                "options": [
                                    { "value": "antigravity_cli", "label": EngineerMode::AntigravityCli.label() },
                                    { "value": "deepseek_api", "label": EngineerMode::DeepseekApi.label() },
                                    { "value": "mcp_only", "label": EngineerMode::McpOnly.label() },
                                    { "value": "both", "label": EngineerMode::Both.label() }
                                ],
                                "help": "Pick your backend and click Save — only matching configuration cards will be shown below."
                            }
                        },
                        {
                            "select": {
                                "id": "engineer_language",
                                "label": "Radio Reply Language",
                                "value": cfg.engineer_language,
                                "options": [
                                    { "value": "zh", "label": "中文 (Chinese)" },
                                    { "value": "en", "label": "English" }
                                ]
                            }
                        },
                        {
                            "select": {
                                "id": "engineer_style",
                                "label": "Radio Reply Style",
                                "value": cfg.engineer_style.as_str(),
                                "options": [
                                    { "value": "terse", "label": EngineerStyle::Terse.label() },
                                    { "value": "technical", "label": EngineerStyle::Technical.label() },
                                    { "value": "friendly", "label": EngineerStyle::Friendly.label() },
                                    { "value": "custom", "label": EngineerStyle::Custom.label() }
                                ],
                                "help": "Controls response length and tone across CLI, LLM API, and MCP. TTS speaks full reply; game subtitles auto-cap at 240B."
                            }
                        },
                        {
                            "text": {
                                "id": "engineer_custom_style_prompt",
                                "label": "Custom Style / Persona Note (Optional)",
                                "value": cfg.engineer_custom_style_prompt,
                                "placeholder": "e.g. Call me Boss; always report gap to car ahead & tyre core temps.",
                                "help": "Appended to presets or persona.md, or used as the full style in Custom mode (max 8000 chars). For multi-line character cards, use Import Persona (.md) below."
                            }
                        }
                    ]
                }
            }]
        }
    });

    let personas = crate::memory::list_personas(&effective_dir);
    let effective_pid = cfg.effective_persona_id();
    let active_persona = personas
        .iter()
        .find(|p| p.id == effective_pid)
        .or_else(|| personas.first());
    let persona_options: Vec<Value> = personas
        .iter()
        .map(|p| {
            let label = if p.id == crate::memory::DEFAULT_PERSONA_ID {
                format!("{} (default)", p.display_name)
            } else {
                format!(
                    "{} [{}] · {} mem",
                    p.display_name, p.id, p.memory_stats.total_entries
                )
            };
            json!({ "value": p.id, "label": label })
        })
        .collect();

    let (persona_pill, persona_file_fact, memory_fact) = if let Some(ap) = active_persona {
        let pill = if !cfg.persona_cards_enabled {
            json!({
                "text": if cfg.race_memory_enabled {
                    "Classic Style · Memory ON"
                } else {
                    "Classic Style Mode"
                },
                "tone": "accent"
            })
        } else if ap.truncated {
            json!({
                "text": format!("Truncated · {}/{} chars", ap.effective_char_count, crate::memory::MAX_CUSTOM_PERSONA_CHARS),
                "tone": "warn",
                "dot": true
            })
        } else if ap.has_persona_file {
            json!({
                "text": format!("{} · {} chars", ap.display_name, ap.effective_char_count),
                "tone": "good",
                "dot": true
            })
        } else {
            json!({
                "text": format!("{} (Built-in)", ap.display_name),
                "tone": "accent"
            })
        };
        let file_summary = if ap.has_persona_file {
            format!(
                "{} ({} / {} chars{})",
                ap.persona_path.display(),
                ap.effective_char_count,
                crate::memory::MAX_CUSTOM_PERSONA_CHARS,
                if ap.truncated {
                    format!(", raw {} truncated", ap.raw_char_count)
                } else {
                    String::new()
                }
            )
        } else {
            format!(
                "No persona.md yet — click Edit Persona (.md) to create template at {}",
                ap.persona_path.display()
            )
        };
        let mem_summary = format!(
            "{} · Driver: {} · Tracks: {} ({} entries) · Weekends: {} ({} entries) · {}",
            if cfg.race_memory_enabled {
                "Enabled"
            } else {
                "Disabled"
            },
            ap.memory_stats.driver_notes,
            ap.memory_stats.track_files,
            ap.memory_stats.track_entries,
            ap.memory_stats.weekend_files,
            ap.memory_stats.weekend_entries,
            ap.memory_dir.display()
        );
        (pill, file_summary, mem_summary)
    } else {
        (
            json!({ "text": "Classic Style Mode", "tone": "accent" }),
            "Default persona".to_string(),
            "No memory entries yet".to_string(),
        )
    };

    let mut persona_facts = Vec::new();
    if cfg.persona_cards_enabled {
        persona_facts.push(json!({ "label": "Active Persona Card", "value": persona_file_fact }));
    }
    persona_facts.push(json!({ "label": "Race Memory Space", "value": memory_fact }));

    let mut persona_form_fields = vec![json!({
        "toggle": {
            "id": "persona_cards_enabled",
            "label": "Enable Engineer Persona Cards (.md)",
            "value": cfg.persona_cards_enabled,
            "help": "OFF (default): uses classic Reply Style + inline prompt above. ON: enables multi-persona .md character cards (max 8,000 chars) with isolated per-persona memory spaces."
        }
    })];
    if cfg.persona_cards_enabled {
        persona_form_fields.push(json!({
            "select": {
                "id": "active_persona_id",
                "label": "Active Engineer Persona",
                "value": cfg.active_persona_id,
                "options": persona_options,
                "help": "Each persona has its own persona.md (max 8,000 chars) and isolated memory/ folder. Switching personas resets the active CLI thread."
            }
        }));
    }
    persona_form_fields.push(json!({
        "toggle": {
            "id": "race_memory_enabled",
            "label": "Enable On-Demand Race Memory",
            "value": cfg.race_memory_enabled,
            "help": "Exposes the `race_memory` tool to both CLI+MCP and API (Function Calling) so the engineer recalls past sessions, setups, and notes on demand."
        }
    }));
    persona_form_fields.push(json!({
        "toggle": {
            "id": "race_memory_auto_capture",
            "label": "Auto-Record Session Summaries & Radio Logs",
            "value": cfg.race_memory_auto_capture,
            "help": "Automatically appends compact Markdown session summaries (0 LLM cost) and radio/MFD logs into memory."
        }
    }));

    let mut persona_buttons = Vec::new();
    if cfg.persona_cards_enabled {
        persona_buttons.push(json!({
            "id": "pick_persona_md",
            "label": "Import Persona (.md)…",
            "icon": "upload",
            "style": "primary",
            "kind": {
                "pick": {
                    "title": "Import Engineer Persona Markdown (.md / .txt)",
                    "extensions": ["md", "markdown", "txt"],
                    "folders": false,
                    "multiple": false
                }
            }
        }));
        persona_buttons.push(json!({
            "id": "open_persona_file",
            "label": "Edit Persona (.md)",
            "icon": "pencil"
        }));
    }
    persona_buttons.push(json!({
        "id": "open_persona_memory_dir",
        "label": "Open Memory Folder",
        "icon": "folder-open"
    }));
    if cfg.persona_cards_enabled {
        persona_buttons.push(json!({
            "id": "reload_persona_md",
            "label": "Reload Persona",
            "icon": "refresh"
        }));
    }
    persona_buttons.push(json!({
        "id": "archive_weekend_memory",
        "label": "Archive Weekend Log",
        "icon": "eraser"
    }));
    if cfg.persona_cards_enabled && cfg.active_persona_id != crate::memory::DEFAULT_PERSONA_ID {
        persona_buttons.push(json!({
            "id": "delete_active_persona",
            "label": "Delete Persona (Recycle Bin)",
            "icon": "trash"
        }));
    }

    let persona_memory_card = json!({
        "card": {
            "title": "Engineer Persona Cards & Race Memory",
            "pill": persona_pill,
            "blocks": [
                {
                    "facts": persona_facts
                },
                {
                    "form": {
                        "id": "persona_memory_settings_form",
                        "columns": 2,
                        "apply": "Save Persona & Memory",
                        "fields": persona_form_fields
                    }
                },
                {
                    "buttons": persona_buttons
                }
            ]
        }
    });

    let mut cards = vec![folder_card, form, ai_mode_card, persona_memory_card];

    // Conditional Card A: CLI Agent Settings (Antigravity / Claude Code / OpenAI Codex / Gemini CLI).
    if cfg.engineer_mode.uses_agy_cli() {
        let cli_pill = if let Some(probe) = &guard.cli_probe {
            json!({
                "text": format!("Verified · {} model(s)", probe.models.len()),
                "tone": "good",
                "dot": true
            })
        } else if guard.cli_probe_error.is_some() {
            json!({ "text": "CLI Check Failed", "tone": "bad", "dot": true })
        } else {
            json!({ "text": "Click Detect CLI & Fetch Models", "tone": "accent" })
        };

        let mcp_pill = if let Some(mcp_st) = &guard.cli_mcp_status {
            if mcp_st.mcp_registered && mcp_st.url_matches && mcp_st.permissions_allowed {
                json!({ "text": "MCP Ready", "tone": "good", "dot": true })
            } else if mcp_st.mcp_registered {
                json!({ "text": "MCP Partial", "tone": "warn", "dot": true })
            } else {
                json!({ "text": "MCP Not Registered", "tone": "warn" })
            }
        } else {
            json!({ "text": "MCP Unchecked", "tone": "accent" })
        };

        let mut cli_blocks: Vec<Value> = Vec::new();
        let mut cli_facts: Vec<Value> = Vec::new();
        if let Some(probe) = &guard.cli_probe {
            cli_facts
                .push(json!({ "label": "Detected Executable", "value": probe.executable_path }));
            cli_facts.push(json!({ "label": "CLI Version", "value": probe.version }));
        }
        if let Some(mcp_st) = &guard.cli_mcp_status {
            cli_facts.push(json!({
                "label": "MCP Registration & Permissions",
                "value": mcp_st.summary
            }));
        }
        if let Some(err) = &guard.cli_mcp_error {
            cli_facts.push(json!({ "label": "Last MCP Setup Error", "value": err }));
        }
        if let Some(err) = &guard.cli_probe_error {
            cli_facts.push(json!({ "label": "Last Verification Error", "value": err }));
        }
        if !cli_facts.is_empty() {
            cli_blocks.push(json!({ "facts": cli_facts }));
        }

        cli_blocks.push(json!({
            "buttons": [
                {
                    "id": "verify_cli_models",
                    "label": "Detect CLI & Fetch Models",
                    "icon": "search",
                    "style": "primary"
                },
                {
                    "id": "register_cli_mcp",
                    "label": "Auto-Register MCP & Permissions",
                    "icon": "shield-check"
                },
                {
                    "id": "reset_agy_session",
                    "label": "Reset CLI Race Session",
                    "icon": "refresh"
                },
                {
                    "id": "write_mcp_config",
                    "label": "Generate MCP Setup Guide",
                    "icon": "save"
                }
            ]
        }));

        let mut cli_model_options = vec![json!({
            "value": "",
            "label": if guard.cli_probe.is_some() {
                "CLI Default Model"
            } else {
                "CLI Default (click 'Detect CLI & Fetch Models' above to load list)"
            }
        })];
        let mut has_current_cli_model = cfg.agy_model.is_empty();
        if let Some(probe) = &guard.cli_probe {
            for m in &probe.models {
                if m.id == cfg.agy_model {
                    has_current_cli_model = true;
                }
                cli_model_options.push(json!({
                    "value": m.id,
                    "label": m.label
                }));
            }
        }
        if !has_current_cli_model {
            cli_model_options.push(json!({
                "value": cfg.agy_model,
                "label": format!("{} (Saved)", cfg.agy_model)
            }));
        }

        let provider_options: Vec<Value> = CliProvider::ALL
            .iter()
            .map(|p| json!({ "value": p.as_str(), "label": p.label() }))
            .collect();

        cli_blocks.push(json!({
            "form": {
                "id": "cli_settings_form",
                "columns": 2,
                "apply": "Save CLI Settings",
                "fields": [
                    {
                        "select": {
                            "id": "cli_provider",
                            "label": "CLI Agent Provider",
                            "value": cfg.cli_provider.as_str(),
                            "options": provider_options,
                            "help": "Choose your installed CLI agent (Antigravity, Claude Code, Codex, or Gemini CLI). Save after switching, then click Detect CLI & Auto-Register MCP."
                        }
                    },
                    {
                        "text": {
                            "id": "agy_cli_path",
                            "label": "CLI Executable Path",
                            "value": cfg.agy_cli_path,
                            "placeholder": format!("{} (auto-filled when you click Detect CLI)", cfg.cli_provider.default_executable()),
                            "help": "Auto-detects PATH and standard Windows/Unix install folders when verified."
                        }
                    },
                    {
                        "select": {
                            "id": "agy_model",
                            "label": "CLI Model",
                            "value": cfg.agy_model,
                            "options": cli_model_options,
                            "help": "Click 'Detect CLI & Fetch Models' above to populate available models. Fast low-effort models minimize radio latency."
                        }
                    },
                    {
                        "select": {
                            "id": "agy_effort",
                            "label": "CLI Reasoning Effort",
                            "value": cfg.agy_effort,
                            "options": [
                                { "value": "", "label": "CLI Default (Recommended when model already includes -low/-medium/-high)" },
                                { "value": "low", "label": "Low (Fastest Pit-Wall Radio)" },
                                { "value": "medium", "label": "Medium (Balanced)" },
                                { "value": "high", "label": "High (Deep Strategy)" }
                            ]
                        }
                    },
                    {
                        "text": {
                            "id": "agy_mcp_server_name",
                            "label": "MCP Server ID",
                            "value": cfg.agy_mcp_server_name,
                            "placeholder": "f1-25-ai-engineer",
                            "help": format!("Config target: {}. Use 'Auto-Register MCP & Permissions' above to set up automatically.", cfg.cli_provider.mcp_config_hint())
                        }
                    },
                    {
                        "toggle": {
                            "id": "agy_skip_permissions",
                            "label": "CLI Skip Permissions / YOLO Mode",
                            "value": cfg.agy_skip_permissions,
                            "help": "Off by default (recommended: use 'Auto-Register MCP & Permissions' above for scoped MCP-only allow rules)."
                        }
                    }
                ]
            }
        }));

        cards.push(json!({
            "card": {
                "title": format!("CLI Agent Settings ({})", cfg.cli_provider.label()),
                "pills": [cli_pill, mcp_pill],
                "blocks": cli_blocks
            }
        }));
    }

    // Conditional Card B: OpenAI-Compatible / DeepSeek API Settings.
    if cfg.engineer_mode.uses_llm() {
        let api_pill = if let Some(verify) = &guard.api_verify {
            json!({
                "text": format!("Verified · {} model(s)", verify.models.len()),
                "tone": "good",
                "dot": true
            })
        } else if guard.api_verify_error.is_some() {
            json!({ "text": "API Check Failed", "tone": "bad", "dot": true })
        } else if cfg.llm_api_key.is_empty() {
            json!({ "text": "API Key Not Set", "tone": "warn" })
        } else {
            json!({ "text": "Ready to Verify", "tone": "accent" })
        };

        let mut api_blocks: Vec<Value> = Vec::new();
        let mut api_facts: Vec<Value> = Vec::new();
        if let Some(verify) = &guard.api_verify {
            api_facts.push(json!({
                "label": "Verified Endpoint",
                "value": format!("{} ({} models)", verify.base_url, verify.models.len())
            }));
        }
        if let Some(err) = &guard.api_verify_error {
            api_facts.push(json!({ "label": "Last API Verification Error", "value": err }));
        }
        if !api_facts.is_empty() {
            api_blocks.push(json!({ "facts": api_facts }));
        }

        api_blocks.push(json!({
            "buttons": [
                {
                    "id": "verify_llm_api",
                    "label": "Verify API & Fetch Models",
                    "icon": "search",
                    "style": "primary"
                }
            ]
        }));

        let llm_model_field = if let Some(verify) = &guard.api_verify
            && !verify.models.is_empty()
        {
            let mut opts = Vec::new();
            let mut found_saved = false;
            for m in &verify.models {
                if m == &cfg.llm_model {
                    found_saved = true;
                }
                opts.push(json!({ "value": m, "label": m }));
            }
            if !found_saved && !cfg.llm_model.is_empty() {
                opts.insert(
                    0,
                    json!({
                        "value": cfg.llm_model,
                        "label": format!("{} (Saved)", cfg.llm_model)
                    }),
                );
            }
            json!({
                "select": {
                    "id": "llm_model",
                    "label": "LLM Model",
                    "value": cfg.llm_model,
                    "options": opts,
                    "help": "Loaded from GET /models. Select a fast chat model for low-latency pit-wall radio."
                }
            })
        } else {
            json!({
                "text": {
                    "id": "llm_model",
                    "label": "LLM Model Name",
                    "value": cfg.llm_model,
                    "placeholder": "deepseek-chat",
                    "help": "Save Base URL & API Key first, then click 'Verify API & Fetch Models' above to pick from a dropdown."
                }
            })
        };

        api_blocks.push(json!({
            "form": {
                "id": "api_settings_form",
                "columns": 2,
                "apply": "Save API Settings",
                "fields": [
                    {
                        "text": {
                            "id": "llm_base_url",
                            "label": "LLM API Base URL (DeepSeek / OpenAI)",
                            "value": cfg.llm_base_url,
                            "placeholder": "https://api.deepseek.com/v1",
                            "help": "OpenAI-compatible /v1 endpoint. Save before clicking Verify."
                        }
                    },
                    {
                        "text": {
                            "id": "llm_api_key",
                            "label": "LLM API Key",
                            "value": cfg.llm_api_key,
                            "placeholder": "sk-...",
                            "help": "Stored locally in your Swofty addon config.json only."
                        }
                    },
                    llm_model_field
                ]
            }
        }));

        cards.push(json!({
            "card": {
                "title": "LLM API Settings (DeepSeek / OpenAI-Compatible)",
                "pills": [api_pill],
                "blocks": api_blocks
            }
        }));
    }

    // Conditional Card C: MCP Server Integration info for MCP-Only / Both modes.
    if matches!(
        cfg.engineer_mode,
        EngineerMode::McpOnly | EngineerMode::Both
    ) {
        let mcp_url = format!("http://127.0.0.1:{}/mcp", cfg.mcp_http_port);
        let sse_url = format!("http://127.0.0.1:{}/api/v1/events", cfg.mcp_http_port);
        cards.push(json!({
            "card": {
                "title": "External MCP Server Endpoints",
                "blocks": [
                    {
                        "facts": [
                            { "label": "Streamable HTTP MCP", "value": mcp_url },
                            { "label": "SSE Event Stream", "value": sse_url }
                        ]
                    },
                    {
                        "buttons": [
                            {
                                "id": "write_mcp_config",
                                "label": "Generate MCP Setup Guide",
                                "icon": "save"
                            }
                        ]
                    }
                ]
            }
        }));
    }

    // Conditional Voice Input (STT) & Radio Playback (TTS) Card.
    let mut voice_blocks: Vec<Value> = Vec::new();
    if cfg.tts_provider == TtsProvider::WindowsSapi {
        voice_blocks.push(json!({
            "buttons": [
                {
                    "id": "refresh_local_voices",
                    "label": "Detect Local Windows Voices",
                    "icon": "refresh"
                }
            ]
        }));
    }

    let mut voice_fields: Vec<Value> = vec![json!({
        "select": {
            "id": "stt_provider",
            "label": "Voice-to-Text (STT) Backend",
            "value": cfg.stt_provider.as_str(),
            "options": [
                { "value": "windows_native", "label": "Windows Built-in Speech (Free, Offline)" },
                { "value": "openai_compatible", "label": "OpenAI-Compatible STT API (SiliconFlow / Groq / Whisper)" },
                { "value": "whisper_cli", "label": "Local whisper-cli.exe" },
                { "value": "native_multimodal_audio", "label": "Native Multimodal Audio Passthrough (API Only · Skip STT)" }
            ],
            "help": "Used when you press F1 25's Talk button. Save after switching to show matching backend options."
        }
    })];

    match cfg.stt_provider {
        SttProvider::WindowsNative => {}
        SttProvider::NativeMultimodalAudio => {
            let mode_note = if !cfg.engineer_mode.uses_llm() {
                "Warning: Current Engineer Mode is not an LLM API mode. Switch Engineer Mode to DeepSeek / OpenAI-Compatible API (or Both) to use Native Multimodal Audio."
            } else if cfg.llm_model.to_ascii_lowercase().contains("deepseek") {
                "Note: DeepSeek text models do not accept input_audio. Point LLM API Base URL + Model to an audio-capable OpenAI-compatible model (e.g. Gemini 2.5 Flash, GPT-4o Audio, Qwen-Omni)."
            } else {
                "Skips STT: sends 16 kHz WAV directly via OpenAI-compatible input_audio after local silence/energy filtering, and asks the model to return heard_transcript."
            };
            voice_blocks.push(json!({
                "facts": [{
                    "label": "Native Multimodal Audio Mode",
                    "value": mode_note
                }]
            }));
        }
        SttProvider::OpenaiCompatible => {
            voice_fields.push(json!({
                "text": {
                    "id": "stt_base_url",
                    "label": "Cloud STT Base URL",
                    "value": cfg.stt_base_url,
                    "placeholder": "https://api.siliconflow.cn/v1"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "stt_model",
                    "label": "Cloud STT Model",
                    "value": cfg.stt_model,
                    "placeholder": "FunAudioLLM/SenseVoiceSmall"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "stt_api_key",
                    "label": "Cloud STT API Key",
                    "value": cfg.stt_api_key,
                    "placeholder": "API key for Groq / SiliconFlow / OpenAI STT"
                }
            }));
        }
        SttProvider::WhisperCli => {
            voice_fields.push(json!({
                "text": {
                    "id": "whisper_cli_cmd",
                    "label": "Local Whisper CLI (exe|model)",
                    "value": cfg.whisper_cli_cmd,
                    "placeholder": "C:\\tools\\whisper-cli.exe|C:\\tools\\ggml-small.bin"
                }
            }));
        }
    }

    voice_fields.push(json!({
        "select": {
            "id": "tts_provider",
            "label": "Radio Voice Playback (TTS)",
            "value": cfg.tts_provider.as_str(),
            "options": [
                { "value": "windows_sapi", "label": "Windows Local Offline Voice (SAPI / OneCore, Free)" },
                { "value": "openai_compatible", "label": "OpenAI-Compatible Cloud TTS (/audio/speech)" },
                { "value": "text_only", "label": "Text Only (Subtitles & UI Log)" }
            ],
            "help": "Save after switching to show only the selected TTS backend's options."
        }
    }));

    match cfg.tts_provider {
        TtsProvider::WindowsSapi => {
            let mut local_voice_opts = vec![json!({
                "value": "",
                "label": if guard.local_tts_voices.is_empty() {
                    "Auto (Match Language — click 'Detect Local Windows Voices' above)"
                } else {
                    "Auto (Match Language)"
                }
            })];
            let mut has_saved_voice = cfg.tts_local_voice.is_empty();
            for v in &guard.local_tts_voices {
                if v.id == cfg.tts_local_voice {
                    has_saved_voice = true;
                }
                local_voice_opts.push(json!({
                    "value": v.id,
                    "label": v.label
                }));
            }
            if !has_saved_voice {
                local_voice_opts.push(json!({
                    "value": cfg.tts_local_voice,
                    "label": format!("{} (Saved)", cfg.tts_local_voice)
                }));
            }
            voice_fields.push(json!({
                "select": {
                    "id": "tts_local_voice",
                    "label": "Windows Local Voice (SAPI / OneCore)",
                    "value": cfg.tts_local_voice,
                    "options": local_voice_opts,
                    "help": "Supports installed SAPI voices and Windows 10/11 OneCore voices (e.g. Kangkang Male / Yaoyao / Huihui)."
                }
            }));
            voice_fields.push(json!({
                "select": {
                    "id": "tts_rate",
                    "label": "Windows Local Speech Rate",
                    "value": cfg.tts_rate.to_string(),
                    "options": [
                        { "value": "-2", "label": "Slow (-2 · Calm)" },
                        { "value": "-1", "label": "Slightly Slow (-1)" },
                        { "value": "0", "label": "Normal (0 · Standard)" },
                        { "value": "1", "label": "Brisk (+1 · Default)" },
                        { "value": "2", "label": "Fast (+2 · Race Pace)" },
                        { "value": "3", "label": "Very Fast (+3 · Rapid)" },
                        { "value": "4", "label": "Ultra Fast (+4)" }
                    ],
                    "help": "Applies to offline Windows SAPI & OneCore voice playback."
                }
            }));
        }
        TtsProvider::OpenaiCompatible => {
            voice_fields.push(json!({
                "text": {
                    "id": "tts_base_url",
                    "label": "Cloud TTS Base URL",
                    "value": cfg.tts_base_url,
                    "placeholder": "Optional /v1 base URL"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_api_key",
                    "label": "Cloud TTS API Key",
                    "value": cfg.tts_api_key,
                    "placeholder": "Optional API key"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_model",
                    "label": "Cloud TTS Model",
                    "value": cfg.tts_model,
                    "placeholder": "tts-1"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_voice",
                    "label": "Cloud TTS Voice",
                    "value": cfg.tts_voice,
                    "placeholder": "alloy"
                }
            }));
        }
        TtsProvider::TextOnly => {}
    }

    if cfg.tts_provider != TtsProvider::TextOnly {
        voice_fields.push(json!({
            "number": {
                "id": "tts_volume_pct",
                "label": "Radio Voice Volume (Gain)",
                "value": cfg.tts_volume_pct,
                "min": 20,
                "max": 400,
                "step": 10,
                "unit": "%",
                "help": "Adjusts AI engineer voice loudness in F1 25 team radio (100% = normal; up to 400% soft-limited boost so Windows TTS cuts through engine noise without clipping)."
            }
        }));
    }

    voice_fields.push(json!({
        "toggle": {
            "id": "mute_stock_engineer_radio",
            "label": "Mute Stock Race Engineer Radio (F1 25)",
            "value": cfg.mute_stock_engineer_radio,
            "help": "Silences F1 25's built-in race engineer team radio via Swofty speech::mute so AI replies never overlap stock chatter (syncs live in ~4s; even when off, AI radio auto-waits and retries if preempted)."
        }
    }));

    voice_blocks.push(json!({
        "form": {
            "id": "voice_io_settings_form",
            "columns": 2,
            "apply": "Save Voice Settings",
            "fields": voice_fields
        }
    }));

    cards.push(json!({
        "card": {
            "title": "Voice Input (STT) & Radio Playback (TTS)",
            "blocks": voice_blocks
        }
    }));

    let auto_strategy_card = json!({
        "card": {
            "title": "Auto Race Strategy Briefings (v0.4.0+)",
            "blocks": [{
                "form": {
                    "id": "auto_strategy_settings_form",
                    "columns": 2,
                    "apply": "Save Auto Strategy Settings",
                    "fields": [
                        {
                            "toggle": {
                                "id": "auto_strategy_enabled",
                                "label": "Enable Auto Race Strategy Briefings",
                                "value": cfg.auto_strategy_enabled,
                                "help": "Automatically triggers AI Engineer briefings during Race / Race 2 / Race 3 sessions."
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_lap_interval",
                                "label": "Periodic Lap Interval (0 = off)",
                                "value": cfg.auto_strategy_lap_interval,
                                "min": 0,
                                "max": 50,
                                "step": 1,
                                "unit": "laps",
                                "help": "Brief every N completed laps (suppressed for 30s after any emergency briefing)."
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_safety_car",
                                "label": "Trigger on Safety Car / VSC",
                                "value": cfg.auto_strategy_on_safety_car
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_red_flag",
                                "label": "Trigger on Red Flag",
                                "value": cfg.auto_strategy_on_red_flag
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_damage",
                                "label": "Trigger on New Car Damage / Faults",
                                "value": cfg.auto_strategy_on_damage
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_damage_threshold_pct",
                                "label": "Damage Jump Threshold",
                                "value": cfg.auto_strategy_damage_threshold_pct,
                                "min": 1,
                                "max": 50,
                                "step": 1,
                                "unit": "%",
                                "help": "Minimum aero/tyre damage jump (%) to start or extend a damage incident burst (15s post-fire cooldown)."
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_damage_debounce_s",
                                "label": "Damage Debounce Delay (0 = instant)",
                                "value": cfg.auto_strategy_damage_debounce_s,
                                "min": 0,
                                "max": 15,
                                "step": 1,
                                "unit": "s",
                                "help": "Wait N seconds after the last non-terminal damage hit (resets on new hits, max 3× wait) so multi-impact crashes send one final summary."
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_final_laps",
                                "label": "Trigger Entering Final Laps",
                                "value": cfg.auto_strategy_on_final_laps
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_final_laps_count",
                                "label": "Final Laps Countdown",
                                "value": cfg.auto_strategy_final_laps_count,
                                "min": 1,
                                "max": 20,
                                "step": 1,
                                "unit": "laps",
                                "help": "Fires once when remaining laps <= N (and total laps > N)."
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_weather",
                                "label": "Trigger on Weather / Rain Forecast Change",
                                "value": cfg.auto_strategy_on_weather,
                                "help": "Briefs on live Dry/Inter/Wet weather shifts and upcoming rain/drying forecasts (ignores dry cloud-cover changes)."
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_weather_lead_min",
                                "label": "Weather Forecast Lead Window (0 = live only)",
                                "value": cfg.auto_strategy_weather_lead_min,
                                "min": 0,
                                "max": 30,
                                "step": 5,
                                "unit": "min",
                                "help": "Alert when current-session forecast predicts rain or drying within <= N minutes (0 = live weather changes only)."
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_allow_mfd_actions",
                                "label": "Allow MFD / Pit Actions in Auto Strategy",
                                "value": cfg.auto_strategy_allow_mfd_actions,
                                "help": "Off by default (advisory only). Turn on only if you want automatic briefings to execute Box/MFD controls."
                            }
                        }
                    ]
                }
            }]
        }
    });

    cards.push(auto_strategy_card);
    cards
}

fn build_radio_tab(guard: &AppState) -> Vec<Value> {
    let dll_connected = guard.radio_hub.is_dll_connected();
    let cfg = &guard.config;
    let sse_url = format!("http://127.0.0.1:{}/api/v1/events", cfg.mcp_http_port);

    let dll_pill = if dll_connected {
        json!({ "text": "In-Game Radio DLL Connected", "tone": "good", "dot": true })
    } else {
        json!({ "text": "In-Game Radio DLL Offline (Start F1 25 via Swofty)", "tone": "muted", "dot": true })
    };
    let agy = &guard.radio_hub.agy_status;
    let llm_pill = if cfg.engineer_mode.uses_agy_cli() {
        if agy.active {
            json!({
                "text": format!("Antigravity CLI Warm ({} turns)", agy.turns_completed),
                "tone": "good",
                "dot": true
            })
        } else if agy.last_error.is_some() {
            json!({ "text": "Antigravity CLI Error (Check Sign-In / Path)", "tone": "bad" })
        } else {
            json!({ "text": format!("Antigravity CLI Ready ({})", cfg.agy_cli_path), "tone": "accent" })
        }
    } else if !cfg.engineer_mode.uses_llm() {
        json!({ "text": "Mode: MCP Only (Antigravity)", "tone": "accent" })
    } else if cfg.llm_api_key.is_empty() {
        json!({ "text": "DeepSeek API Key Not Set (MCP Fallback)", "tone": "warn" })
    } else {
        json!({ "text": format!("DeepSeek Ready ({})", cfg.llm_model), "tone": "good" })
    };

    let auto_strat_summary = if cfg.auto_strategy_enabled {
        let wx_part = if !cfg.auto_strategy_on_weather {
            "OFF".to_string()
        } else if cfg.auto_strategy_weather_lead_min == 0 {
            "LIVE".to_string()
        } else {
            format!("ON (≤{}m)", cfg.auto_strategy_weather_lead_min)
        };
        format!(
            "ON · Every {}L · SC:{} · RF:{} · Wx:{} · Dmg:{} (≥{}%) · Final:{} ({}L) · MFD:{}",
            cfg.auto_strategy_lap_interval,
            if cfg.auto_strategy_on_safety_car {
                "ON"
            } else {
                "OFF"
            },
            if cfg.auto_strategy_on_red_flag {
                "ON"
            } else {
                "OFF"
            },
            wx_part,
            if cfg.auto_strategy_on_damage {
                "ON"
            } else {
                "OFF"
            },
            cfg.auto_strategy_damage_threshold_pct,
            if cfg.auto_strategy_on_final_laps {
                "ON"
            } else {
                "OFF"
            },
            cfg.auto_strategy_final_laps_count,
            if cfg.auto_strategy_allow_mfd_actions {
                "AUTO"
            } else {
                "ADVISORY"
            }
        )
    } else {
        "OFF".to_string()
    };

    let tts_display =
        if cfg.tts_provider == TtsProvider::WindowsSapi && !cfg.tts_local_voice.is_empty() {
            format!("{} ({})", cfg.tts_provider.as_str(), cfg.tts_local_voice)
        } else {
            cfg.tts_provider.as_str().to_string()
        };
    let export_dir = cfg.effective_export_dir(&guard.data_dir);
    let effective_pid = cfg.effective_persona_id();
    let active_mem_stats = crate::memory::collect_memory_stats(
        &crate::memory::persona_memory_dir(&export_dir, effective_pid),
    );
    let persona_mem_fact = if cfg.persona_cards_enabled {
        let active_persona_loaded = crate::memory::load_active_persona_text(
            &export_dir,
            effective_pid,
            &cfg.engineer_custom_style_prompt,
        );
        format!(
            "{} [{}] · Memory {} ({} entries)",
            active_persona_loaded.display_name,
            effective_pid,
            if cfg.race_memory_enabled { "ON" } else { "OFF" },
            active_mem_stats.total_entries
        )
    } else {
        format!(
            "Classic Style (default) · Memory {} ({} entries)",
            if cfg.race_memory_enabled { "ON" } else { "OFF" },
            active_mem_stats.total_entries
        )
    };

    let mut status_facts = vec![
        json!({ "label": "Engineer Mode", "value": cfg.engineer_mode.label() }),
        json!({ "label": "Persona / Memory", "value": persona_mem_fact }),
        json!({ "label": "Reply Style / Voice", "value": format!("{} ({}) · rate {:+} · vol {}%", cfg.engineer_style.as_str(), cfg.engineer_language, cfg.tts_rate, cfg.tts_volume_pct) }),
        json!({ "label": "Auto Race Strategy", "value": format!("{auto_strat_summary} · Dmg Debounce {}s", cfg.auto_strategy_damage_debounce_s) }),
        json!({ "label": "STT / TTS", "value": format!("{} / {}", cfg.stt_provider.as_str(), tts_display) }),
        json!({ "label": "SSE Event Stream (Plan A)", "value": sse_url }),
        json!({ "label": "MCP Radio, MFD & Memory Tools", "value": "execute_mfd_command · get_radio_requests · reply_to_radio · race_memory" }),
    ];
    if cfg.engineer_mode.uses_agy_cli() || agy.conversation_id.is_some() {
        status_facts.push(json!({
            "label": "Active CLI Provider",
            "value": cfg.cli_provider.label()
        }));
        if let Some(cid) = &agy.conversation_id {
            status_facts.push(json!({
                "label": "CLI Session (Post-Race Resume)",
                "value": cfg.cli_provider.resume_command_hint(cid)
            }));
        }
        if let Some(ver) = &agy.last_cli_version {
            status_facts.push(json!({
                "label": format!("Detected `{}` CLI", cfg.cli_provider.default_executable()),
                "value": ver
            }));
        }
        if let Some(err) = &agy.last_error {
            status_facts.push(json!({
                "label": format!("{} Last Error", cfg.cli_provider.label()),
                "value": err
            }));
        }
    }
    if let Some(hb) = &guard.radio_hub.dll_heartbeat {
        status_facts.push(json!({
            "label": "Radio / MFD Capabilities",
            "value": format!(
                "Voice: {} · Radio: {} · MFD Page: {} · Live Car MFD: {} · Fuel Mix: {} · Pit Pressure: {} ({} voice cmds)",
                if hb.voice_armed { "ON" } else { "OFF" },
                if hb.radio_available { "ON" } else { "OFF" },
                if hb.mfd_available { "ON" } else { "OFF" },
                if hb.cars_live_available { "ON" } else { "OFF" },
                if hb.fuel_mix_available { "ON" } else { "OFF" },
                if hb.setup_queue_available { "ON" } else { "OFF" },
                hb.available_voice_commands.len()
            )
        }));
    }
    if let Some(mic_status) = &guard.radio_hub.last_mic_status
        && !mic_status.is_empty()
    {
        status_facts.push(json!({ "label": "Last Mic Capture", "value": mic_status }));
    }
    if let Some(heard) = &guard.radio_hub.last_heard_text
        && !heard.is_empty()
    {
        status_facts.push(json!({ "label": "Last Heard Mic Speech", "value": heard }));
    }
    if let Some(stt_err) = &guard.radio_hub.last_stt_error
        && !stt_err.is_empty()
    {
        status_facts.push(json!({ "label": "Last Mic / STT Error", "value": stt_err }));
    }

    let cli_exe = cfg.cli_provider.default_executable();
    let status_card = json!({
        "card": {
            "title": "In-Game Voice Radio & AI Engineer (CLI Agents / DeepSeek / MCP)",
            "pills": [dll_pill, llm_pill],
            "blocks": [
                { "facts": status_facts },
                {
                    "buttons": [
                        { "id": "test_mic_stt", "label": "Test Mic & STT (3s)", "icon": "activity" },
                        { "id": "test_agy_cli", "label": format!("Test `{cli_exe}` CLI"), "icon": "play" },
                        { "id": "reset_agy_session", "label": format!("Reset `{cli_exe}` Race Session"), "icon": "refresh" },
                        { "id": "write_mcp_config", "label": "Generate MCP & CLI Setup Guide", "icon": "save" }
                    ]
                },
                {
                    "form": {
                        "id": "radio_ask_form",
                        "columns": 1,
                        "apply": "Send Radio Call to AI Engineer",
                        "fields": [{
                            "text": {
                                "id": "prompt",
                                "label": "Test / Manual Radio Call",
                                "value": "",
                                "placeholder": "例如：雨下大了，帮我看天气预报和前后车距，这圈进站换全雨胎并调高前翼"
                            }
                        }]
                    }
                }
            ]
        }
    });

    if guard.radio_hub.requests.is_empty() {
        return vec![
            status_card,
            json!({
                "card": {
                    "title": "No radio calls yet",
                    "blocks": [{
                        "text": {
                            "text": "Press F1 25's Radio Talk button to speak directly to your AI Engineer, press an item on the in-game MFD 'AI ENGINEER' page, or send a test call above.",
                            "tone": "muted"
                        }
                    }]
                }
            }),
        ];
    }

    let columns = vec![
        json!({ "key": "id", "title": "ID", "width": 115 }),
        json!({ "key": "source", "title": "Source", "width": 75 }),
        json!({ "key": "prompt", "title": "Driver Call" }),
        json!({ "key": "reply", "title": "Engineer Radio Reply" }),
        json!({ "key": "status", "title": "Status", "width": 120 }),
    ];

    let rows: Vec<Value> = guard
        .radio_hub
        .requests
        .iter()
        .rev()
        .map(|req| {
            let (st_text, st_tone) = match req.status {
                RadioRequestStatus::PendingMcp => ("Pending MCP", "accent"),
                RadioRequestStatus::ProcessingLlm => ("Thinking…", "warn"),
                RadioRequestStatus::Replied => ("Replied", "good"),
                RadioRequestStatus::Error => ("Error", "bad"),
            };
            let reply_preview = req
                .radio_reply
                .as_deref()
                .or(req.error.as_deref())
                .unwrap_or("Waiting for Antigravity MCP / DeepSeek…");

            let mut detail_blocks = vec![json!({
                "facts": [
                    { "label": "Track / Lap", "value": format!("{} · Lap {}", req.track, req.lap_number) },
                    { "label": "Source", "value": req.source },
                    { "label": "Responder", "value": req.responder.as_deref().unwrap_or("-") },
                    { "label": "Linked Setup Command", "value": req.linked_command_id.as_deref().unwrap_or("None") }
                ]
            })];
            detail_blocks.push(json!({ "label": "DRIVER MESSAGE" }));
            detail_blocks.push(json!({ "text": { "text": req.prompt_text } }));
            if let Some(reply) = &req.radio_reply {
                detail_blocks.push(json!({ "label": "RADIO REPLY" }));
                detail_blocks.push(json!({ "text": { "text": reply, "tone": "good" } }));
            }
            if let Some(notes) = &req.detailed_notes {
                detail_blocks.push(json!({ "label": "DETAILED ANALYSIS" }));
                detail_blocks.push(json!({ "text": { "text": notes } }));
            }
            if let Some(err) = &req.error {
                detail_blocks.push(json!({ "text": { "text": err, "tone": "bad" } }));
            }

            json!({
                "id": req.id,
                "title": format!("{} ({})", req.id, req.source),
                "subtitle": format!("{} · Lap {}", req.track, req.lap_number),
                "cells": [
                    { "text": req.id },
                    { "text": req.source, "tone": "muted" },
                    { "text": req.prompt_text },
                    { "text": reply_preview },
                    { "text": st_text, "tone": st_tone, "pill": true }
                ],
                "detail": detail_blocks
            })
        })
        .collect();

    vec![
        status_card,
        json!({
            "table": {
                "id": "radio_table",
                "columns": columns,
                "rows": rows,
                "compact": true
            }
        }),
    ]
}

fn apply_persona_memory_settings_submit(
    state: &Arc<Mutex<AppState>>,
    values: &Value,
) -> Result<Value, String> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let prev_cards_enabled = guard.config.persona_cards_enabled;
    let prev_persona = guard.config.active_persona_id.clone();

    if let Some(b) = values["persona_cards_enabled"].as_bool() {
        guard.config.persona_cards_enabled = b;
    }
    if let Some(s) = values["active_persona_id"].as_str() {
        let trimmed = s.trim();
        if crate::memory::is_valid_persona_id(trimmed) {
            guard.config.active_persona_id = trimmed.to_string();
        }
    }
    if let Some(b) = values["race_memory_enabled"].as_bool() {
        guard.config.race_memory_enabled = b;
    }
    if let Some(b) = values["race_memory_auto_capture"].as_bool() {
        guard.config.race_memory_auto_capture = b;
    }

    guard.config.sanitize();
    let cfg = guard.config.clone();
    let data_dir = guard.data_dir.clone();
    let export_root = cfg.effective_export_dir(&data_dir);
    let effective_pid = cfg.effective_persona_id().to_string();
    let _ = crate::memory::ensure_persona_memory_space(
        &export_root,
        &effective_pid,
        cfg.engineer_language == "en",
    );
    cfg.save(&data_dir)?;

    let toggled_mode = cfg.persona_cards_enabled != prev_cards_enabled;
    let switched = cfg.persona_cards_enabled && cfg.active_persona_id != prev_persona;
    if toggled_mode || switched {
        guard.agy_bridge.reset_session(Arc::clone(state));
    }
    guard.bump_ui_version();

    let notice = if toggled_mode {
        if cfg.persona_cards_enabled {
            format!(
                "Enabled Engineer Persona Cards (active: [{}]); CLI session reset.",
                cfg.active_persona_id
            )
        } else {
            "Disabled Engineer Persona Cards — reverted to classic Reply Style & inline prompt (default memory space active; CLI session reset).".to_string()
        }
    } else if switched {
        format!(
            "Switched active persona to [{}] (dedicated memory space active; CLI session reset).",
            cfg.active_persona_id
        )
    } else {
        format!(
            "Saved persona & memory settings (cards={}, persona={}, memory={}).",
            if cfg.persona_cards_enabled { "ON" } else { "OFF" },
            effective_pid,
            if cfg.race_memory_enabled { "ON" } else { "OFF" }
        )
    };
    Ok(json!({ "notice": notice }))
}

fn apply_ai_voice_settings_submit(
    state: &Arc<Mutex<AppState>>,
    values: &Value,
) -> Result<Value, String> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let prev_cli_provider = guard.config.cli_provider;
    let prev_cli_path = guard.config.agy_cli_path.clone();
    let prev_llm_base = guard.config.llm_base_url.clone();
    let cfg = &mut guard.config;

    if let Some(s) = values["engineer_mode"].as_str()
        && let Some(mode) = EngineerMode::from_str_opt(s)
    {
        cfg.engineer_mode = mode;
    }
    if let Some(s) = values["engineer_language"].as_str() {
        cfg.engineer_language = s.to_string();
    }
    if let Some(s) = values["engineer_style"].as_str()
        && let Some(style) = EngineerStyle::from_str_opt(s)
    {
        cfg.engineer_style = style;
    }
    if let Some(s) = values["engineer_custom_style_prompt"].as_str() {
        cfg.engineer_custom_style_prompt = s.to_string();
    }
    if let Some(s) = values["cli_provider"].as_str()
        && let Some(provider) = CliProvider::from_str_opt(s)
    {
        cfg.cli_provider = provider;
    }
    if let Some(s) = values["agy_cli_path"].as_str() {
        cfg.agy_cli_path = s.to_string();
    }
    if let Some(s) = values["agy_model"].as_str() {
        cfg.agy_model = s.to_string();
    }
    if let Some(s) = values["agy_effort"].as_str() {
        cfg.agy_effort = s.to_string();
    }
    if let Some(s) = values["agy_mcp_server_name"].as_str() {
        cfg.agy_mcp_server_name = s.to_string();
    }
    if let Some(b) = values["agy_skip_permissions"].as_bool() {
        cfg.agy_skip_permissions = b;
    }
    if let Some(s) = values["llm_base_url"].as_str() {
        cfg.llm_base_url = s.to_string();
    }
    if let Some(s) = values["llm_model"].as_str() {
        cfg.llm_model = s.to_string();
    }
    if let Some(s) = values["llm_api_key"].as_str() {
        cfg.llm_api_key = s.to_string();
    }
    if let Some(s) = values["stt_provider"].as_str()
        && let Some(p) = SttProvider::from_str_opt(s)
    {
        cfg.stt_provider = p;
    }
    if let Some(s) = values["stt_base_url"].as_str() {
        cfg.stt_base_url = s.to_string();
    }
    if let Some(s) = values["stt_model"].as_str() {
        cfg.stt_model = s.to_string();
    }
    if let Some(s) = values["stt_api_key"].as_str() {
        cfg.stt_api_key = s.to_string();
    }
    if let Some(s) = values["whisper_cli_cmd"].as_str() {
        cfg.whisper_cli_cmd = s.to_string();
    }
    if let Some(s) = values["tts_provider"].as_str()
        && let Some(p) = TtsProvider::from_str_opt(s)
    {
        cfg.tts_provider = p;
    }
    if let Some(s) = values["tts_local_voice"].as_str() {
        cfg.tts_local_voice = s.to_string();
    }
    if let Some(rate) = values["tts_rate"]
        .as_str()
        .and_then(|s| s.parse::<i8>().ok())
        .or_else(|| values["tts_rate"].as_i64().map(|n| n.clamp(-5, 6) as i8))
    {
        cfg.tts_rate = rate.clamp(-5, 6);
    }
    if let Some(vol) = json_as_u64(&values["tts_volume_pct"]) {
        cfg.tts_volume_pct = vol.clamp(20, 400) as u16;
    }
    if let Some(s) = values["tts_base_url"].as_str() {
        cfg.tts_base_url = s.to_string();
    }
    if let Some(s) = values["tts_api_key"].as_str() {
        cfg.tts_api_key = s.to_string();
    }
    if let Some(s) = values["tts_model"].as_str() {
        cfg.tts_model = s.to_string();
    }
    if let Some(s) = values["tts_voice"].as_str() {
        cfg.tts_voice = s.to_string();
    }
    if let Some(b) = values["mute_stock_engineer_radio"].as_bool() {
        cfg.mute_stock_engineer_radio = b;
    }

    if cfg.cli_provider != prev_cli_provider {
        if cfg.agy_cli_path.trim() == prev_cli_path.trim() {
            cfg.agy_cli_path = cfg.cli_provider.default_executable().to_string();
        }
        cfg.agy_model.clear();
    }
    cfg.sanitize();
    let cli_changed = cfg.cli_provider != prev_cli_provider || cfg.agy_cli_path != prev_cli_path;
    let api_base_changed = cfg.llm_base_url != prev_llm_base;
    let cfg_clone = cfg.clone();
    let data_dir = guard.data_dir.clone();
    if cli_changed {
        guard.cli_probe = None;
        guard.cli_probe_error = None;
        guard.cli_mcp_error = None;
    }
    if cfg_clone.engineer_mode.uses_agy_cli() {
        guard.cli_mcp_status = Some(check_cli_mcp_status(
            cfg_clone.cli_provider,
            &cfg_clone.agy_mcp_server_name,
            cfg_clone.mcp_http_port,
        ));
    }
    if api_base_changed {
        guard.api_verify = None;
        guard.api_verify_error = None;
    }
    cfg_clone.save(&data_dir)?;
    let _ = write_mcp_config_example(&cfg_clone, &data_dir);
    guard.bump_ui_version();

    Ok(json!({ "notice": "AI Race Engineer & Voice settings saved." }))
}

fn json_as_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.round() as u64)
    })
}

fn apply_auto_strategy_settings_submit(
    state: &Arc<Mutex<AppState>>,
    values: &Value,
) -> Result<Value, String> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = &mut guard.config;

    if let Some(b) = values["auto_strategy_enabled"].as_bool() {
        cfg.auto_strategy_enabled = b;
    }
    if let Some(n) = json_as_u64(&values["auto_strategy_lap_interval"]) {
        cfg.auto_strategy_lap_interval = n.clamp(0, 50) as u8;
    }
    if let Some(b) = values["auto_strategy_on_safety_car"].as_bool() {
        cfg.auto_strategy_on_safety_car = b;
    }
    if let Some(b) = values["auto_strategy_on_red_flag"].as_bool() {
        cfg.auto_strategy_on_red_flag = b;
    }
    if let Some(b) = values["auto_strategy_on_damage"].as_bool() {
        cfg.auto_strategy_on_damage = b;
    }
    if let Some(n) = json_as_u64(&values["auto_strategy_damage_threshold_pct"]) {
        cfg.auto_strategy_damage_threshold_pct = n.clamp(1, 50) as u8;
    }
    if let Some(n) = json_as_u64(&values["auto_strategy_damage_debounce_s"]) {
        cfg.auto_strategy_damage_debounce_s = n.clamp(0, 15) as u8;
    }
    if let Some(b) = values["auto_strategy_on_final_laps"].as_bool() {
        cfg.auto_strategy_on_final_laps = b;
    }
    if let Some(n) = json_as_u64(&values["auto_strategy_final_laps_count"]) {
        cfg.auto_strategy_final_laps_count = n.clamp(1, 20) as u8;
    }
    if let Some(b) = values["auto_strategy_on_weather"].as_bool() {
        cfg.auto_strategy_on_weather = b;
    }
    if let Some(n) = json_as_u64(&values["auto_strategy_weather_lead_min"]) {
        cfg.auto_strategy_weather_lead_min = n.clamp(0, 30) as u8;
    }
    if let Some(b) = values["auto_strategy_allow_mfd_actions"].as_bool() {
        cfg.auto_strategy_allow_mfd_actions = b;
    }

    cfg.sanitize();
    let cfg_clone = cfg.clone();
    let data_dir = guard.data_dir.clone();
    cfg_clone.save(&data_dir)?;
    guard.bump_ui_version();

    Ok(json!({ "notice": "Auto Race Strategy settings saved." }))
}

fn apply_settings_submit(state: &Arc<Mutex<AppState>>, values: &Value) -> Result<Value, String> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = &mut guard.config;

    if let Some(p) = json_as_u64(&values["udp_port"]) {
        cfg.udp_port = p.clamp(1024, 65535) as u16;
    }
    if let Some(s) = values["sampling_mode"].as_str()
        && let Some(mode) = SamplingMode::from_str_opt(s)
    {
        cfg.sampling_mode = mode;
    }
    if let Some(w) = json_as_u64(&values["recent_laps_window"]) {
        cfg.recent_laps_window = (w as usize).clamp(1, 20);
    }
    if let Some(s) = values["hotlap_selection"].as_str()
        && let Some(sel) = HotlapSelectionMode::from_str_opt(s)
    {
        cfg.hotlap_selection = sel;
    }
    if let Some(dir) = values["custom_export_dir"].as_str() {
        cfg.custom_export_dir = dir.trim().to_string();
    }
    if let Some(fwd) = values["udp_forward_addr"].as_str() {
        cfg.udp_forward_addr = fwd.trim().to_string();
    }
    if let Some(en) = values["mcp_http_enabled"].as_bool() {
        cfg.mcp_http_enabled = en;
    }
    if let Some(p) = json_as_u64(&values["mcp_http_port"]) {
        cfg.mcp_http_port = p.clamp(1024, 65535) as u16;
    }
    if let Some(b) = values["save_per_lap_csv"].as_bool() {
        cfg.save_per_lap_csv = b;
    }
    if let Some(b) = values["watch_command_file"].as_bool() {
        cfg.watch_command_file = b;
    }

    cfg.sanitize();
    let cfg_clone = cfg.clone();
    let data_dir = guard.data_dir.clone();
    cfg_clone.save(&data_dir)?;
    let _ = write_mcp_config_example(&cfg_clone, &data_dir);
    guard.bump_ui_version();

    Ok(json!({ "notice": "Settings saved." }))
}

fn handle_click(state: &Arc<Mutex<AppState>>, click_id: &str) -> Result<Value, String> {
    if let Some(lap_str) = click_id.strip_prefix("select_lap:") {
        let lap_num: u8 = lap_str
            .parse()
            .map_err(|_| format!("invalid lap number: {lap_str}"))?;
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tracker.selected_hotlap_override = Some(lap_num);
        let cfg = guard.config.clone();
        let data_dir = guard.data_dir.clone();
        export_telemetry(&mut guard.tracker, &cfg, &data_dir, true, true, None)?;
        guard.bump_ui_version();
        return Ok(json!({ "notice": format!("Exported Lap {lap_num} as latest/hotlap.csv") }));
    }

    if let Some(cmd_id) = click_id.strip_prefix("apply_cmd:") {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let commands_dir = guard.config.commands_dir(&guard.data_dir);
        guard.command_bridge.mark_applied(cmd_id, &commands_dir)?;
        guard.bump_ui_version();
        return Ok(json!({ "notice": format!("Marked command {cmd_id} as applied.") }));
    }

    match click_id {
        "export_now" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let cfg = guard.config.clone();
            let data_dir = guard.data_dir.clone();
            let report = export_telemetry(&mut guard.tracker, &cfg, &data_dir, true, true, None)?;
            guard.last_export_path = Some(report.latest_summary_path.clone());
            guard.last_export_error = None;
            guard.bump_ui_version();
            Ok(json!({
                "notice": format!("Exported telemetry to {}", report.export_root.join("latest").display())
            }))
        }
        "open_exports" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let export_dir = guard.config.effective_export_dir(&guard.data_dir);
            std::fs::create_dir_all(&export_dir)
                .map_err(|e| format!("failed to create {}: {e}", export_dir.display()))?;
            Ok(json!({ "open": export_dir }))
        }
        "open_persona_file" => {
            let (export_dir, persona_id, is_en) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.active_persona_id.clone(),
                    guard.config.engineer_language == "en",
                )
            };
            let path =
                crate::memory::ensure_persona_file_for_edit(&export_dir, &persona_id, is_en)?;
            {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.bump_ui_version();
            }
            Ok(json!({ "open": path }))
        }
        "open_persona_memory_dir" => {
            let (export_dir, persona_id, is_en) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.effective_persona_id().to_string(),
                    guard.config.engineer_language == "en",
                )
            };
            let mem_dir =
                crate::memory::ensure_persona_memory_space(&export_dir, &persona_id, is_en)?;
            Ok(json!({ "open": mem_dir }))
        }
        "reload_persona_md" => {
            let (export_dir, persona_id, fallback) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.active_persona_id.clone(),
                    guard.config.engineer_custom_style_prompt.clone(),
                )
            };
            let loaded =
                crate::memory::load_active_persona_text(&export_dir, &persona_id, &fallback);
            {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.agy_bridge.reset_session(Arc::clone(state));
                guard.bump_ui_version();
            }
            let trunc = if loaded.truncated {
                format!(
                    " (truncated from {} to {} chars)",
                    loaded.raw_char_count,
                    crate::memory::MAX_CUSTOM_PERSONA_CHARS
                )
            } else {
                format!(" ({} chars)", loaded.raw_char_count)
            };
            Ok(json!({
                "notice": format!(
                    "Reloaded persona '{}' [{}]{trunc}. CLI session reset so edits apply immediately.",
                    loaded.display_name, loaded.id
                )
            }))
        }
        "archive_weekend_memory" => {
            let (export_dir, persona_id) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.effective_persona_id().to_string(),
                )
            };
            let count = crate::memory::archive_active_weekend(&export_dir, &persona_id, None)?;
            {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.bump_ui_version();
            }
            Ok(json!({
                "notice": if count > 0 {
                    format!("Archived {count} weekend log file(s) for persona [{persona_id}] into memory/weekends/archive/.")
                } else {
                    format!("No active weekend log files to archive for persona [{persona_id}].")
                }
            }))
        }
        "delete_active_persona" => {
            let (export_dir, persona_id) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.effective_export_dir(&guard.data_dir),
                    guard.config.active_persona_id.clone(),
                )
            };
            crate::memory::delete_persona_to_recycle_bin(&export_dir, &persona_id)?;
            {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.config.active_persona_id = crate::memory::DEFAULT_PERSONA_ID.to_string();
                guard.config.sanitize();
                let cfg = guard.config.clone();
                let data_dir = guard.data_dir.clone();
                cfg.save(&data_dir)?;
                guard.agy_bridge.reset_session(Arc::clone(state));
                guard.bump_ui_version();
            }
            Ok(json!({
                "notice": format!("Moved persona [{persona_id}] (and its memory folder) to Recycle Bin and switched back to default.")
            }))
        }
        "clear_session" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.tracker.clear_session();
            guard.bump_ui_version();
            Ok(json!({ "notice": "Cleared in-memory session data." }))
        }
        "reset_export_dir" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.config.custom_export_dir.clear();
            let cfg = guard.config.clone();
            let data_dir = guard.data_dir.clone();
            cfg.save(&data_dir)?;
            let _ = write_mcp_config_example(&cfg, &data_dir);
            guard.bump_ui_version();
            Ok(json!({
                "notice": format!("Reset export folder to default: {}", cfg.effective_export_dir(&data_dir).display())
            }))
        }
        "write_mcp_config" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let path = write_mcp_config_example(&guard.config, &guard.data_dir)?;
            Ok(
                json!({ "notice": format!("Wrote MCP & Antigravity CLI setup guide to {}", path.display()) }),
            )
        }
        "test_mic_stt" => {
            let (cfg, cache_dir, already_listening) = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.radio_hub.mic_listening {
                    (guard.config.clone(), guard.cache_dir.clone(), true)
                } else {
                    guard.radio_hub.mic_listening = true;
                    guard.radio_hub.last_mic_status =
                        Some("Testing mic (recording 3s — speak now)...".to_string());
                    guard.radio_hub.last_stt_error = None;
                    guard.bump_ui_version();
                    (guard.config.clone(), guard.cache_dir.clone(), false)
                }
            };
            if already_listening {
                return Ok(json!({
                    "notice": "Microphone capture is already active — please wait for it to finish."
                }));
            }
            if let Err(err) = start_mic_recording(&cache_dir) {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.radio_hub.mic_listening = false;
                guard.radio_hub.last_mic_status = None;
                guard.radio_hub.last_stt_error = Some(err.clone());
                guard.bump_ui_version();
                return Err(err);
            }
            let stt_label = cfg.stt_provider.as_str();
            let st_clone = Arc::clone(state);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let result = stop_mic_and_transcribe_detailed(&cfg, &cache_dir);
                let mut guard = st_clone.lock().unwrap_or_else(|e| e.into_inner());
                guard.radio_hub.mic_listening = false;
                match result {
                    Ok(res) => {
                        guard.radio_hub.last_mic_status = Some(res.capture_summary);
                        guard.radio_hub.last_heard_text = Some(res.heard_text.clone());
                        guard.radio_hub.last_stt_error = if res.heard_text.is_empty() {
                            Some(format!(
                                "STT ({}) returned empty text during 3s test.",
                                cfg.stt_provider.as_str()
                            ))
                        } else {
                            None
                        };
                    }
                    Err(err) => {
                        guard.radio_hub.last_heard_text = Some(String::new());
                        guard.radio_hub.last_stt_error = Some(err);
                    }
                }
                guard.bump_ui_version();
            });
            Ok(json!({
                "notice": format!(
                    "Recording microphone for 3 seconds (STT: {stt_label}) — speak now, result will appear under Last Mic Capture / Last Heard Mic Speech."
                )
            }))
        }
        "verify_cli_models" | "test_agy_cli" => {
            let (provider, cli_path, mcp_server_name, mcp_port) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.cli_provider,
                    guard.config.agy_cli_path.clone(),
                    guard.config.agy_mcp_server_name.clone(),
                    guard.config.mcp_http_port,
                )
            };
            let mcp_status = check_cli_mcp_status(provider, &mcp_server_name, mcp_port);
            match probe_cli_and_models(provider, &cli_path) {
                Ok(res) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    if !res.executable_path.is_empty()
                        && guard.config.agy_cli_path != res.executable_path
                    {
                        guard.config.agy_cli_path = res.executable_path.clone();
                        let cfg_clone = guard.config.clone();
                        let data_dir = guard.data_dir.clone();
                        let _ = cfg_clone.save(&data_dir);
                    }
                    guard.radio_hub.agy_status.last_cli_version = Some(res.version.clone());
                    guard.radio_hub.agy_status.last_error = None;
                    let model_count = res.models.len();
                    let exe = res.executable_path.clone();
                    let ver = res.version.clone();
                    let mcp_summary = mcp_status.summary.clone();
                    guard.cli_probe = Some(res);
                    guard.cli_probe_error = None;
                    guard.cli_mcp_status = Some(mcp_status);
                    guard.cli_mcp_error = None;
                    guard.bump_ui_version();
                    Ok(json!({
                        "notice": format!(
                            "{} verified ({ver}) at {exe} — loaded {model_count} model(s). MCP: {mcp_summary}",
                            provider.label()
                        )
                    }))
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cli_probe = None;
                    guard.cli_probe_error = Some(err.clone());
                    guard.cli_mcp_status = Some(mcp_status);
                    guard.radio_hub.agy_status.last_error = Some(err.clone());
                    guard.bump_ui_version();
                    Err(err)
                }
            }
        }
        "register_cli_mcp" => {
            let (provider, cli_path, mcp_server_name, mcp_port) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.cli_provider,
                    guard.config.agy_cli_path.clone(),
                    guard.config.agy_mcp_server_name.clone(),
                    guard.config.mcp_http_port,
                )
            };
            match register_cli_mcp_and_permissions(provider, &cli_path, &mcp_server_name, mcp_port)
            {
                Ok(status) => {
                    let notice = format!(
                        "{} MCP configured: {} ({})",
                        provider.label(),
                        status.summary,
                        status.config_files.join(", ")
                    );
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cli_mcp_status = Some(status);
                    guard.cli_mcp_error = None;
                    guard.bump_ui_version();
                    Ok(json!({ "notice": notice }))
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cli_mcp_error = Some(err.clone());
                    guard.bump_ui_version();
                    Err(err)
                }
            }
        }
        "verify_llm_api" => {
            let (base_url, api_key) = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.config.llm_base_url.clone(),
                    guard.config.llm_api_key.clone(),
                )
            };
            match verify_llm_api_and_list_models(&base_url, &api_key) {
                Ok(res) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    let model_count = res.models.len();
                    let verified_url = res.base_url.clone();
                    guard.api_verify = Some(res);
                    guard.api_verify_error = None;
                    guard.bump_ui_version();
                    let notice = if model_count > 0 {
                        format!(
                            "API verified ({verified_url}) — loaded {model_count} model(s). Select a model from the dropdown below."
                        )
                    } else {
                        format!(
                            "API reachable ({verified_url}), but /models returned 0 entries — enter your model name manually."
                        )
                    };
                    Ok(json!({ "notice": notice }))
                }
                Err(err) => {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.api_verify = None;
                    guard.api_verify_error = Some(err.clone());
                    guard.bump_ui_version();
                    Err(err)
                }
            }
        }
        "refresh_local_voices" => match list_local_tts_voices() {
            Ok(voices) => {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let count = voices.len();
                guard.local_tts_voices = voices;
                guard.local_tts_voices_probed = true;
                guard.bump_ui_version();
                let notice = if count > 0 {
                    format!(
                        "Detected {count} local Windows TTS voice(s). Pick one from the dropdown and click Save."
                    )
                } else {
                    "No local Windows TTS voices detected on this OS (auto language fallback active)."
                        .to_string()
                };
                Ok(json!({ "notice": notice }))
            }
            Err(err) => Err(err),
        },
        "reset_agy_session" => {
            {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.agy_bridge.reset_session(Arc::clone(state));
            }
            Ok(
                json!({ "notice": "Reset Antigravity CLI race session. Next radio call will start a fresh conversation." }),
            )
        }
        "reload_pending_file" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let ingested = poll_pending_command_file(&mut guard)?;
            guard.bump_ui_version();
            let msg = if ingested {
                "Loaded and validated commands/pending_setup.json."
            } else {
                "No new changes found in commands/pending_setup.json."
            };
            Ok(json!({ "notice": msg }))
        }
        "mark_all_applied" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let n = guard.command_bridge.mark_all_applied(&commands_dir)?;
            guard.bump_ui_version();
            Ok(json!({ "notice": format!("Marked {n} command(s) as applied.") }))
        }
        "clear_commands" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            guard.command_bridge.clear(&commands_dir)?;
            guard.bump_ui_version();
            Ok(json!({ "notice": "Cleared AI command queue." }))
        }
        _ => Ok(json!("none")),
    }
}

/// Handle `swofty ai-telemetry ...` CLI commands.
pub fn handle_cli_command(state: &Arc<Mutex<AppState>>, args: &[String]) -> Result<Value, String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "export" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let cfg = guard.config.clone();
            let data_dir = guard.data_dir.clone();
            let report = export_telemetry(&mut guard.tracker, &cfg, &data_dir, true, true, None)?;
            Ok(json!(format!(
                "Exported summary.json & hotlap.csv to {}",
                report.export_root.join("latest").display()
            )))
        }
        "mcp-config" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let path = write_mcp_config_example(&guard.config, &guard.data_dir)?;
            Ok(json!(format!("Wrote {}", path.display())))
        }
        "commands" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let status = guard
                .command_bridge
                .status_export_with_dll(&commands_dir, guard.radio_hub.is_dll_connected());
            Ok(json!(
                serde_json::to_string_pretty(&status).unwrap_or_default()
            ))
        }
        _ => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let export_dir = guard.config.effective_export_dir(&guard.data_dir);
            let lines = [
                format!("Track: {}", guard.tracker.current_track_display()),
                format!(
                    "UDP Port: {} (bound: {:?})",
                    guard.config.udp_port, guard.udp_bound_port
                ),
                format!("Sampling: {}", guard.config.sampling_mode.as_str()),
                format!(
                    "Packets: {}, Completed Laps: {}",
                    guard.tracker.packets_received,
                    guard.tracker.completed_laps.len()
                ),
                format!(
                    "MCP HTTP: {} (http://127.0.0.1:{}/mcp)",
                    if guard.config.mcp_http_enabled {
                        "on"
                    } else {
                        "off"
                    },
                    guard.config.mcp_http_port
                ),
                format!("Export Dir: {}", export_dir.display()),
            ];
            Ok(json!(lines.join("\n")))
        }
    }
}

/// Build the compact profile-card summary shown by Swofty Launcher.
pub fn build_profile_summary(state: &Arc<Mutex<AppState>>) -> Value {
    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = vec![
        format!("UDP :{}", guard.config.udp_port),
        guard.config.sampling_mode.as_str().to_string(),
    ];
    if guard.config.mcp_http_enabled {
        items.push(format!("MCP :{}", guard.config.mcp_http_port));
    }
    json!({
        "label": "AI ENGINEER",
        "items": items
    })
}
