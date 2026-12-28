use std::sync::{Arc, Mutex};
use std::thread;

use crate::agy_cli::build_agy_radio_prompt_with_context;
use crate::command_bridge::{AiCommandRequest, CarSetupPatch, PitStrategyPatch, QueuedAiCommand};
use crate::llm_client::{MemoryQueryContext, query_engineer_llm_with_memory};
use crate::memory::{
    HotRadioTurn, MemoryNoteDraft, RadioMemoryEntry, append_durable_note, append_radio_exchange,
    build_hot_memory_context, fnv1a64, load_active_persona_text,
};
use crate::protocol::types::{is_race_session, session_type_name};
use crate::radio_hub::{
    LiveGameActions, OutboundRadioItem, RadioRequestRecord, RadioRequestStatus,
};
use crate::state::AppState;
use crate::tracker::AutoStrategyTrigger;
use crate::voice_io::synthesize_radio_wav;

fn collect_recent_hot_turns(guard: &AppState) -> Vec<HotRadioTurn> {
    guard
        .radio_hub
        .requests
        .iter()
        .filter(|r| r.status == RadioRequestStatus::Replied)
        .filter_map(|r| {
            let reply = r.radio_reply.as_ref()?;
            if reply.trim().is_empty() {
                return None;
            }
            Some(HotRadioTurn {
                lap_num: r.lap_number,
                source: r.source.clone(),
                driver: r.prompt_text.clone(),
                engineer: reply.clone(),
            })
        })
        .collect()
}

fn summarize_live_actions(actions: &LiveGameActions) -> Option<String> {
    if actions.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if actions.brake_bias_ratio > 0.0 {
        parts.push(format!("BB={:.0}%", actions.brake_bias_ratio * 100.0));
    }
    if actions.diff_on_throttle_ratio > 0.0 {
        parts.push(format!("DiffOn={:.0}%", actions.diff_on_throttle_ratio * 100.0));
    }
    if actions.diff_off_throttle_ratio > 0.0 {
        parts.push(format!(
            "DiffOff={:.0}%",
            actions.diff_off_throttle_ratio * 100.0
        ));
    }
    if !actions.fuel_mix.is_empty() {
        parts.push(format!("Fuel={}", actions.fuel_mix));
    }
    if actions.pit_tyre_pressure_psi.iter().any(|&p| p > 0.0) {
        parts.push(format!(
            "PitPSI={:.1}/{:.1}/{:.1}/{:.1}",
            actions.pit_tyre_pressure_psi[2],
            actions.pit_tyre_pressure_psi[3],
            actions.pit_tyre_pressure_psi[0],
            actions.pit_tyre_pressure_psi[1]
        ));
    }
    if !actions.voice_commands.is_empty() {
        parts.push(format!("Cmds=[{}]", actions.voice_commands.join(",")));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn maybe_persist_llm_memory_note(
    cfg: &crate::config::AddonConfig,
    export_root: &std::path::Path,
    track: Option<&str>,
    note_opt: Option<&MemoryNoteDraft>,
) {
    if !cfg.race_memory_enabled {
        return;
    }
    let Some(note) = note_opt else {
        return;
    };
    if note.text.trim().is_empty() {
        return;
    }
    let target = if note.target.trim().is_empty() {
        "track"
    } else {
        note.target.trim()
    };
    let track_name = note
        .track
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(track);
    let _ = append_durable_note(
        export_root,
        cfg.effective_persona_id(),
        target,
        track_name,
        &note.text,
        &note.tags,
        cfg.engineer_language == "en",
    );
}

fn resolve_persona_prompt_context(
    cfg: &crate::config::AddonConfig,
    export_root: &std::path::Path,
) -> (String, String, String) {
    let effective_pid = cfg.effective_persona_id().to_string();
    if cfg.persona_cards_enabled {
        let loaded = load_active_persona_text(
            export_root,
            &effective_pid,
            &cfg.engineer_custom_style_prompt,
        );
        let full_style = cfg.engineer_style_instruction_with_persona(
            loaded.from_file.then_some(loaded.text.as_str()),
        );
        (effective_pid, loaded.display_name, full_style)
    } else {
        (
            effective_pid,
            "Default Engineer".to_string(),
            cfg.engineer_style_instruction(),
        )
    }
}

/// Submit an automated race-strategy briefing triggered by UDP race events.
pub fn submit_auto_strategy_briefing(
    state: &Arc<Mutex<AppState>>,
    trigger: AutoStrategyTrigger,
) -> RadioRequestRecord {
    let is_en = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.config.engineer_language == "en"
    };
    let prompt = format_auto_strategy_prompt(&trigger, is_en);
    submit_radio_question(state, trigger.source_tag(), prompt)
}

fn format_auto_strategy_prompt(trigger: &AutoStrategyTrigger, is_en: bool) -> String {
    match trigger {
        AutoStrategyTrigger::LapInterval {
            completed_lap,
            total_laps,
            interval,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | Lap {completed_lap}/{total_laps}, every {interval}L] Give a concise periodic race-strategy update covering tyre wear/pace trend, fuel & ERS balance, nearby rival/teammate gaps, and pit window."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{completed_lap}/{total_laps}圈，每{interval}圈] 请结合胎耗与配速趋势、燃油与ERS净能耗、前后对手及队友差距与进站窗口，给出简明阶段性策略汇报。"
                )
            }
        }
        AutoStrategyTrigger::SafetyCar {
            lap,
            total_laps,
            is_vsc: false,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | SAFETY CAR deployed on Lap {lap}/{total_laps}] Immediately assess whether we should pit under SC (free/cheap stop), rival tyre age & pit risk, weather forecast, and target compound."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 安全车(SC)出动] 请立刻评估是否趁安全车窗口进站、周围对手胎龄与进站风险、天气预报及推荐换胎配方。"
                )
            }
        }
        AutoStrategyTrigger::SafetyCar {
            lap,
            total_laps,
            is_vsc: true,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | VSC deployed on Lap {lap}/{total_laps}] Immediately assess whether to pit under Virtual Safety Car, fuel/ERS saving opportunity, and rival gaps."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 虚拟安全车(VSC)出动] 请立刻评估是否趁VSC窗口进站、省油与ERS回收机会及前后对手差距。"
                )
            }
        }
        AutoStrategyTrigger::RedFlag { lap, total_laps } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | RED FLAG on Lap {lap}/{total_laps}] Remember: tyre changes and front wing repairs are FREE during a Red Flag. Recommend restart compound, damage repair plan, fuel/ERS setup, and remaining race strategy."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 红旗暂停] 注意：红旗期间可免费换胎并修复前翼损伤。请推荐重启发车轮胎配方、车损修复方案及剩余圈数策略。"
                )
            }
        }
        AutoStrategyTrigger::CarDamage {
            lap,
            total_laps,
            detail,
            terminal: true,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | TERMINAL MECHANICAL FAILURE on Lap {lap}/{total_laps}: {detail}] Do NOT call to pit. Give a concise retirement/mechanical-failure radio briefing and advise retiring safely."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 致命动力单元故障：{detail}] 不要呼叫进站！请直接播报退赛/机械故障简报并提醒安全退赛。"
                )
            }
        }
        AutoStrategyTrigger::CarDamage {
            lap,
            total_laps,
            detail,
            terminal: false,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | NEW CAR DAMAGE on Lap {lap}/{total_laps}: {detail}] Assess pace/balance impact, whether an immediate pit stop for repair/wing or tyre change is justified, and caution notes."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 新增车损：{detail}] 请评估对配速与平衡的影响，判断是否需要立刻进站维修/换翼或换胎，并给出驾驶注意事项。"
                )
            }
        }
        AutoStrategyTrigger::FinalLaps {
            completed_lap,
            remaining_laps,
            total_laps,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | FINAL STINT ({remaining_laps} laps remaining, completed Lap {completed_lap}/{total_laps})] Deliver final-laps push/defend plan: ERS deployment, fuel margin, tyre survival, penalties, and attack/defence deltas."
                )
            } else {
                format!(
                    "[自动策略播报 | 最后{remaining_laps}圈（已完成第{completed_lap}/{total_laps}圈）] 请给出冲刺/防守收官方案：ERS释放计划、燃油余量、轮胎坚持能力、罚时及攻防差距。"
                )
            }
        }
        AutoStrategyTrigger::WeatherChange {
            lap,
            total_laps,
            is_forecast: true,
            from_weather,
            to_weather,
            lead_time_min,
            rain_percentage,
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | WEATHER FORECAST ALERT on Lap {lap}/{total_laps}: currently {from_weather}, forecast {to_weather} ({rain_percentage}% rain) in ~{lead_time_min} min] Advise whether to extend or bring forward our pit stop to avoid a double stop, target compound (Dry/Inter/Wet), and rival tyre status."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 天气预报预警：当前{from_weather}，预计约{lead_time_min}分钟后转{to_weather}（降雨概率{rain_percentage}%）] 请评估是否延后或提前原定进站避免二次进站，给出干/半雨/全雨胎切换窗口与对手胎龄分析。"
                )
            }
        }
        AutoStrategyTrigger::WeatherChange {
            lap,
            total_laps,
            is_forecast: false,
            from_weather,
            to_weather,
            ..
        } => {
            if is_en {
                format!(
                    "[AUTO STRATEGY | LIVE WEATHER CHANGE on Lap {lap}/{total_laps}: {from_weather} -> {to_weather}] Track conditions are changing NOW. Immediately advise crossover timing for Dry/Inter/Wet tyres, pit stop call, and balance/brake-bias precautions."
                )
            } else {
                format!(
                    "[自动策略播报 | 第{lap}/{total_laps}圈 实时天气变化：{from_weather} → {to_weather}] 赛道天气已实时切换！请立刻评估干/半雨/全雨胎切换时机、是否需要进站换胎以及刹车平衡与驾驶注意事项。"
                )
            }
        }
    }
}

/// Submit a driver radio / MFD / UI question into the RadioHub.
/// Depending on `config.engineer_mode`, this routes to:
/// - `AntigravityCli`: warm persistent `agy --input-format stream-json` process (auto-wakes Antigravity + MCP)
/// - `Both` / `DeepseekApi`: async DeepSeek / OpenAI-compatible API call
/// - `McpOnly`: MCP inbox + SSE waiting for manual client pickup
pub fn submit_radio_question(
    state: &Arc<Mutex<AppState>>,
    source: &str,
    prompt_text: String,
) -> RadioRequestRecord {
    let (
        record,
        should_call_agy,
        should_call_llm,
        cfg,
        export_root,
        cache_dir,
        summary,
        hotlap_csv,
        player_idx,
        voice_cmds,
        recent_turns,
        session_track_opt,
        session_type_str,
        lap_num,
    ) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let track = guard.tracker.current_track_display();
        let session_track_opt = guard.tracker.session.as_ref().map(|_| track.clone());
        let session_type_str = guard
            .tracker
            .session
            .as_ref()
            .map(|s| session_type_name(s.session_type_id).to_string())
            .unwrap_or_else(|| "Session".to_string());
        let lap_num = guard
            .tracker
            .latest_lap
            .map(|l| l.current_lap_num)
            .unwrap_or(0);
        let will_call_agy = guard.config.engineer_mode.uses_agy_cli();
        let will_call_llm = !will_call_agy
            && guard.config.engineer_mode.uses_llm()
            && !guard.config.llm_api_key.is_empty();
        let initial_status = if will_call_agy || will_call_llm {
            RadioRequestStatus::ProcessingLlm
        } else {
            RadioRequestStatus::PendingMcp
        };
        let recent_turns = collect_recent_hot_turns(&guard);
        let rec = guard.radio_hub.create_request(
            source,
            prompt_text.clone(),
            track,
            lap_num,
            initial_status,
        );
        let cfg = guard.config.clone();
        let export_root = cfg.effective_export_dir(&guard.data_dir);
        let cache_dir = guard.cache_dir.clone();
        // Compute fresh P-2..P+2 rival & teammate time deltas right now on radio call.
        guard.tracker.refresh_race_position_now();
        let summary = guard.tracker.build_summary(&cfg, None);
        let hotlap_csv = guard.tracker.render_hotlap_csv(cfg.hotlap_selection);
        let player_idx = guard.tracker.player_car_index;
        let voice_cmds = guard.radio_hub.available_voice_commands().to_vec();
        guard.bump_ui_version();
        (
            rec,
            will_call_agy,
            will_call_llm,
            cfg,
            export_root,
            cache_dir,
            summary,
            hotlap_csv,
            player_idx,
            voice_cmds,
            recent_turns,
            session_track_opt,
            session_type_str,
            lap_num,
        )
    };

    let allow_mfd = !source.starts_with("auto_strategy:") || cfg.auto_strategy_allow_mfd_actions;
    let is_en = cfg.engineer_language == "en";
    let (effective_pid, persona_display_name, full_style_instruction) =
        resolve_persona_prompt_context(&cfg, &export_root);
    let style_hash = fnv1a64(
        format!(
            "{}|{}|{}|{}|{}",
            cfg.persona_cards_enabled,
            effective_pid,
            cfg.engineer_language,
            cfg.engineer_style.as_str(),
            full_style_instruction
        )
        .as_bytes(),
    );
    let hot_memory_context = if cfg.race_memory_enabled {
        Some(build_hot_memory_context(
            &export_root,
            &effective_pid,
            &persona_display_name,
            session_track_opt.as_deref(),
            &recent_turns,
            is_en,
        ))
    } else {
        None
    };

    if should_call_agy {
        let compact_style = cfg.short_style_continuation_reminder(&persona_display_name);
        let full_prompt = build_agy_radio_prompt_with_context(
            &cfg,
            &record.id,
            source,
            &prompt_text,
            &summary,
            allow_mfd,
            &full_style_instruction,
            hot_memory_context.as_deref(),
        );
        let compact_prompt = build_agy_radio_prompt_with_context(
            &cfg,
            &record.id,
            source,
            &prompt_text,
            &summary,
            allow_mfd,
            &compact_style,
            hot_memory_context.as_deref(),
        );
        let send_res = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.agy_bridge.send_turn_with_dedup(
                record.id.clone(),
                source.to_string(),
                full_prompt,
                compact_prompt,
                style_hash,
                cfg,
                Arc::clone(state),
            )
        };
        if let Err(err) = send_res {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.radio_hub.mark_error(&record.id, err);
            guard.bump_ui_version();
        }
        return record;
    }

    if should_call_llm {
        let st = Arc::clone(state);
        let req_id = record.id.clone();
        let question = prompt_text;
        let source_owned = source.to_string();
        let memory_ctx = MemoryQueryContext {
            export_root: export_root.clone(),
            persona_id: effective_pid.clone(),
            current_track: session_track_opt.clone(),
            hot_memory_context,
            resolved_style_instruction: Some(full_style_instruction),
            enable_memory_tool: cfg.race_memory_enabled,
        };
        let _ = thread::Builder::new()
            .name("f1-llm-engineer".to_string())
            .spawn(move || {
                match query_engineer_llm_with_memory(
                    &cfg,
                    &question,
                    &summary,
                    hotlap_csv.as_deref(),
                    &voice_cmds,
                    allow_mfd,
                    None,
                    Some(&memory_ctx),
                ) {
                    Ok(reply) => {
                        let audio_wav = synthesize_radio_wav(&cfg, &cache_dir, &reply.radio_reply)
                            .ok()
                            .flatten();

                        let mut extra_cmds = if allow_mfd {
                            reply.run_game_commands
                        } else {
                            Vec::new()
                        };
                        if allow_mfd
                            && let Some(single) = reply.run_game_command
                            && !single.trim().is_empty()
                        {
                            extra_cmds.push(single);
                        }

                        let reply_text_for_mem = reply.radio_reply.clone();
                        let reply_note = reply.memory_note.clone();

                        let actions_summary = {
                            let mut guard = st.lock().unwrap_or_else(|e| e.into_inner());
                            let dll_connected = guard.radio_hub.is_dll_connected();
                            let current_setup = guard.tracker.car_setup.clone();
                            let apply_mode = if allow_mfd {
                                "next_garage_or_pit"
                            } else {
                                "manual"
                            };
                            let linked_cmd_id = if reply.car_setup_patch.is_some()
                                || reply.pit_strategy_patch.is_some()
                            {
                                let cmd_req = AiCommandRequest {
                                    schema_version: 1,
                                    command_id: None,
                                    source: format!("llm:{}", cfg.llm_model),
                                    created_at_utc: None,
                                    apply_mode: apply_mode.to_string(),
                                    reason: reply.radio_reply.clone(),
                                    car_setup_patch: reply.car_setup_patch.clone(),
                                    pit_strategy_patch: reply.pit_strategy_patch.clone(),
                                };
                                let commands_dir = guard.config.commands_dir(&guard.data_dir);
                                guard
                                    .command_bridge
                                    .submit_with_bridge_hint(
                                        cmd_req,
                                        current_setup.as_ref(),
                                        &commands_dir,
                                        dll_connected && allow_mfd,
                                    )
                                    .ok()
                                    .map(|c| c.command_id)
                            } else {
                                None
                            };

                            let is_race = guard
                                .tracker
                                .session
                                .as_ref()
                                .map(|s| is_race_session(s.session_type_id));
                            let live_actions = if allow_mfd {
                                let mut actions = LiveGameActions::from_patches(
                                    linked_cmd_id.as_deref(),
                                    reply.car_setup_patch.as_ref(),
                                    reply.pit_strategy_patch.as_ref(),
                                    current_setup.as_ref(),
                                    &extra_cmds,
                                    true,
                                );
                                let _ = actions.filter_for_session(is_race);
                                actions
                            } else {
                                LiveGameActions::default()
                            };
                            let acts_str = summarize_live_actions(&live_actions);

                            guard.radio_hub.mark_replied(
                                Some(&req_id),
                                &format!("llm:{}", cfg.llm_model),
                                reply.radio_reply,
                                if reply.detailed_notes.is_empty() {
                                    None
                                } else {
                                    Some(reply.detailed_notes)
                                },
                                linked_cmd_id,
                                player_idx,
                                audio_wav,
                                live_actions,
                            );
                            guard.bump_ui_version();
                            acts_str
                        };

                        if cfg.race_memory_enabled && cfg.race_memory_auto_capture {
                            let tag = if source_owned.starts_with("auto_strategy:") {
                                source_owned.clone()
                            } else {
                                "radio".to_string()
                            };
                            let _ = append_radio_exchange(
                                &export_root,
                                cfg.effective_persona_id(),
                                &RadioMemoryEntry {
                                    track_name: session_track_opt
                                        .clone()
                                        .unwrap_or_else(|| "Unknown Track".to_string()),
                                    session_type: session_type_str.clone(),
                                    lap_num,
                                    tag,
                                    driver_prompt: question,
                                    engineer_reply: reply_text_for_mem,
                                    actions_summary,
                                },
                                is_en,
                            );
                        }
                        maybe_persist_llm_memory_note(
                            &cfg,
                            &export_root,
                            session_track_opt.as_deref(),
                            reply_note.as_ref(),
                        );
                    }
                    Err(err) => {
                        let mut guard = st.lock().unwrap_or_else(|e| e.into_inner());
                        guard.radio_hub.mark_error(&req_id, err);
                        guard.bump_ui_version();
                    }
                }
            });
    }

    record
}

/// Submit raw 16 kHz PCM WAV audio directly to an audio-capable OpenAI-compatible LLM API
/// (`SttProvider::NativeMultimodalAudio`), skipping local/cloud STT and backfilling `heard_transcript`.
pub fn submit_radio_audio_question(
    state: &Arc<Mutex<AppState>>,
    source: &str,
    wav_bytes: Vec<u8>,
    capture_summary: String,
) -> Result<RadioRequestRecord, String> {
    let (
        record,
        cfg,
        export_root,
        cache_dir,
        summary,
        hotlap_csv,
        player_idx,
        voice_cmds,
        recent_turns,
        session_track_opt,
        session_type_str,
        lap_num,
    ) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.config.engineer_mode.uses_llm() {
            return Err(
                "Native Multimodal Audio Passthrough requires an LLM API Engineer Mode (DeepSeek / OpenAI-Compatible API or Both)."
                    .to_string(),
            );
        }
        if guard.config.llm_api_key.is_empty() {
            return Err(
                "LLM API key is empty — configure your multimodal API key in Settings first."
                    .to_string(),
            );
        }
        let track = guard.tracker.current_track_display();
        let session_track_opt = guard.tracker.session.as_ref().map(|_| track.clone());
        let session_type_str = guard
            .tracker
            .session
            .as_ref()
            .map(|s| session_type_name(s.session_type_id).to_string())
            .unwrap_or_else(|| "Session".to_string());
        let lap_num = guard
            .tracker
            .latest_lap
            .map(|l| l.current_lap_num)
            .unwrap_or(0);
        let recent_turns = collect_recent_hot_turns(&guard);
        let placeholder = format!("[Audio radio call · {capture_summary}]");
        let rec = guard.radio_hub.create_request(
            source,
            placeholder,
            track,
            lap_num,
            RadioRequestStatus::ProcessingLlm,
        );
        let cfg = guard.config.clone();
        let export_root = cfg.effective_export_dir(&guard.data_dir);
        let cache_dir = guard.cache_dir.clone();
        guard.tracker.refresh_race_position_now();
        let summary = guard.tracker.build_summary(&cfg, None);
        let hotlap_csv = guard.tracker.render_hotlap_csv(cfg.hotlap_selection);
        let player_idx = guard.tracker.player_car_index;
        let voice_cmds = guard.radio_hub.available_voice_commands().to_vec();
        guard.bump_ui_version();
        (
            rec,
            cfg,
            export_root,
            cache_dir,
            summary,
            hotlap_csv,
            player_idx,
            voice_cmds,
            recent_turns,
            session_track_opt,
            session_type_str,
            lap_num,
        )
    };

    let allow_mfd = !source.starts_with("auto_strategy:") || cfg.auto_strategy_allow_mfd_actions;
    let is_en = cfg.engineer_language == "en";
    let (effective_pid, persona_display_name, full_style_instruction) =
        resolve_persona_prompt_context(&cfg, &export_root);
    let hot_memory_context = if cfg.race_memory_enabled {
        Some(build_hot_memory_context(
            &export_root,
            &effective_pid,
            &persona_display_name,
            session_track_opt.as_deref(),
            &recent_turns,
            is_en,
        ))
    } else {
        None
    };
    let memory_ctx = MemoryQueryContext {
        export_root: export_root.clone(),
        persona_id: effective_pid,
        current_track: session_track_opt.clone(),
        hot_memory_context,
        resolved_style_instruction: Some(full_style_instruction),
        enable_memory_tool: cfg.race_memory_enabled,
    };
    let st = Arc::clone(state);
    let req_id = record.id.clone();

    let _ = thread::Builder::new()
        .name("f1-llm-audio-engineer".to_string())
        .spawn(move || {
            match query_engineer_llm_with_memory(
                &cfg,
                "",
                &summary,
                hotlap_csv.as_deref(),
                &voice_cmds,
                allow_mfd,
                Some(&wav_bytes),
                Some(&memory_ctx),
            ) {
                Ok(reply) => {
                    let audio_wav = synthesize_radio_wav(&cfg, &cache_dir, &reply.radio_reply)
                        .ok()
                        .flatten();

                    let mut extra_cmds = if allow_mfd {
                        reply.run_game_commands
                    } else {
                        Vec::new()
                    };
                    if allow_mfd
                        && let Some(single) = reply.run_game_command
                        && !single.trim().is_empty()
                    {
                        extra_cmds.push(single);
                    }

                    let reply_text_for_mem = reply.radio_reply.clone();
                    let transcript_for_mem = reply.heard_transcript.trim().to_string();
                    let reply_note = reply.memory_note.clone();

                    let actions_summary = {
                        let mut guard = st.lock().unwrap_or_else(|e| e.into_inner());
                        let transcript = reply.heard_transcript.trim();
                        if !transcript.is_empty() {
                            guard
                                .radio_hub
                                .update_request_prompt(&req_id, transcript.to_string());
                            guard.radio_hub.last_heard_text = Some(transcript.to_string());
                        }
                        let dll_connected = guard.radio_hub.is_dll_connected();
                        let current_setup = guard.tracker.car_setup.clone();
                        let apply_mode = if allow_mfd {
                            "next_garage_or_pit"
                        } else {
                            "manual"
                        };
                        let linked_cmd_id =
                            if reply.car_setup_patch.is_some() || reply.pit_strategy_patch.is_some()
                            {
                                let cmd_req = AiCommandRequest {
                                    schema_version: 1,
                                    command_id: None,
                                    source: format!("llm-audio:{}", cfg.llm_model),
                                    created_at_utc: None,
                                    apply_mode: apply_mode.to_string(),
                                    reason: reply.radio_reply.clone(),
                                    car_setup_patch: reply.car_setup_patch.clone(),
                                    pit_strategy_patch: reply.pit_strategy_patch.clone(),
                                };
                                let commands_dir = guard.config.commands_dir(&guard.data_dir);
                                guard
                                    .command_bridge
                                    .submit_with_bridge_hint(
                                        cmd_req,
                                        current_setup.as_ref(),
                                        &commands_dir,
                                        dll_connected && allow_mfd,
                                    )
                                    .ok()
                                    .map(|c| c.command_id)
                            } else {
                                None
                            };

                        let is_race = guard
                            .tracker
                            .session
                            .as_ref()
                            .map(|s| is_race_session(s.session_type_id));
                        let live_actions = if allow_mfd {
                            let mut actions = LiveGameActions::from_patches(
                                linked_cmd_id.as_deref(),
                                reply.car_setup_patch.as_ref(),
                                reply.pit_strategy_patch.as_ref(),
                                current_setup.as_ref(),
                                &extra_cmds,
                                true,
                            );
                            let _ = actions.filter_for_session(is_race);
                            actions
                        } else {
                            LiveGameActions::default()
                        };
                        let acts_str = summarize_live_actions(&live_actions);

                        guard.radio_hub.mark_replied(
                            Some(&req_id),
                            &format!("llm-audio:{}", cfg.llm_model),
                            reply.radio_reply,
                            if reply.detailed_notes.is_empty() {
                                None
                            } else {
                                Some(reply.detailed_notes)
                            },
                            linked_cmd_id,
                            player_idx,
                            audio_wav,
                            live_actions,
                        );
                        guard.bump_ui_version();
                        acts_str
                    };

                    if cfg.race_memory_enabled && cfg.race_memory_auto_capture {
                        let _ = append_radio_exchange(
                            &export_root,
                            cfg.effective_persona_id(),
                            &RadioMemoryEntry {
                                track_name: session_track_opt
                                    .clone()
                                    .unwrap_or_else(|| "Unknown Track".to_string()),
                                session_type: session_type_str.clone(),
                                lap_num,
                                tag: "radio_audio".to_string(),
                                driver_prompt: if transcript_for_mem.is_empty() {
                                    "[audio radio call]".to_string()
                                } else {
                                    transcript_for_mem
                                },
                                engineer_reply: reply_text_for_mem,
                                actions_summary,
                            },
                            is_en,
                        );
                    }
                    maybe_persist_llm_memory_note(
                        &cfg,
                        &export_root,
                        session_track_opt.as_deref(),
                        reply_note.as_ref(),
                    );
                }
                Err(err) => {
                    let mut guard = st.lock().unwrap_or_else(|e| e.into_inner());
                    guard.radio_hub.last_stt_error = Some(err.clone());
                    guard.radio_hub.mark_error(&req_id, err);
                    guard.bump_ui_version();
                }
            }
        });

    Ok(record)
}

/// Reply back to F1 25 team radio (invoked by Antigravity via MCP `reply_to_radio` or REST)
/// and execute any included MFD / pit-stop / voice commands in-game.
#[allow(clippy::too_many_arguments)]
pub fn submit_external_radio_reply(
    state: &Arc<Mutex<AppState>>,
    request_id: Option<&str>,
    responder: &str,
    radio_reply: String,
    detailed_notes: Option<String>,
    car_setup_patch: Option<CarSetupPatch>,
    pit_strategy_patch: Option<PitStrategyPatch>,
    run_game_commands: Vec<String>,
) -> Result<(OutboundRadioItem, Option<String>), String> {
    if radio_reply.trim().is_empty() {
        return Err("radio_reply must not be empty".to_string());
    }
    let (cfg, cache_dir, player_idx) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.config.clone(),
            guard.cache_dir.clone(),
            guard.tracker.player_car_index,
        )
    };

    let audio_wav = synthesize_radio_wav(&cfg, &cache_dir, &radio_reply)
        .ok()
        .flatten();

    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let allow_mfd_setting = guard.config.auto_strategy_allow_mfd_actions;
    let mfd_blocked = guard
        .radio_hub
        .is_auto_strategy_mfd_blocked(request_id, allow_mfd_setting)
        || (request_id.is_none()
            && !allow_mfd_setting
            && guard
                .radio_hub
                .latest_pending_source()
                .is_some_and(|s| s.starts_with("auto_strategy:")));
    let dll_connected = guard.radio_hub.is_dll_connected();
    let current_setup = guard.tracker.car_setup.clone();
    let apply_mode = if mfd_blocked {
        "manual"
    } else {
        "next_garage_or_pit"
    };
    let linked_cmd_id = if car_setup_patch.is_some() || pit_strategy_patch.is_some() {
        let cmd_req = AiCommandRequest {
            schema_version: 1,
            command_id: None,
            source: responder.to_string(),
            created_at_utc: None,
            apply_mode: apply_mode.to_string(),
            reason: radio_reply.clone(),
            car_setup_patch: car_setup_patch.clone(),
            pit_strategy_patch: pit_strategy_patch.clone(),
        };
        let commands_dir = guard.config.commands_dir(&guard.data_dir);
        guard
            .command_bridge
            .submit_with_bridge_hint(
                cmd_req,
                current_setup.as_ref(),
                &commands_dir,
                dll_connected && !mfd_blocked,
            )
            .ok()
            .map(|c| c.command_id)
    } else {
        None
    };

    let is_race = guard
        .tracker
        .session
        .as_ref()
        .map(|s| is_race_session(s.session_type_id));
    let live_actions = if mfd_blocked {
        LiveGameActions::default()
    } else {
        let mut actions = LiveGameActions::from_patches(
            linked_cmd_id.as_deref(),
            car_setup_patch.as_ref(),
            pit_strategy_patch.as_ref(),
            current_setup.as_ref(),
            &run_game_commands,
            true,
        );
        let _ = actions.filter_for_session(is_race);
        actions
    };

    let acts_summary = summarize_live_actions(&live_actions);
    let reply_for_mem = radio_reply.clone();
    let matched_req = request_id
        .and_then(|id| guard.radio_hub.requests.iter().find(|r| r.id == id))
        .or_else(|| {
            guard
                .radio_hub
                .requests
                .iter()
                .rev()
                .find(|r| r.status != RadioRequestStatus::Replied)
        })
        .map(|r| (r.source.clone(), r.prompt_text.clone(), r.lap_number));

    let outbound = guard.radio_hub.mark_replied(
        request_id,
        responder,
        radio_reply,
        detailed_notes,
        linked_cmd_id.clone(),
        player_idx,
        audio_wav,
        live_actions,
    );

    let mem_task = if guard.config.race_memory_enabled && guard.config.race_memory_auto_capture {
        let track = guard
            .tracker
            .session
            .as_ref()
            .map(|_| guard.tracker.current_track_display())
            .unwrap_or_else(|| "Unknown Track".to_string());
        let stype = guard
            .tracker
            .session
            .as_ref()
            .map(|s| session_type_name(s.session_type_id).to_string())
            .unwrap_or_else(|| "Session".to_string());
        let (src, drv_prompt, lap) = matched_req.unwrap_or_else(|| {
            (
                responder.to_string(),
                String::new(),
                guard
                    .tracker
                    .latest_lap
                    .map(|l| l.current_lap_num)
                    .unwrap_or(0),
            )
        });
        let tag = if src.starts_with("auto_strategy:") {
            src
        } else {
            "radio".to_string()
        };
        Some((
            guard.config.effective_export_dir(&guard.data_dir),
            guard.config.effective_persona_id().to_string(),
            guard.config.engineer_language == "en",
            RadioMemoryEntry {
                track_name: track,
                session_type: stype,
                lap_num: lap,
                tag,
                driver_prompt: drv_prompt,
                engineer_reply: reply_for_mem,
                actions_summary: acts_summary,
            },
        ))
    } else {
        None
    };

    guard.bump_ui_version();
    drop(guard);

    if let Some((export_root, persona_id, is_en, entry)) = mem_task {
        let _ = append_radio_exchange(&export_root, &persona_id, &entry, is_en);
    }
    Ok((outbound, linked_cmd_id))
}

/// Stage and dispatch a live MFD / pit-stop command directly to the native DLL
/// (with an optional spoken radio confirmation).
pub fn execute_mfd_strategy_command(
    state: &Arc<Mutex<AppState>>,
    source: &str,
    reason: String,
    pit_strategy_patch: Option<PitStrategyPatch>,
    run_game_commands: Vec<String>,
    radio_reply: Option<String>,
) -> Result<(Option<QueuedAiCommand>, OutboundRadioItem), String> {
    let (cfg, cache_dir, player_idx) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .radio_hub
            .is_auto_strategy_mfd_blocked(None, guard.config.auto_strategy_allow_mfd_actions)
        {
            return Err(
                "MFD/pit actions are blocked during auto_strategy briefings (enable auto_strategy_allow_mfd_actions in Settings to allow)."
                    .to_string(),
            );
        }
        (
            guard.config.clone(),
            guard.cache_dir.clone(),
            guard.tracker.player_car_index,
        )
    };

    let spoken_text = radio_reply
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let audio_wav = spoken_text
        .as_deref()
        .and_then(|t| synthesize_radio_wav(&cfg, &cache_dir, t).ok().flatten());

    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard
        .radio_hub
        .is_auto_strategy_mfd_blocked(None, guard.config.auto_strategy_allow_mfd_actions)
    {
        return Err(
            "MFD/pit actions are blocked during auto_strategy briefings (enable auto_strategy_allow_mfd_actions in Settings to allow)."
                .to_string(),
        );
    }
    let dll_connected = guard.radio_hub.is_dll_connected();
    let current_setup = guard.tracker.car_setup.clone();
    let reason_for_mem = reason.clone();

    let cmd_record = if pit_strategy_patch.is_some() {
        let cmd_req = AiCommandRequest {
            schema_version: 1,
            command_id: None,
            source: source.to_string(),
            created_at_utc: None,
            apply_mode: "pit_stop_only".to_string(),
            reason: if reason.trim().is_empty() {
                "Live MFD / pit strategy command".to_string()
            } else {
                reason
            },
            car_setup_patch: None,
            pit_strategy_patch: pit_strategy_patch.clone(),
        };
        let commands_dir = guard.config.commands_dir(&guard.data_dir);
        let rec = guard.command_bridge.submit_with_bridge_hint(
            cmd_req,
            current_setup.as_ref(),
            &commands_dir,
            dll_connected,
        )?;
        if !rec.validation_errors.is_empty() {
            guard.bump_ui_version();
            return Err(format!(
                "MFD command validation failed: {}",
                rec.validation_errors.join("; ")
            ));
        }
        Some(rec)
    } else {
        None
    };

    let is_race = guard
        .tracker
        .session
        .as_ref()
        .map(|s| is_race_session(s.session_type_id));
    let mut live_actions = LiveGameActions::from_patches(
        cmd_record.as_ref().map(|c| c.command_id.as_str()),
        None,
        pit_strategy_patch.as_ref(),
        current_setup.as_ref(),
        &run_game_commands,
        true,
    );
    let skipped = live_actions.filter_for_session(is_race);
    if live_actions.is_empty() && spoken_text.is_none() {
        if !skipped.is_empty() {
            return Err(skipped.join(" "));
        }
        return Err("No executable MFD/pit actions or voice commands were specified.".to_string());
    }

    let acts_summary = summarize_live_actions(&live_actions);
    let spoken_for_mem = spoken_text.clone().unwrap_or(reason_for_mem);

    let outbound = if let Some(text) = spoken_text {
        guard.radio_hub.enqueue_standalone_radio(
            source,
            text,
            cmd_record.as_ref().map(|c| c.command_id.clone()),
            player_idx,
            audio_wav,
            live_actions,
        )
    } else {
        guard
            .radio_hub
            .enqueue_live_actions(player_idx, live_actions)
    };

    let mem_task = if guard.config.race_memory_enabled && guard.config.race_memory_auto_capture {
        let track = guard
            .tracker
            .session
            .as_ref()
            .map(|_| guard.tracker.current_track_display())
            .unwrap_or_else(|| "Unknown Track".to_string());
        let stype = guard
            .tracker
            .session
            .as_ref()
            .map(|s| session_type_name(s.session_type_id).to_string())
            .unwrap_or_else(|| "Session".to_string());
        let lap = guard
            .tracker
            .latest_lap
            .map(|l| l.current_lap_num)
            .unwrap_or(0);
        Some((
            guard.config.effective_export_dir(&guard.data_dir),
            guard.config.effective_persona_id().to_string(),
            guard.config.engineer_language == "en",
            RadioMemoryEntry {
                track_name: track,
                session_type: stype,
                lap_num: lap,
                tag: "mfd".to_string(),
                driver_prompt: String::new(),
                engineer_reply: spoken_for_mem,
                actions_summary: acts_summary,
            },
        ))
    } else {
        None
    };

    guard.bump_ui_version();
    drop(guard);

    if let Some((export_root, persona_id, is_en, entry)) = mem_task {
        let _ = append_radio_exchange(&export_root, &persona_id, &entry, is_en);
    }
    Ok((cmd_record, outbound))
}
