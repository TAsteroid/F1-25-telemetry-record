use std::sync::{Arc, Mutex};
use std::thread;

use crate::command_bridge::{AiCommandRequest, CarSetupPatch, PitStrategyPatch};
use crate::llm_client::query_engineer_llm;
use crate::radio_hub::{OutboundRadioItem, RadioRequestRecord, RadioRequestStatus};
use crate::state::AppState;
use crate::voice_io::synthesize_radio_wav;

/// Submit a driver radio / MFD / UI question into the RadioHub.
/// Depending on `config.engineer_mode`, this queues for MCP (Plan A) and/or spawns an async
/// DeepSeek / OpenAI-compatible API call (Plan B) that replies directly back to team radio.
pub fn submit_radio_question(
    state: &Arc<Mutex<AppState>>,
    source: &str,
    prompt_text: String,
) -> RadioRequestRecord {
    let (record, should_call_llm, cfg, cache_dir, summary, hotlap_csv, player_idx) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let track = guard.tracker.current_track_display();
        let lap_num = guard
            .tracker
            .latest_lap
            .map(|l| l.current_lap_num)
            .unwrap_or(0);
        let will_call_llm =
            guard.config.engineer_mode.uses_llm() && !guard.config.llm_api_key.is_empty();
        let initial_status = if will_call_llm {
            RadioRequestStatus::ProcessingLlm
        } else {
            RadioRequestStatus::PendingMcp
        };
        let rec = guard.radio_hub.create_request(
            source,
            prompt_text.clone(),
            track,
            lap_num,
            initial_status,
        );
        let cfg = guard.config.clone();
        let cache_dir = guard.cache_dir.clone();
        let summary = guard.tracker.build_summary(&cfg, None);
        let hotlap_csv = guard.tracker.render_hotlap_csv(cfg.hotlap_selection);
        let player_idx = guard.tracker.player_car_index;
        guard.bump_ui_version();
        (
            rec,
            will_call_llm,
            cfg,
            cache_dir,
            summary,
            hotlap_csv,
            player_idx,
        )
    };

    if should_call_llm {
        let st = Arc::clone(state);
        let req_id = record.id.clone();
        let question = prompt_text;
        let _ = thread::Builder::new()
            .name("f1-llm-engineer".to_string())
            .spawn(move || {
                match query_engineer_llm(&cfg, &question, &summary, hotlap_csv.as_deref()) {
                    Ok(reply) => {
                        let audio_wav = synthesize_radio_wav(&cfg, &cache_dir, &reply.radio_reply)
                            .ok()
                            .flatten();

                        let mut guard = st.lock().unwrap_or_else(|e| e.into_inner());
                        let linked_cmd_id = if reply.car_setup_patch.is_some()
                            || reply.pit_strategy_patch.is_some()
                        {
                            let cmd_req = AiCommandRequest {
                                schema_version: 1,
                                command_id: None,
                                source: format!("llm:{}", cfg.llm_model),
                                created_at_utc: None,
                                apply_mode: "next_garage_or_pit".to_string(),
                                reason: reply.radio_reply.clone(),
                                car_setup_patch: reply.car_setup_patch,
                                pit_strategy_patch: reply.pit_strategy_patch,
                            };
                            let commands_dir = guard.config.commands_dir(&guard.data_dir);
                            let current_setup = guard.tracker.car_setup.clone();
                            guard
                                .command_bridge
                                .submit(cmd_req, current_setup.as_ref(), &commands_dir)
                                .ok()
                                .map(|c| c.command_id)
                        } else {
                            None
                        };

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
                            reply.run_game_command,
                        );
                        guard.bump_ui_version();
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

/// Reply back to F1 25 team radio (invoked by Antigravity via MCP `reply_to_radio` or REST).
#[allow(clippy::too_many_arguments)]
pub fn submit_external_radio_reply(
    state: &Arc<Mutex<AppState>>,
    request_id: Option<&str>,
    responder: &str,
    radio_reply: String,
    detailed_notes: Option<String>,
    car_setup_patch: Option<CarSetupPatch>,
    pit_strategy_patch: Option<PitStrategyPatch>,
    run_game_command: Option<String>,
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
    let linked_cmd_id = if car_setup_patch.is_some() || pit_strategy_patch.is_some() {
        let cmd_req = AiCommandRequest {
            schema_version: 1,
            command_id: None,
            source: responder.to_string(),
            created_at_utc: None,
            apply_mode: "next_garage_or_pit".to_string(),
            reason: radio_reply.clone(),
            car_setup_patch,
            pit_strategy_patch,
        };
        let commands_dir = guard.config.commands_dir(&guard.data_dir);
        let current_setup = guard.tracker.car_setup.clone();
        guard
            .command_bridge
            .submit(cmd_req, current_setup.as_ref(), &commands_dir)
            .ok()
            .map(|c| c.command_id)
    } else {
        None
    };

    let outbound = guard.radio_hub.mark_replied(
        request_id,
        responder,
        radio_reply,
        detailed_notes,
        linked_cmd_id.clone(),
        player_idx,
        audio_wav,
        run_game_command,
    );
    guard.bump_ui_version();
    Ok((outbound, linked_cmd_id))
}
