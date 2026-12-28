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

/// Locate Swofty Launcher's root `config.json` from the addon's `data_dir`
/// (`<swofty_root>/addon-data/<addon_id>` -> `<swofty_root>/config.json`),
/// falling back to `SWOFTY_DATA_DIR/config.json` when explicitly set.
pub fn swofty_launcher_config_path(addon_data_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Some(parent) = addon_data_dir.parent()
        && parent.file_name().and_then(|n| n.to_str()) == Some("addon-data")
        && let Some(root) = parent.parent()
    {
        return Some(root.join("config.json"));
    }
    if let Some(env_dir) = std::env::var_os("SWOFTY_DATA_DIR")
        && !env_dir.is_empty()
    {
        return Some(std::path::PathBuf::from(env_dir).join("config.json"));
    }
    None
}

/// Detect whether Swofty Launcher's active UI language is Chinese (`zh*`, e.g. `zh-CN`).
/// Returns `false` (English) for all non-Chinese languages or when unset.
pub fn detect_swofty_ui_is_zh(addon_data_dir: &std::path::Path) -> bool {
    let Some(cfg_path) = swofty_launcher_config_path(addon_data_dir) else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(cfg_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    val.get("language")
        .and_then(Value::as_str)
        .is_some_and(|lang| lang.trim().to_ascii_lowercase().starts_with("zh"))
}

#[inline]
fn tr<'a>(zh: bool, en: &'a str, cn: &'a str) -> &'a str {
    if zh { cn } else { en }
}

fn sampling_mode_label(mode: SamplingMode, zh: bool) -> &'static str {
    if !zh {
        return mode.label();
    }
    match mode {
        SamplingMode::Hz5 => "5 Hz（约每 0.2s · 推荐）",
        SamplingMode::Hz10 => "10 Hz（约每 0.1s · 高密度）",
        SamplingMode::Distance12m => "每 12 米采样（按赛道距离）",
        SamplingMode::Distance15m => "每 15 米采样（紧凑距离）",
    }
}

fn engineer_mode_label(mode: EngineerMode, zh: bool) -> &'static str {
    if !zh {
        return mode.label();
    }
    match mode {
        EngineerMode::AntigravityCli => "CLI Agent + MCP（自动唤醒本地 CLI，推荐）",
        EngineerMode::DeepseekApi => "DeepSeek / OpenAI 兼容 API（纯 API 模式）",
        EngineerMode::Both => "双模式（API + 外部 MCP 客户端）",
        EngineerMode::McpOnly => "仅外部 MCP（手动接入 IDE / 外部客户端）",
    }
}

fn engineer_style_label(style: EngineerStyle, zh: bool) -> &'static str {
    if !zh {
        return style.label();
    }
    match style {
        EngineerStyle::Terse => "干练简短（仅核心现况与指令 · 默认）",
        EngineerStyle::Technical => "技术分析型（附简要遥测与胎耗依据）",
        EngineerStyle::Friendly => "亲和陪伴型（鼓励互动、解说更详细）",
        EngineerStyle::Custom => "自定义风格 / 角色卡",
    }
}

fn stt_provider_label(p: SttProvider, zh: bool) -> &'static str {
    match (p, zh) {
        (SttProvider::WindowsNative, false) => "Windows Built-in Speech (Free, Offline)",
        (SttProvider::WindowsNative, true) => "Windows 原生语音识别（免费、离线）",
        (SttProvider::OpenaiCompatible, false) => {
            "OpenAI-Compatible STT API (SiliconFlow / Groq / Whisper)"
        }
        (SttProvider::OpenaiCompatible, true) => {
            "OpenAI 兼容云端 STT API（SiliconFlow / Groq / Whisper）"
        }
        (SttProvider::WhisperCli, false) => "Local whisper-cli.exe",
        (SttProvider::WhisperCli, true) => "本地 whisper-cli.exe（离线高精度）",
        (SttProvider::NativeMultimodalAudio, false) => {
            "Native Multimodal Audio Passthrough (API Only · Skip STT)"
        }
        (SttProvider::NativeMultimodalAudio, true) => {
            "原生多模态音频直传（仅 API 模式 · 跳过 STT）"
        }
    }
}

fn tts_provider_label(p: TtsProvider, zh: bool) -> &'static str {
    match (p, zh) {
        (TtsProvider::WindowsSapi, false) => "Windows Local Offline Voice (SAPI / OneCore, Free)",
        (TtsProvider::WindowsSapi, true) => "Windows 本地离线语音（SAPI / OneCore / Edge，免费）",
        (TtsProvider::OpenaiCompatible, false) => "OpenAI-Compatible Cloud TTS (/audio/speech)",
        (TtsProvider::OpenaiCompatible, true) => "OpenAI 兼容云端 TTS (/audio/speech)",
        (TtsProvider::TextOnly, false) => "Text Only (Subtitles & UI Log)",
        (TtsProvider::TextOnly, true) => "仅文字（游戏内字幕与日志）",
    }
}

/// UI state owned by the Swofty RPC loop (active tab, last rendered version & locale).
pub struct UiController {
    pub active_tab: String,
    pub last_rendered_version: u64,
    pub last_rendered_zh: bool,
}

impl Default for UiController {
    fn default() -> Self {
        Self {
            active_tab: "live".to_string(),
            last_rendered_version: 0,
            last_rendered_zh: false,
        }
    }
}

impl UiController {
    /// Returns `true` if Swofty Launcher's language flipped since the last rendered view.
    pub fn check_language_changed(&self, state: &Arc<Mutex<AppState>>) -> bool {
        let data_dir = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.data_dir.clone()
        };
        detect_swofty_ui_is_zh(&data_dir) != self.last_rendered_zh
    }

    pub fn build_view(&mut self, state: &Arc<Mutex<AppState>>) -> Result<Value, String> {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        self.last_rendered_version = guard.ui_version_value();
        let zh = detect_swofty_ui_is_zh(&guard.data_dir);
        self.last_rendered_zh = zh;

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
            json!({ "text": tr(zh, "UDP Error", "UDP 异常"), "tone": "bad", "dot": true })
        } else if is_receiving {
            json!({
                "text": if zh {
                    format!("实时接收 · F1 {} (:{})", guard.tracker.udp_format, cfg.udp_port)
                } else {
                    format!("LIVE · F1 {} (:{})", guard.tracker.udp_format, cfg.udp_port)
                },
                "tone": "good",
                "dot": true
            })
        } else if let Some(port) = guard.udp_bound_port {
            json!({
                "text": if zh {
                    format!("监听中 :{port}")
                } else {
                    format!("LISTENING :{port}")
                },
                "tone": "accent",
                "dot": true
            })
        } else {
            json!({ "text": tr(zh, "Starting UDP…", "正在启动 UDP…"), "tone": "muted", "dot": true })
        };

        let mcp_pill = if !cfg.mcp_http_enabled {
            json!({ "text": tr(zh, "MCP HTTP Off", "MCP HTTP 已关闭"), "tone": "muted" })
        } else if guard.mcp_error.is_some() {
            json!({ "text": tr(zh, "MCP Port Error", "MCP 端口异常"), "tone": "bad", "dot": true })
        } else if let Some(port) = guard.mcp_bound_port {
            json!({ "text": format!("MCP :{port}"), "tone": "good", "dot": true })
        } else {
            json!({ "text": tr(zh, "Starting MCP…", "正在启动 MCP…"), "tone": "muted" })
        };

        let track_title = if guard.tracker.session.is_none()
            && guard
                .tracker
                .swofty_track_key
                .as_deref()
                .unwrap_or_default()
                .is_empty()
        {
            tr(zh, "Waiting for session", "等待进入赛段").to_string()
        } else {
            guard.tracker.current_track_display()
        };
        let subtitle_line = match &guard.tracker.session {
            Some(s) => {
                if zh {
                    format!(
                        "{} · {} · 赛道 {}°C / 气温 {}°C · {} 米",
                        session_type_name(s.session_type_id),
                        weather_name(s.weather_id),
                        s.track_temperature_c,
                        s.air_temperature_c,
                        s.track_length_m
                    )
                } else {
                    format!(
                        "{} · {} · Track {}°C / Air {}°C · {} m",
                        session_type_name(s.session_type_id),
                        weather_name(s.weather_id),
                        s.track_temperature_c,
                        s.air_temperature_c,
                        s.track_length_m
                    )
                }
            }
            None => {
                if zh {
                    format!(
                        "正在端口 {} 等待 F1 25 / F1 26 UDP 遥测数据（采样：{}）",
                        cfg.udp_port,
                        cfg.sampling_mode.as_str()
                    )
                } else {
                    format!(
                        "Waiting for F1 25 / F1 26 UDP packets on port {} (Sampling: {})",
                        cfg.udp_port,
                        cfg.sampling_mode.as_str()
                    )
                }
            }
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
                    { "label": tr(zh, "Export Dir", "导出目录"), "value": export_dir.display().to_string() },
                    { "label": tr(zh, "Sampling", "采样频率"), "value": cfg.sampling_mode.as_str() },
                    { "label": tr(zh, "Packets", "已收数据包"), "value": guard.tracker.packets_received.to_string() },
                    { "label": tr(zh, "Completed Laps", "已完成圈数"), "value": guard.tracker.completed_laps.len().to_string() }
                ],
                "buttons": [
                    { "id": "export_now", "label": tr(zh, "Export Now", "立即导出"), "icon": "save", "style": "primary" },
                    { "id": "open_exports", "label": tr(zh, "Open Folder", "打开目录"), "icon": "folder-open" },
                    { "id": "clear_session", "label": tr(zh, "Reset Session", "重置赛段"), "icon": "refresh" }
                ]
            }
        });

        let pending_radio = guard.radio_hub.pending_count();
        let mut tab_items = vec![
            json!({ "id": "live", "label": tr(zh, "Live", "实时遥测"), "icon": "gauge" }),
            json!({
                "id": "laps",
                "label": tr(zh, "Laps & Hotlap", "圈速与飞驰圈"),
                "icon": "timer",
                "badge": guard.tracker.completed_laps.len().to_string()
            }),
            json!({
                "id": "radio",
                "label": tr(zh, "Radio & AI", "电台与 AI"),
                "icon": "activity",
                "badge": pending_radio.to_string()
            }),
            json!({
                "id": "commands",
                "label": tr(zh, "AI Commands", "AI 指令"),
                "icon": "wrench",
                "badge": pending_cmds.to_string()
            }),
            json!({ "id": "settings", "label": tr(zh, "Settings", "设置"), "icon": "settings" }),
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
            blocks.push(json!({
                "text": {
                    "text": format!("{}: {err}", tr(zh, "UDP warning", "UDP 警告")),
                    "tone": "bad"
                }
            }));
        }
        if let Some(err) = &guard.mcp_error {
            blocks.push(json!({
                "text": {
                    "text": format!("{}: {err}", tr(zh, "MCP HTTP warning", "MCP HTTP 警告")),
                    "tone": "bad"
                }
            }));
        }
        if let Some(err) = &guard.last_export_error {
            blocks.push(json!({
                "text": {
                    "text": format!("{}: {err}", tr(zh, "Export warning", "导出警告")),
                    "tone": "warn"
                }
            }));
        }

        blocks.push(tabs);

        match self.active_tab.as_str() {
            "laps" => blocks.extend(build_laps_tab(&guard, zh)),
            "radio" => blocks.extend(build_radio_tab(&guard, zh)),
            "commands" => blocks.extend(build_commands_tab(&guard, engine_connected, zh)),
            "settings" => blocks.extend(build_settings_tab(&guard, zh)),
            _ => blocks.extend(build_live_tab(&guard, zh)),
        }

        let header_subtitle = if zh {
            format!(
                "UDP :{} · {} · 已完成 {} 圈",
                cfg.udp_port,
                cfg.sampling_mode.as_str(),
                guard.tracker.completed_laps.len()
            )
        } else {
            format!(
                "UDP :{} · {} · {} lap(s)",
                cfg.udp_port,
                cfg.sampling_mode.as_str(),
                guard.tracker.completed_laps.len()
            )
        };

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

        let zh = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            detect_swofty_ui_is_zh(&guard.data_dir)
        };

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
                    let target = cfg.effective_export_dir(&data_dir);
                    return Ok(json!({
                        "notice": if zh {
                            format!("遥测导出目录已更新为：{}", target.display())
                        } else {
                            format!("Telemetry export folder updated to: {}", target.display())
                        }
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
                        if zh {
                            format!(
                                "（已截断至 {} / {} 字符）",
                                crate::memory::MAX_CUSTOM_PERSONA_CHARS,
                                imported.raw_char_count
                            )
                        } else {
                            format!(
                                " (capped at {} / {} chars)",
                                crate::memory::MAX_CUSTOM_PERSONA_CHARS,
                                imported.raw_char_count
                            )
                        }
                    } else if zh {
                        format!("（{} 字符）", imported.raw_char_count)
                    } else {
                        format!(" ({} chars)", imported.raw_char_count)
                    };
                    return Ok(json!({
                        "notice": if zh {
                            format!(
                                "已导入角色卡“{}”[{}]{trunc_note}，回复风格已切换为自定义，并已初始化专属记忆空间：{}。",
                                imported.display_name,
                                imported.id,
                                imported.memory_dir.display()
                            )
                        } else {
                            format!(
                                "Imported persona '{}' [{}]{trunc_note}, switched Reply Style to Custom, and initialized isolated memory space at {}.",
                                imported.display_name,
                                imported.id,
                                imported.memory_dir.display()
                            )
                        }
                    }));
                }
            }
            return Ok(json!("none"));
        }

        if let Some(submit) = event.get("submit") {
            match submit["form"].as_str() {
                Some("settings_form") => {
                    return apply_settings_submit(state, &submit["values"], zh);
                }
                Some("persona_memory_settings_form") => {
                    return apply_persona_memory_settings_submit(state, &submit["values"], zh);
                }
                Some(
                    "ai_mode_settings_form"
                    | "cli_settings_form"
                    | "api_settings_form"
                    | "voice_io_settings_form"
                    | "ai_voice_settings_form",
                ) => {
                    return apply_ai_voice_settings_submit(state, &submit["values"], zh);
                }
                Some("auto_strategy_settings_form") => {
                    return apply_auto_strategy_settings_submit(state, &submit["values"], zh);
                }
                Some("radio_ask_form") => {
                    let prompt = submit["values"]["prompt"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if prompt.is_empty() {
                        return Ok(json!({
                            "notice": tr(
                                zh,
                                "Please enter a question for the AI Race Engineer.",
                                "请输入想问 AI 赛道工程师的问题。"
                            )
                        }));
                    }
                    let rec = submit_radio_question(state, "ui", prompt);
                    return Ok(json!({
                        "notice": if zh {
                            format!("已发送电台请求 {}（状态：{:?}）。", rec.id, rec.status)
                        } else {
                            format!("Sent radio request {} (status: {:?}).", rec.id, rec.status)
                        }
                    }));
                }
                _ => return Ok(json!("none")),
            }
        }

        if let Some(click_id) = event["click"]["id"].as_str() {
            return handle_click(state, click_id, zh);
        }

        Ok(json!("none"))
    }
}

fn build_live_tab(guard: &AppState, zh: bool) -> Vec<Value> {
    let lap_num = guard
        .tracker
        .latest_lap
        .map(|l| {
            if l.car_position > 0 {
                if zh {
                    format!("P{} · 第 {} 圈", l.car_position, l.current_lap_num)
                } else {
                    format!("P{} · Lap {}", l.car_position, l.current_lap_num)
                }
            } else if zh {
                format!("第 {} 圈", l.current_lap_num)
            } else {
                format!("Lap {}", l.current_lap_num)
            }
        })
        .unwrap_or_else(|| tr(zh, "No Lap", "暂无圈数").to_string());
    let cur_time = guard
        .tracker
        .latest_lap
        .map(|l| format_lap_time_ms(l.current_lap_time_ms))
        .unwrap_or_else(|| "--:--.---".to_string());
    let cur_dist = guard
        .tracker
        .latest_lap
        .map(|l| {
            if zh {
                format!(
                    "{:.0} m · {} 个采样点",
                    l.lap_distance_m.max(0.0),
                    guard.tracker.current_trace_samples()
                )
            } else {
                format!(
                    "{:.0} m · {} samples",
                    l.lap_distance_m.max(0.0),
                    guard.tracker.current_trace_samples()
                )
            }
        })
        .unwrap_or_else(|| tr(zh, "Waiting for car on track", "等待赛车驶上赛道").to_string());

    let (compound_str, age_hint) = match guard.tracker.latest_status {
        Some(st) => (
            format!(
                "{} ({})",
                actual_tyre_compound_name(st.actual_tyre_compound),
                visual_tyre_compound_name(st.visual_tyre_compound)
            ),
            if zh {
                format!("胎龄：{} 圈", st.tyres_age_laps)
            } else {
                format!("Age: {} laps", st.tyres_age_laps)
            },
        ),
        None => (
            "-".to_string(),
            tr(zh, "No status packet yet", "尚未收到状态数据包").to_string(),
        ),
    };

    let (fuel_val, fuel_hint) = match guard.tracker.latest_status {
        Some(st) => (
            format!("{:.1} kg", st.fuel_in_tank_kg),
            if zh {
                format!(
                    "余量 {:+.2} 圈 · {}",
                    st.fuel_remaining_laps,
                    fuel_mix_name(st.fuel_mix)
                )
            } else {
                format!(
                    "{:+.2} laps rem · {}",
                    st.fuel_remaining_laps,
                    fuel_mix_name(st.fuel_mix)
                )
            },
        ),
        None => (
            "-".to_string(),
            tr(zh, "Fuel telemetry pending", "等待燃油遥测数据").to_string(),
        ),
    };

    let (ers_val, ers_progress, ers_hint) = match guard.tracker.latest_status {
        Some(st) => {
            let pct = (st.ers_store_energy_j / 4_000_000.0).clamp(0.0, 1.0);
            let dep_mj = st.ers_deployed_this_lap_j / 1_000_000.0;
            let harv_mj = (st.ers_harvested_mguk_j + st.ers_harvested_mguh_j) / 1_000_000.0;
            let mode =
                ers_deploy_mode_name_for_format(st.ers_deploy_mode, guard.tracker.udp_format);
            (
                format!("{:.0}%", pct * 100.0),
                pct,
                if zh {
                    format!("{mode} · 释放 {dep_mj:.2} / 回收 {harv_mj:.2} MJ")
                } else {
                    format!("{mode} · Dep {dep_mj:.2} / Harv {harv_mj:.2} MJ")
                },
            )
        }
        None => (
            "-".to_string(),
            0.0,
            tr(zh, "ERS pending", "等待 ERS 数据").to_string(),
        ),
    };

    let tiles = json!({
        "tiles": [
            { "label": lap_num, "value": cur_time, "hint": cur_dist, "icon": "timer" },
            { "label": tr(zh, "Tyre Compound", "轮胎配方"), "value": compound_str, "hint": age_hint, "icon": "car" },
            { "label": tr(zh, "Fuel", "燃油"), "value": fuel_val, "hint": fuel_hint, "icon": "gauge" },
            { "label": tr(zh, "ERS Store", "ERS 电量"), "value": ers_val, "hint": ers_hint, "progress": ers_progress, "tone": "accent", "icon": "zap" }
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
    let wheel_labels = [
        ("FL", "左前胎 (FL)", 2),
        ("FR", "右前胎 (FR)", 3),
        ("RL", "左后胎 (RL)", 0),
        ("RR", "右后胎 (RR)", 1),
    ];
    let meters: Vec<Value> = wheel_labels
        .iter()
        .map(|(label_en, label_cn, idx)| {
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
                if zh {
                    format!("{w:.1}% · 胎芯 {temp}°C（胎面 {surf_t}°C）· {p:.1} PSI")
                } else {
                    format!("{w:.1}% · {temp}°C core ({surf_t}°C surf) · {p:.1} PSI")
                }
            } else if zh {
                format!("{w:.1}% 磨损 · 胎芯 {temp}°C")
            } else {
                format!("{w:.1}% wear · {temp}°C core")
            };
            json!({
                "label": if zh { (*label_cn).to_string() } else { format!("{label_en} Tyre") },
                "value": w,
                "max": 100.0,
                "text": text,
                "tone": tone
            })
        })
        .collect();

    let setup_facts: Vec<Value> = match &guard.tracker.car_setup {
        Some(s) => vec![
            json!({ "label": tr(zh, "Wings (F / R)", "前后翼 (前 / 后)"), "value": format!("{} / {}", s.front_wing, s.rear_wing) }),
            json!({ "label": tr(zh, "Diff (On / Off)", "差速器 (给油 / 收油)"), "value": format!("{}% / {}%", s.on_throttle_diff_pct, s.off_throttle_diff_pct) }),
            json!({ "label": tr(zh, "Camber (F / R)", "外倾角 (前 / 后)"), "value": format!("{:.2}° / {:.2}°", s.front_camber, s.rear_camber) }),
            json!({ "label": tr(zh, "Toe (F / R)", "前束角 (前 / 后)"), "value": format!("{:.2}° / {:.2}°", s.front_toe, s.rear_toe) }),
            json!({ "label": tr(zh, "Suspension (F / R)", "悬挂硬度 (前 / 后)"), "value": format!("{} / {}", s.front_suspension, s.rear_suspension) }),
            json!({ "label": tr(zh, "ARB (F / R)", "防倾杆 (前 / 后)"), "value": format!("{} / {}", s.front_anti_roll_bar, s.rear_anti_roll_bar) }),
            json!({ "label": tr(zh, "Ride Height (F / R)", "离地间隙 (前 / 后)"), "value": format!("{} / {}", s.front_ride_height, s.rear_ride_height) }),
            json!({ "label": tr(zh, "Brakes (Press / Bias / EB)", "刹车 (压力 / 平衡 / 引擎制动)"), "value": format!("{}% / {}% / {}%", s.brake_pressure_pct, s.brake_bias_pct, s.engine_braking_pct) }),
            json!({ "label": tr(zh, "Tyre PSI (FL/FR/RL/RR)", "胎压 PSI (FL/FR/RL/RR)"), "value": format!("{:.1} / {:.1} / {:.1} / {:.1}", s.tyre_pressure_psi.fl, s.tyre_pressure_psi.fr, s.tyre_pressure_psi.rl, s.tyre_pressure_psi.rr) }),
        ],
        None => vec![json!({
            "label": tr(zh, "Car Setup", "车辆调教"),
            "value": tr(
                zh,
                "Waiting for PacketCarSetupData (enter track or garage in F1 25)",
                "等待车辆调教数据包（请在 F1 25 中进入赛道或车库）"
            )
        })],
    };

    let grid = json!({
        "grid": {
            "columns": [1, 1],
            "blocks": [
                {
                    "card": {
                        "title": tr(zh, "Live Tyre Wear, Temps & Hot Pressure", "实时轮胎磨损、胎温与热胎压"),
                        "blocks": [{ "meters": meters }]
                    }
                },
                {
                    "card": {
                        "title": tr(zh, "Active Car Setup (PacketCarSetupData)", "当前车辆调教 (PacketCarSetupData)"),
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
                "label": tr(zh, "Fitted Set", "当前装配轮胎"),
                "value": if zh {
                    format!(
                        "#{} · {} ({}) · 磨损 {}% · 剩余 {} / {} 圈寿命",
                        fitted.index,
                        fitted.visual_compound,
                        fitted.actual_compound,
                        fitted.wear_pct,
                        fitted.life_span_laps,
                        fitted.usable_life_laps
                    )
                } else {
                    format!(
                        "#{} · {} ({}) · {}% wear · {} / {} laps life",
                        fitted.index,
                        fitted.visual_compound,
                        fitted.actual_compound,
                        fitted.wear_pct,
                        fitted.life_span_laps,
                        fitted.usable_life_laps
                    )
                }
            }));
        }
        for c in &ts.available_summary {
            let fitted_tag = if c.fitted_count > 0 {
                tr(zh, " [Fitted]", " [使用中]")
            } else {
                ""
            };
            let detail = if c.available_unfitted > 0 {
                let best_wear = c
                    .best_unfitted_wear_pct
                    .map(|w| {
                        if zh {
                            format!(" · 最佳磨损 {w}%")
                        } else {
                            format!(" · best {w}% wear")
                        }
                    })
                    .unwrap_or_default();
                let max_life = c
                    .max_unfitted_life_span_laps
                    .map(|l| {
                        if zh {
                            format!(" · 最长 {l} 圈寿命")
                        } else {
                            format!(" · max {l}L life")
                        }
                    })
                    .unwrap_or_default();
                if zh {
                    format!(
                        "{} 套可用（{} 新 / {} 旧）{best_wear}{max_life}{fitted_tag}",
                        c.available_unfitted, c.fresh_unfitted, c.used_unfitted
                    )
                } else {
                    format!(
                        "{} spare ({} fresh / {} used){best_wear}{max_life}{fitted_tag}",
                        c.available_unfitted, c.fresh_unfitted, c.used_unfitted
                    )
                }
            } else if zh {
                format!("0 套可用{fitted_tag}")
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
                    "title": tr(zh, "Available Tyre Sets (PacketTyreSetsData)", "可用轮胎库存 (PacketTyreSetsData)"),
                    "blocks": [{ "facts": set_facts }]
                }
            }));
        }
    }

    if let Some(d) = guard.tracker.latest_damage {
        let mut fault_flags = Vec::new();
        if d.drs_fault {
            fault_flags.push(tr(zh, "DRS FAULT", "DRS 故障"));
        }
        if d.ers_fault {
            fault_flags.push(tr(zh, "ERS FAULT", "ERS 故障"));
        }
        if d.engine_blown {
            fault_flags.push(tr(zh, "ENGINE BLOWN", "爆缸"));
        }
        if d.engine_seized {
            fault_flags.push(tr(zh, "ENGINE SEIZED", "引擎卡死"));
        }
        let faults_text = if fault_flags.is_empty() {
            tr(zh, "None (OK)", "无故障（正常）").to_string()
        } else {
            fault_flags.join(" · ")
        };
        let damage_facts = vec![
            json!({
                "label": tr(zh, "Aero (FLW / FRW / RW)", "空力受损 (左前翼 / 右前翼 / 尾翼)"),
                "value": format!("{}% / {}% / {}%", d.front_left_wing_damage_pct, d.front_right_wing_damage_pct, d.rear_wing_damage_pct)
            }),
            json!({
                "label": tr(zh, "Body (Floor / Diffuser / Sidepod)", "车身受损 (底板 / 扩散器 / 侧箱)"),
                "value": format!("{}% / {}% / {}%", d.floor_damage_pct, d.diffuser_damage_pct, d.sidepod_damage_pct)
            }),
            json!({
                "label": tr(zh, "Tyre Damage (FL/FR/RL/RR)", "轮胎受损 (FL/FR/RL/RR)"),
                "value": format!("{}% / {}% / {}% / {}%", d.tyres_damage_pct[2], d.tyres_damage_pct[3], d.tyres_damage_pct[0], d.tyres_damage_pct[1])
            }),
            json!({
                "label": tr(zh, "Blisters / Brakes (FL/FR/RL/RR)", "起泡 / 刹车受损 (FL/FR/RL/RR)"),
                "value": if zh {
                    format!(
                        "起泡 {}·{}·{}·{}% | 刹车 {}·{}·{}·{}%",
                        d.tyre_blisters_pct[2], d.tyre_blisters_pct[3], d.tyre_blisters_pct[0], d.tyre_blisters_pct[1],
                        d.brakes_damage_pct[2], d.brakes_damage_pct[3], d.brakes_damage_pct[0], d.brakes_damage_pct[1]
                    )
                } else {
                    format!(
                        "Blister {}·{}·{}·{}% | Brake {}·{}·{}·{}%",
                        d.tyre_blisters_pct[2], d.tyre_blisters_pct[3], d.tyre_blisters_pct[0], d.tyre_blisters_pct[1],
                        d.brakes_damage_pct[2], d.brakes_damage_pct[3], d.brakes_damage_pct[0], d.brakes_damage_pct[1]
                    )
                }
            }),
            json!({
                "label": tr(zh, "System Faults", "系统故障"),
                "value": faults_text
            }),
            json!({
                "label": tr(zh, "Gearbox / Engine Dmg", "变速箱 / 引擎受损"),
                "value": if zh {
                    format!("变速箱 {}% · 引擎 {}%", d.gearbox_damage_pct, d.engine_damage_pct)
                } else {
                    format!("GBX {}% · ENG {}%", d.gearbox_damage_pct, d.engine_damage_pct)
                }
            }),
            json!({
                "label": tr(zh, "PU Wear (ICE / MGU-H / MGU-K)", "动力单元损耗 (ICE / MGU-H / MGU-K)"),
                "value": format!("{}% / {}% / {}%", d.engine_ice_wear_pct, d.engine_mguh_wear_pct, d.engine_mguk_wear_pct)
            }),
            json!({
                "label": tr(zh, "PU Wear (ES / CE / TC)", "动力单元损耗 (ES / CE / TC)"),
                "value": format!("{}% / {}% / {}%", d.engine_es_wear_pct, d.engine_ce_wear_pct, d.engine_tc_wear_pct)
            }),
        ];
        out.push(json!({
            "card": {
                "title": tr(zh, "Car Damage & Power Unit Durability", "车辆损伤与动力单元耐久度"),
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
                if zh {
                    format!(" ({:+}圈)", rival.laps_delta)
                } else {
                    format!(" ({:+}L)", rival.laps_delta)
                }
            } else {
                String::new()
            };
            let status_tag = if !rival.result_status.is_empty() && rival.result_status != "Active" {
                format!(" · {}", rival.result_status)
            } else {
                String::new()
            };
            if zh {
                format!(
                    "{}{:+.3}s{} · {} (胎龄 {} 圈) · {} · {} 停{}{}",
                    name_prefix,
                    rival.delta_seconds,
                    lap_tag,
                    rival.visual_tyre_compound.as_deref().unwrap_or("?"),
                    rival.tyres_age_laps.unwrap_or(0),
                    rival.pit_status,
                    rival.num_pit_stops,
                    status_tag,
                    if rival.penalties_s > 0 {
                        format!(" · 罚时 +{}s", rival.penalties_s)
                    } else {
                        String::new()
                    }
                )
            } else {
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
            }
        };
        let mut gap_facts = vec![json!({
            "label": tr(zh, "Current Position", "当前名次"),
            "value": if zh {
                format!(
                    "P{} / {} · 距领跑 +{:.3}s · 进站：{} 次 · 罚时：{}s",
                    rp.current_position,
                    rp.total_active_cars,
                    rp.delta_to_leader_s,
                    rp.num_pit_stops,
                    rp.penalties_s
                )
            } else {
                format!(
                    "P{} / {} · Leader +{:.3}s · Stops: {} · Penalties: {}s",
                    rp.current_position,
                    rp.total_active_cars,
                    rp.delta_to_leader_s,
                    rp.num_pit_stops,
                    rp.penalties_s
                )
            }
        })];
        for rival in rp.cars_ahead.iter().rev() {
            let tm_tag = if rival.is_teammate {
                tr(zh, " ★ Teammate", " ★ 队友")
            } else {
                ""
            };
            gap_facts.push(json!({
                "label": if zh {
                    format!("前车 P{} ({}){}", rival.position, rival.relative_position, tm_tag)
                } else {
                    format!("Ahead P{} ({}){}", rival.position, rival.relative_position, tm_tag)
                },
                "value": format_rival_value(rival)
            }));
        }
        for rival in &rp.cars_behind {
            let tm_tag = if rival.is_teammate {
                tr(zh, " ★ Teammate", " ★ 队友")
            } else {
                ""
            };
            gap_facts.push(json!({
                "label": if zh {
                    format!("后车 P{} (+{}){}", rival.position, rival.relative_position, tm_tag)
                } else {
                    format!("Behind P{} (+{}){}", rival.position, rival.relative_position, tm_tag)
                },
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
                "label": if zh {
                    format!("队友 P{} ({})", tm.position, rel_str)
                } else {
                    format!("Teammate P{} ({})", tm.position, rel_str)
                },
                "value": format_rival_value(tm)
            }));
        }
        out.push(json!({
            "card": {
                "title": if zh {
                    format!("名次、前后车距与队友状态（第 {} 圈快照）", rp.current_lap_num)
                } else {
                    format!(
                        "Race Position, Rival Gaps & Teammate (Lap {} Snapshot)",
                        rp.current_lap_num
                    )
                },
                "blocks": [{ "facts": gap_facts }]
            }
        }));
    }

    if let Some(s) = &guard.tracker.session {
        let mut strategy_facts = vec![json!({
            "label": tr(zh, "Safety Car / Track Status", "安全车 / 赛道状态"),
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
                "label": tr(zh, "Game Pit Window", "游戏建议进站窗口"),
                "value": if zh {
                    format!(
                        "理想第 {} 圈 · 最晚第 {} 圈 · 出站预计 P{}",
                        s.pit_stop_window_ideal_lap,
                        s.pit_stop_window_latest_lap,
                        s.pit_stop_rejoin_position
                    )
                } else {
                    format!(
                        "Ideal Lap {} · Latest Lap {} · Rejoin P{}",
                        s.pit_stop_window_ideal_lap,
                        s.pit_stop_window_latest_lap,
                        s.pit_stop_rejoin_position
                    )
                }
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
                    if zh {
                        format!(
                            "+{}分 {}（降雨 {}%，赛道 {}°C）",
                            f.time_offset_min, f.weather, f.rain_percentage, f.track_temperature_c
                        )
                    } else {
                        format!(
                            "+{}m {} ({}% rain, {}°C)",
                            f.time_offset_min, f.weather, f.rain_percentage, f.track_temperature_c
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("  →  ");
            strategy_facts.push(json!({
                "label": if zh {
                    format!("天气预报 ({})", forecast_accuracy_name(s.forecast_accuracy_id))
                } else {
                    format!("Weather Forecast ({})", forecast_accuracy_name(s.forecast_accuracy_id))
                },
                "value": line
            }));
        }

        out.push(json!({
            "card": {
                "title": tr(zh, "Race Weather Forecast & Strategy Context", "正赛天气预报与策略上下文"),
                "blocks": [{ "facts": strategy_facts }]
            }
        }));
    }

    out
}

fn build_laps_tab(guard: &AppState, zh: bool) -> Vec<Value> {
    if guard.tracker.completed_laps.is_empty() {
        return vec![json!({
            "card": {
                "title": tr(zh, "No completed laps yet", "尚无已完成圈速"),
                "blocks": [
                    {
                        "text": {
                            "text": tr(
                                zh,
                                "Drive a lap in F1 25 with UDP Telemetry enabled (Port 20777, Format 2025 or 2026). Completed laps will automatically appear here and export summary.json + hotlap.csv.",
                                "请在 F1 25 中开启 UDP 遥测（端口 20777，格式 2025 或 2026）并跑完一圈。完成的圈速会自动显示在此处，并导出 summary.json 与 hotlap.csv。"
                            ),
                            "tone": "muted"
                        }
                    }
                ]
            }
        })];
    }

    let selected_lap_num = guard
        .tracker
        .select_hotlap(guard.config.hotlap_selection)
        .map(|(l, _)| l.summary.lap_number);

    let columns = vec![
        json!({ "key": "lap", "title": tr(zh, "Lap", "圈数"), "sort": true, "width": 64 }),
        json!({ "key": "time", "title": tr(zh, "Lap Time", "圈速"), "sort": true, "width": 105 }),
        json!({ "key": "sectors", "title": "S1 / S2 / S3", "width": 175 }),
        json!({ "key": "compound", "title": tr(zh, "Tyre", "轮胎"), "width": 95 }),
        json!({ "key": "wear", "title": tr(zh, "Max ΔWear", "最大单圈磨损"), "width": 95 }),
        json!({ "key": "temp", "title": tr(zh, "Peak Core", "峰值胎芯温"), "width": 95 }),
        json!({ "key": "status", "title": tr(zh, "Status", "状态"), "width": 115 }),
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
                (tr(zh, "HOTLAP CSV", "最快圈 CSV"), "good")
            } else if !s.valid {
                (tr(zh, "Invalid", "无效圈"), "warn")
            } else {
                (tr(zh, "Valid", "有效圈"), "muted")
            };

            let sectors_text = format!(
                "{:.2} / {:.2} / {:.2}",
                s.sector1_ms as f64 / 1000.0,
                s.sector2_ms as f64 / 1000.0,
                s.sector3_ms as f64 / 1000.0
            );

            json!({
                "id": format!("lap_{}", s.lap_number),
                "title": if zh {
                    format!("第 {} 圈 · {}", s.lap_number, s.lap_time_str)
                } else {
                    format!("Lap {} · {}", s.lap_number, s.lap_time_str)
                },
                "subtitle": if zh {
                    format!("{} 个采样点 ({})", s.sample_count, s.sampling_mode)
                } else {
                    format!("{} samples ({})", s.sample_count, s.sampling_mode)
                },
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
                            { "label": tr(zh, "Lap Time", "圈速"), "value": s.lap_time_str },
                            { "label": tr(zh, "Samples", "采样点数"), "value": format!("{} ({})", s.sample_count, s.sampling_mode) }
                        ]
                    },
                    {
                        "facts": [
                            { "label": tr(zh, "Valid Lap", "有效圈"), "value": if s.valid { tr(zh, "Yes", "是") } else { tr(zh, "No (Invalidated)", "否（成绩无效）") } },
                            { "label": tr(zh, "Wear End (FL/FR/RL/RR)", "结束磨损 (FL/FR/RL/RR)"), "value": format!("{:.1}% / {:.1}% / {:.1}% / {:.1}%", s.tyres.wear_end_pct.fl, s.tyres.wear_end_pct.fr, s.tyres.wear_end_pct.rl, s.tyres.wear_end_pct.rr) },
                            { "label": tr(zh, "Wear Delta (FL/FR/RL/RR)", "本圈磨损增量 (FL/FR/RL/RR)"), "value": format!("+{:.2}% / +{:.2}% / +{:.2}% / +{:.2}%", s.tyres.wear_delta_pct.fl, s.tyres.wear_delta_pct.fr, s.tyres.wear_delta_pct.rl, s.tyres.wear_delta_pct.rr) },
                            { "label": tr(zh, "Core Max (FL/FR/RL/RR)", "胎芯最高温 (FL/FR/RL/RR)"), "value": format!("{}°C / {}°C / {}°C / {}°C", s.tyres.inner_temp_max_c.fl, s.tyres.inner_temp_max_c.fr, s.tyres.inner_temp_max_c.rl, s.tyres.inner_temp_max_c.rr) },
                            { "label": tr(zh, "Core Avg (FL/FR/RL/RR)", "胎芯平均温 (FL/FR/RL/RR)"), "value": format!("{:.1}°C / {:.1}°C / {:.1}°C / {:.1}°C", s.tyres.inner_temp_avg_c.fl, s.tyres.inner_temp_avg_c.fr, s.tyres.inner_temp_avg_c.rl, s.tyres.inner_temp_avg_c.rr) },
                            { "label": tr(zh, "Fuel", "燃油"), "value": if zh {
                                format!("{:.2} kg（余 {:+.2} 圈）· {} · 本圈耗油 {:.2} kg", s.strategy.fuel_in_tank_kg, s.strategy.fuel_remaining_laps, if s.strategy.fuel_mix.is_empty() { "-" } else { s.strategy.fuel_mix.as_str() }, s.strategy.fuel_used_kg)
                            } else {
                                format!("{:.2} kg ({:+.2} laps) · {} · Used {:.2} kg", s.strategy.fuel_in_tank_kg, s.strategy.fuel_remaining_laps, if s.strategy.fuel_mix.is_empty() { "-" } else { s.strategy.fuel_mix.as_str() }, s.strategy.fuel_used_kg)
                            } },
                            { "label": "ERS", "value": if zh {
                                format!("{:.1}% ({}) · 释放 {:.2} / 回收 {:.2} / 净值 {:+.2} MJ (N:{:.0}% M:{:.0}% H:{:.0}% O:{:.0}%)", s.strategy.ers_store_pct, s.strategy.ers_deploy_mode, s.strategy.ers_deployed_mj, s.strategy.ers_harvested_total_mj, s.strategy.ers_net_energy_mj, s.strategy.ers_deploy_mode_pct.none, s.strategy.ers_deploy_mode_pct.medium, s.strategy.ers_deploy_mode_pct.hotlap, s.strategy.ers_deploy_mode_pct.overtake)
                            } else {
                                format!("{:.1}% ({}) · Dep {:.2} / Harv {:.2} / Net {:+.2} MJ (N:{:.0}% M:{:.0}% H:{:.0}% O:{:.0}%)", s.strategy.ers_store_pct, s.strategy.ers_deploy_mode, s.strategy.ers_deployed_mj, s.strategy.ers_harvested_total_mj, s.strategy.ers_net_energy_mj, s.strategy.ers_deploy_mode_pct.none, s.strategy.ers_deploy_mode_pct.medium, s.strategy.ers_deploy_mode_pct.hotlap, s.strategy.ers_deploy_mode_pct.overtake)
                            } }
                        ]
                    },
                    {
                        "buttons": [
                            {
                                "id": format!("select_lap:{}", s.lap_number),
                                "label": tr(zh, "Export This Lap as hotlap.csv", "将本圈导出为 hotlap.csv"),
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

fn build_commands_tab(guard: &AppState, engine_connected: bool, zh: bool) -> Vec<Value> {
    let engine_connected = engine_connected || guard.radio_hub.is_dll_connected();
    let export_dir = guard.config.effective_export_dir(&guard.data_dir);
    let mcp_url = format!("http://127.0.0.1:{}/mcp", guard.config.mcp_http_port);
    let pending_file = export_dir.join("commands").join("pending_setup.json");

    let bridge_card = json!({
        "card": {
            "title": tr(zh, "AI Race Engineer MCP & Live MFD Bridge", "AI 赛道工程师 MCP 与实时 MFD 桥接"),
            "pills": [
                if engine_connected {
                    json!({ "text": tr(zh, "Native DLL Live MFD Connected", "原生 DLL 实时 MFD 已连接"), "tone": "good", "dot": true })
                } else {
                    json!({ "text": tr(zh, "Staging Mode (Start F1 25 via Swofty for Live MFD)", "暂存模式（请通过 Swofty 启动 F1 25 启用实时 MFD）"), "tone": "accent", "dot": true })
                }
            ],
            "blocks": [
                {
                    "facts": [
                        { "label": tr(zh, "Streamable HTTP MCP", "Streamable HTTP MCP 地址"), "value": mcp_url },
                        { "label": tr(zh, "Live In-Game MFD Tools", "游戏内实时 MFD 工具"), "value": "execute_mfd_command · reply_to_radio · propose_setup_change" },
                        { "label": tr(zh, "File Command Inbox", "文件指令收件箱"), "value": pending_file.display().to_string() },
                        { "label": tr(zh, "Engine Bridge Queue", "引擎桥接队列"), "value": export_dir.join("commands").join("command_queue.json").display().to_string() }
                    ]
                },
                {
                    "buttons": [
                        { "id": "write_mcp_config", "label": tr(zh, "Generate mcp_config.example.json", "生成 mcp_config.example.json"), "icon": "save" },
                        { "id": "reload_pending_file", "label": tr(zh, "Reload pending_setup.json", "重新加载 pending_setup.json"), "icon": "refresh" },
                        { "id": "mark_all_applied", "label": tr(zh, "Mark All Applied", "全部标记已应用"), "icon": "circle-check" },
                        { "id": "clear_commands", "label": tr(zh, "Clear Queue", "清空队列"), "icon": "trash" }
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
                    "title": tr(zh, "No AI setup or MFD commands yet", "暂无 AI 调教或 MFD 指令"),
                    "blocks": [{
                        "text": {
                            "text": tr(
                                zh,
                                "Ask your AI Race Engineer (Antigravity MCP or DeepSeek Radio) to call `execute_mfd_command` / `propose_setup_change` or drop a JSON patch into commands/pending_setup.json. Live MFD/pit actions execute directly in F1 25; garage setup diffs appear here.",
                                "让你的 AI 赛道工程师（CLI MCP 或 API 电台）调用 `execute_mfd_command` / `propose_setup_change`，或将 JSON 补丁放入 commands/pending_setup.json。实时 MFD/进站指令会直接在 F1 25 内执行，车库调教差异会显示在此处。"
                            ),
                            "tone": "muted"
                        }
                    }]
                }
            }),
        ];
    }

    let columns = vec![
        json!({ "key": "id", "title": tr(zh, "Command ID", "指令 ID"), "width": 150 }),
        json!({ "key": "mode", "title": tr(zh, "Apply Mode", "执行模式"), "width": 130 }),
        json!({ "key": "changes", "title": tr(zh, "Diff Summary", "变更摘要") }),
        json!({ "key": "status", "title": tr(zh, "Status", "状态"), "width": 130 }),
    ];

    let rows: Vec<Value> = guard
        .command_bridge
        .commands
        .iter()
        .rev()
        .map(|cmd| {
            let (st_text, st_tone) = match cmd.status {
                CommandStatus::StagedManualOrDll => (tr(zh, "Staged", "待应用"), "accent"),
                CommandStatus::QueuedForEngineBridge => (tr(zh, "Queued (DLL)", "已入队 (DLL)"), "good"),
                CommandStatus::Applied => (tr(zh, "Applied", "已应用"), "muted"),
                CommandStatus::Rejected => (tr(zh, "Rejected", "已拒绝"), "bad"),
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
                        { "label": tr(zh, "Source", "来源"), "value": cmd.source },
                        { "label": tr(zh, "Apply Mode", "执行模式"), "value": cmd.apply_mode },
                        { "label": tr(zh, "Reason", "原因"), "value": if cmd.reason.is_empty() { "-" } else { &cmd.reason } }
                    ]
                }),
            ];
            if !cmd.validation_errors.is_empty() {
                detail_blocks.push(json!({
                    "text": {
                        "text": if zh {
                            format!("校验错误：{}", cmd.validation_errors.join(" | "))
                        } else {
                            format!("Validation errors: {}", cmd.validation_errors.join(" | "))
                        },
                        "tone": "bad"
                    }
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
                detail_blocks.push(json!({ "label": tr(zh, "IN-GAME EXECUTION LOG", "游戏内执行日志") }));
                detail_blocks.push(json!({
                    "text": { "text": cmd.execution_results.join("\n"), "tone": log_tone }
                }));
            }
            if !live_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": tr(zh, "LIVE MFD / PIT STOP (AUTO-EXECUTED IN-GAME)", "实时 MFD / 进站设置（已在游戏内自动执行）") }));
                detail_blocks.push(json!({ "facts": live_diff_facts }));
            }
            if !garage_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": tr(zh, "GARAGE SETUP (MANUAL IN CAR SETUP SCREEN)", "车库调教（需在车辆调教界面手动修改）") }));
                detail_blocks.push(json!({ "facts": garage_diff_facts }));
            }
            if !advisory_diff_facts.is_empty() {
                detail_blocks.push(json!({ "label": tr(zh, "DRIVER WHEEL / ADVISORY", "方向盘操作 / 驾驶建议") }));
                detail_blocks.push(json!({ "facts": advisory_diff_facts }));
            }
            if matches!(
                cmd.status,
                CommandStatus::StagedManualOrDll | CommandStatus::QueuedForEngineBridge
            ) {
                if !garage_diff_facts.is_empty() {
                    detail_blocks.push(json!({
                        "text": {
                            "text": tr(
                                zh,
                                "Garage Car Setup sliders cannot be auto-written into F1 25's Car Setup menu — apply the Garage Setup values manually in the garage, then click Mark as Applied.",
                                "车库调教滑块无法自动写入 F1 25 的车辆调教界面——请在车库中手动应用上述数值，然后点击“标记已应用”。"
                            ),
                            "tone": "warn"
                        }
                    }));
                }
                detail_blocks.push(json!({
                    "buttons": [{
                        "id": format!("apply_cmd:{}", cmd.command_id),
                        "label": tr(zh, "Mark as Applied", "标记已应用"),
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

fn build_settings_tab(guard: &AppState, zh: bool) -> Vec<Value> {
    let cfg = &guard.config;
    let effective_dir = cfg.effective_export_dir(&guard.data_dir);

    let folder_card = json!({
        "card": {
            "title": tr(zh, "Telemetry Storage Location", "遥测数据存储位置"),
            "blocks": [
                {
                    "facts": [
                        { "label": tr(zh, "Active Export Folder", "当前导出目录"), "value": effective_dir.display().to_string() },
                        { "label": tr(zh, "Latest Files", "最新导出文件"), "value": "latest/summary.json & latest/hotlap.csv" }
                    ]
                },
                {
                    "buttons": [
                        {
                            "id": "pick_export_dir",
                            "label": tr(zh, "Choose Folder…", "选择文件夹…"),
                            "icon": "folder-open",
                            "style": "primary",
                            "kind": {
                                "pick": {
                                    "title": tr(zh, "Select telemetry export folder", "选择遥测数据导出目录"),
                                    "extensions": [],
                                    "folders": true,
                                    "multiple": false
                                }
                            }
                        },
                        {
                            "id": "reset_export_dir",
                            "label": tr(zh, "Use Default Folder", "恢复默认目录"),
                            "icon": "undo"
                        },
                        {
                            "id": "open_exports",
                            "label": tr(zh, "Open in Explorer", "在资源管理器中打开"),
                            "icon": "folder-open"
                        }
                    ]
                }
            ]
        }
    });

    let form = json!({
        "card": {
            "title": tr(zh, "Capture, Sampling & MCP Server Settings", "遥测采集、采样率与 MCP 服务设置"),
            "blocks": [{
                "form": {
                    "id": "settings_form",
                    "columns": 2,
                    "apply": tr(zh, "Save Settings", "保存设置"),
                    "fields": [
                        {
                            "number": {
                                "id": "udp_port",
                                "label": tr(zh, "F1 25 UDP Port", "F1 25 UDP 端口"),
                                "value": cfg.udp_port,
                                "min": 1024,
                                "max": 65535,
                                "step": 1,
                                "help": tr(zh, "Match Telemetry Settings -> UDP Port in F1 25 (default 20777).", "需与 F1 25 遥测设置中的 UDP 端口一致（默认 20777）。")
                            }
                        },
                        {
                            "select": {
                                "id": "sampling_mode",
                                "label": tr(zh, "Hotlap Sampling Rate", "最快圈采样频率"),
                                "value": cfg.sampling_mode.as_str(),
                                "options": [
                                    { "value": "5hz", "label": sampling_mode_label(SamplingMode::Hz5, zh) },
                                    { "value": "10hz", "label": sampling_mode_label(SamplingMode::Hz10, zh) },
                                    { "value": "distance_12m", "label": sampling_mode_label(SamplingMode::Distance12m, zh) },
                                    { "value": "distance_15m", "label": sampling_mode_label(SamplingMode::Distance15m, zh) }
                                ],
                                "help": tr(zh, "Controls row density of hotlap.csv (default: 5 Hz).", "控制 hotlap.csv 的采样密度（默认 5 Hz）。")
                            }
                        },
                        {
                            "number": {
                                "id": "recent_laps_window",
                                "label": tr(zh, "Recent Laps in summary.json", "summary.json 保留最近圈数"),
                                "value": cfg.recent_laps_window,
                                "min": 1,
                                "max": 20,
                                "step": 1,
                                "unit": tr(zh, "laps", "圈"),
                                "help": tr(zh, "How many recent completed laps to include in summary.json (recommended 3-5).", "在 summary.json 中包含最近完成的圈数（推荐 3–5 圈）。")
                            }
                        },
                        {
                            "select": {
                                "id": "hotlap_selection",
                                "label": tr(zh, "Auto hotlap.csv Selection", "自动导出 hotlap.csv 规则"),
                                "value": cfg.hotlap_selection.as_str(),
                                "options": [
                                    { "value": "fastest_valid", "label": tr(zh, "Fastest Valid Lap (fallback: latest)", "最快有效圈（无则取最新圈）") },
                                    { "value": "latest_completed", "label": tr(zh, "Latest Completed Lap", "最新完成圈") }
                                ]
                            }
                        },
                        {
                            "text": {
                                "id": "custom_export_dir",
                                "label": tr(zh, "Custom Export Directory Path", "自定义导出目录路径"),
                                "value": cfg.custom_export_dir,
                                "placeholder": tr(zh, "Leave empty for Swofty default exports folder", "留空则使用 Swofty 默认导出目录"),
                                "help": tr(zh, "You can also pick a folder using the Choose Folder button above.", "也可以点击上方“选择文件夹”按钮选取。")
                            }
                        },
                        {
                            "text": {
                                "id": "udp_forward_addr",
                                "label": tr(zh, "Optional UDP Forward Target", "可选 UDP 转发目标地址"),
                                "value": cfg.udp_forward_addr,
                                "placeholder": tr(zh, "e.g. 127.0.0.1:20778 (blank = disabled)", "例如 127.0.0.1:20778（留空即关闭）"),
                                "help": tr(zh, "Forward raw UDP packets to SimHub or another dashboard app.", "将原始 UDP 数据包转发给 SimHub 或其他仪表盘软件。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "mcp_http_enabled",
                                "label": tr(zh, "Enable Built-in MCP Server (127.0.0.1)", "启用内置 MCP 服务 (127.0.0.1)"),
                                "value": cfg.mcp_http_enabled,
                                "help": tr(zh, "Exposes Streamable HTTP MCP at /mcp and REST /api/v1/* on localhost.", "在本机提供 Streamable HTTP MCP (/mcp) 与 REST 接口 (/api/v1/*)。")
                            }
                        },
                        {
                            "number": {
                                "id": "mcp_http_port",
                                "label": tr(zh, "MCP / Local API Port", "MCP / 本地 API 端口"),
                                "value": cfg.mcp_http_port,
                                "min": 1024,
                                "max": 65535,
                                "step": 1,
                                "help": tr(zh, "Default 20779 -> http://127.0.0.1:20779/mcp", "默认 20779 -> http://127.0.0.1:20779/mcp")
                            }
                        },
                        {
                            "toggle": {
                                "id": "save_per_lap_csv",
                                "label": tr(zh, "Archive Individual Per-Lap CSVs", "归档每一圈的独立 CSV"),
                                "value": cfg.save_per_lap_csv,
                                "help": tr(zh, "Also save sessions/<session>/laps/lap_XX.csv for every completed lap.", "同时将每圈明细保存至 sessions/<session>/laps/lap_XX.csv。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "watch_command_file",
                                "label": tr(zh, "Watch commands/pending_setup.json", "监听 commands/pending_setup.json"),
                                "value": cfg.watch_command_file,
                                "help": tr(zh, "Automatically ingest and validate AI setup JSON files dropped into commands/.", "自动读取并校验放入 commands/ 目录的 AI 调教 JSON 文件。")
                            }
                        }
                    ]
                }
            }]
        }
    });

    let ai_mode_card = json!({
        "card": {
            "title": tr(zh, "AI Race Engineer — Mode, Language & Reply Style", "AI 赛道工程师 — 接入模式、语言与回复风格"),
            "blocks": [{
                "form": {
                    "id": "ai_mode_settings_form",
                    "columns": 2,
                    "apply": tr(zh, "Save Mode & Style", "保存模式与风格"),
                    "fields": [
                        {
                            "select": {
                                "id": "engineer_mode",
                                "label": tr(zh, "AI Engineer Mode", "AI 工程师接入模式"),
                                "value": cfg.engineer_mode.as_str(),
                                "options": [
                                    { "value": "antigravity_cli", "label": engineer_mode_label(EngineerMode::AntigravityCli, zh) },
                                    { "value": "deepseek_api", "label": engineer_mode_label(EngineerMode::DeepseekApi, zh) },
                                    { "value": "mcp_only", "label": engineer_mode_label(EngineerMode::McpOnly, zh) },
                                    { "value": "both", "label": engineer_mode_label(EngineerMode::Both, zh) }
                                ],
                                "help": tr(zh, "Pick your backend and click Save — only matching configuration cards will be shown below.", "选择接入方式并点击保存——下方仅显示对应的配置卡片。")
                            }
                        },
                        {
                            "select": {
                                "id": "engineer_language",
                                "label": tr(zh, "Radio Reply Language", "电台回复语言"),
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
                                "label": tr(zh, "Radio Reply Style", "电台回复风格"),
                                "value": cfg.engineer_style.as_str(),
                                "options": [
                                    { "value": "terse", "label": engineer_style_label(EngineerStyle::Terse, zh) },
                                    { "value": "technical", "label": engineer_style_label(EngineerStyle::Technical, zh) },
                                    { "value": "friendly", "label": engineer_style_label(EngineerStyle::Friendly, zh) },
                                    { "value": "custom", "label": engineer_style_label(EngineerStyle::Custom, zh) }
                                ],
                                "help": tr(zh, "Controls response length and tone across CLI, LLM API, and MCP. TTS speaks full reply; game subtitles auto-cap at 240B.", "控制 CLI、LLM API 与 MCP 的回复长度和语气。语音会完整播报，游戏内字幕自动限制 240 字节。")
                            }
                        },
                        {
                            "text": {
                                "id": "engineer_custom_style_prompt",
                                "label": tr(zh, "Custom Style / Persona Note (Optional)", "自定义风格 / 补充提示词（可选）"),
                                "value": cfg.engineer_custom_style_prompt,
                                "placeholder": tr(zh, "e.g. Call me Boss; always report gap to car ahead & tyre core temps.", "例如：叫我老板；每次回复必报与前车差距和四轮胎芯温。"),
                                "help": tr(zh, "Appended to presets or persona.md, or used as the full style in Custom mode (max 8000 chars). For multi-line character cards, use Import Persona (.md) below.", "会附加到预设风格或 persona.md 之后，在“自定义风格”模式下作为完整风格说明（最多 8000 字符）。多行角色卡请开启下方角色卡功能并导入 .md。")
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
                if zh {
                    format!("{}（默认）", p.display_name)
                } else {
                    format!("{} (default)", p.display_name)
                }
            } else if zh {
                format!(
                    "{} [{}] · {} 条记忆",
                    p.display_name, p.id, p.memory_stats.total_entries
                )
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
                    tr(zh, "Classic Style · Memory ON", "经典风格 · 记忆已开启")
                } else {
                    tr(zh, "Classic Style Mode", "经典风格模式")
                },
                "tone": "accent"
            })
        } else if ap.truncated {
            json!({
                "text": if zh {
                    format!("已截断 · {}/{} 字符", ap.effective_char_count, crate::memory::MAX_CUSTOM_PERSONA_CHARS)
                } else {
                    format!("Truncated · {}/{} chars", ap.effective_char_count, crate::memory::MAX_CUSTOM_PERSONA_CHARS)
                },
                "tone": "warn",
                "dot": true
            })
        } else if ap.has_persona_file {
            json!({
                "text": if zh {
                    format!("{} · {} 字符", ap.display_name, ap.effective_char_count)
                } else {
                    format!("{} · {} chars", ap.display_name, ap.effective_char_count)
                },
                "tone": "good",
                "dot": true
            })
        } else {
            json!({
                "text": if zh {
                    format!("{}（内置默认）", ap.display_name)
                } else {
                    format!("{} (Built-in)", ap.display_name)
                },
                "tone": "accent"
            })
        };
        let file_summary = if ap.has_persona_file {
            if zh {
                format!(
                    "{}（{} / {} 字符{}）",
                    ap.persona_path.display(),
                    ap.effective_char_count,
                    crate::memory::MAX_CUSTOM_PERSONA_CHARS,
                    if ap.truncated {
                        format!("，原文 {} 字符已截断", ap.raw_char_count)
                    } else {
                        String::new()
                    }
                )
            } else {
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
            }
        } else if zh {
            format!(
                "尚未创建 persona.md — 点击“编辑角色卡 (.md)”可在 {} 生成模板",
                ap.persona_path.display()
            )
        } else {
            format!(
                "No persona.md yet — click Edit Persona (.md) to create template at {}",
                ap.persona_path.display()
            )
        };
        let mem_summary = if zh {
            format!(
                "{} · 车手档案：{} · 赛道笔记：{}（{} 条）· 比赛周末：{}（{} 条）· {}",
                if cfg.race_memory_enabled {
                    "已启用"
                } else {
                    "已关闭"
                },
                ap.memory_stats.driver_notes,
                ap.memory_stats.track_files,
                ap.memory_stats.track_entries,
                ap.memory_stats.weekend_files,
                ap.memory_stats.weekend_entries,
                ap.memory_dir.display()
            )
        } else {
            format!(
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
            )
        };
        (pill, file_summary, mem_summary)
    } else {
        (
            json!({ "text": tr(zh, "Classic Style Mode", "经典风格模式"), "tone": "accent" }),
            tr(zh, "Default persona", "默认角色").to_string(),
            tr(zh, "No memory entries yet", "暂无记忆记录").to_string(),
        )
    };

    let mut persona_facts = Vec::new();
    if cfg.persona_cards_enabled {
        persona_facts.push(json!({ "label": tr(zh, "Active Persona Card", "当前角色卡"), "value": persona_file_fact }));
    }
    persona_facts.push(
        json!({ "label": tr(zh, "Race Memory Space", "赛事记忆空间"), "value": memory_fact }),
    );

    let mut persona_form_fields = vec![json!({
        "toggle": {
            "id": "persona_cards_enabled",
            "label": tr(zh, "Enable Engineer Persona Cards (.md)", "启用工程师角色卡管理 (.md)"),
            "value": cfg.persona_cards_enabled,
            "help": tr(
                zh,
                "OFF (default): uses classic Reply Style + inline prompt above. ON: enables multi-persona .md character cards (max 8,000 chars) with isolated per-persona memory spaces.",
                "关闭（默认）：沿用上方经典回复风格与单行提示词。开启：启用多角色 .md 角色卡（最多 8,000 字符）及各自独立的专属记忆空间。"
            )
        }
    })];
    if cfg.persona_cards_enabled {
        persona_form_fields.push(json!({
            "select": {
                "id": "active_persona_id",
                "label": tr(zh, "Active Engineer Persona", "当前启用工程师角色"),
                "value": cfg.active_persona_id,
                "options": persona_options,
                "help": tr(
                    zh,
                    "Each persona has its own persona.md (max 8,000 chars) and isolated memory/ folder. Switching personas resets the active CLI thread.",
                    "每个角色拥有独立的 persona.md（最多 8,000 字符）与专属 memory/ 目录。切换角色时会自动重置当前 CLI 对话上下文。"
                )
            }
        }));
    }
    persona_form_fields.push(json!({
        "toggle": {
            "id": "race_memory_enabled",
            "label": tr(zh, "Enable On-Demand Race Memory", "启用按需赛事记忆检索"),
            "value": cfg.race_memory_enabled,
            "help": tr(
                zh,
                "Exposes the `race_memory` tool to both CLI+MCP and API (Function Calling) so the engineer recalls past sessions, setups, and notes on demand.",
                "向 CLI+MCP 与 API（Function Calling）开放 `race_memory` 工具，让工程师按需检索过往赛事、调教与车手习惯。"
            )
        }
    }));
    persona_form_fields.push(json!({
        "toggle": {
            "id": "race_memory_auto_capture",
            "label": tr(zh, "Auto-Record Session Summaries & Radio Logs", "自动记录赛段总结与电台日志"),
            "value": cfg.race_memory_auto_capture,
            "help": tr(
                zh,
                "Automatically appends compact Markdown session summaries (0 LLM cost) and radio/MFD logs into memory.",
                "在赛段结束或切换时自动生成精简 Markdown 总结（零额外 LLM 消耗），并记录关键电台与 MFD 操作。"
            )
        }
    }));

    let mut persona_buttons = Vec::new();
    if cfg.persona_cards_enabled {
        persona_buttons.push(json!({
            "id": "pick_persona_md",
            "label": tr(zh, "Import Persona (.md)…", "导入角色卡 (.md)…"),
            "icon": "upload",
            "style": "primary",
            "kind": {
                "pick": {
                    "title": tr(zh, "Import Engineer Persona Markdown (.md / .txt)", "导入工程师角色卡 Markdown 文件 (.md / .txt)"),
                    "extensions": ["md", "markdown", "txt"],
                    "folders": false,
                    "multiple": false
                }
            }
        }));
        persona_buttons.push(json!({
            "id": "open_persona_file",
            "label": tr(zh, "Edit Persona (.md)", "编辑角色卡 (.md)"),
            "icon": "pencil"
        }));
    }
    persona_buttons.push(json!({
        "id": "open_persona_memory_dir",
        "label": tr(zh, "Open Memory Folder", "打开记忆文件夹"),
        "icon": "folder-open"
    }));
    if cfg.persona_cards_enabled {
        persona_buttons.push(json!({
            "id": "reload_persona_md",
            "label": tr(zh, "Reload Persona", "重新加载角色卡"),
            "icon": "refresh"
        }));
    }
    persona_buttons.push(json!({
        "id": "archive_weekend_memory",
        "label": tr(zh, "Archive Weekend Log", "归档周末记忆日志"),
        "icon": "eraser"
    }));
    if cfg.persona_cards_enabled && cfg.active_persona_id != crate::memory::DEFAULT_PERSONA_ID {
        persona_buttons.push(json!({
            "id": "delete_active_persona",
            "label": tr(zh, "Delete Persona (Recycle Bin)", "删除角色卡（移至回收站）"),
            "icon": "trash"
        }));
    }

    let persona_memory_card = json!({
        "card": {
            "title": tr(zh, "Engineer Persona Cards & Race Memory", "工程师角色卡与赛事记忆"),
            "pill": persona_pill,
            "blocks": [
                {
                    "facts": persona_facts
                },
                {
                    "form": {
                        "id": "persona_memory_settings_form",
                        "columns": 2,
                        "apply": tr(zh, "Save Persona & Memory", "保存角色与记忆设置"),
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
                "text": if zh {
                    format!("已验证 · {} 个模型", probe.models.len())
                } else {
                    format!("Verified · {} model(s)", probe.models.len())
                },
                "tone": "good",
                "dot": true
            })
        } else if guard.cli_probe_error.is_some() {
            json!({ "text": tr(zh, "CLI Check Failed", "CLI 检测失败"), "tone": "bad", "dot": true })
        } else {
            json!({ "text": tr(zh, "Click Detect CLI & Fetch Models", "请点击“检测 CLI 并获取模型”"), "tone": "accent" })
        };

        let mcp_pill = if let Some(mcp_st) = &guard.cli_mcp_status {
            if mcp_st.mcp_registered && mcp_st.url_matches && mcp_st.permissions_allowed {
                json!({ "text": tr(zh, "MCP Ready", "MCP 已就绪"), "tone": "good", "dot": true })
            } else if mcp_st.mcp_registered {
                json!({ "text": tr(zh, "MCP Partial", "MCP 部分配置"), "tone": "warn", "dot": true })
            } else {
                json!({ "text": tr(zh, "MCP Not Registered", "MCP 未注册"), "tone": "warn" })
            }
        } else {
            json!({ "text": tr(zh, "MCP Unchecked", "MCP 未检测"), "tone": "accent" })
        };

        let mut cli_blocks: Vec<Value> = Vec::new();
        let mut cli_facts: Vec<Value> = Vec::new();
        if let Some(probe) = &guard.cli_probe {
            cli_facts.push(json!({ "label": tr(zh, "Detected Executable", "检测到的可执行文件"), "value": probe.executable_path }));
            cli_facts.push(
                json!({ "label": tr(zh, "CLI Version", "CLI 版本"), "value": probe.version }),
            );
        }
        if let Some(mcp_st) = &guard.cli_mcp_status {
            cli_facts.push(json!({
                "label": tr(zh, "MCP Registration & Permissions", "MCP 注册与权限状态"),
                "value": mcp_st.summary
            }));
        }
        if let Some(err) = &guard.cli_mcp_error {
            cli_facts.push(json!({ "label": tr(zh, "Last MCP Setup Error", "最近一次 MCP 配置错误"), "value": err }));
        }
        if let Some(err) = &guard.cli_probe_error {
            cli_facts.push(json!({ "label": tr(zh, "Last Verification Error", "最近一次验证错误"), "value": err }));
        }
        if !cli_facts.is_empty() {
            cli_blocks.push(json!({ "facts": cli_facts }));
        }

        cli_blocks.push(json!({
            "buttons": [
                {
                    "id": "verify_cli_models",
                    "label": tr(zh, "Detect CLI & Fetch Models", "检测 CLI 并获取模型"),
                    "icon": "search",
                    "style": "primary"
                },
                {
                    "id": "register_cli_mcp",
                    "label": tr(zh, "Auto-Register MCP & Permissions", "自动注册 MCP 与权限"),
                    "icon": "shield-check"
                },
                {
                    "id": "reset_agy_session",
                    "label": tr(zh, "Reset CLI Race Session", "重置 CLI 赛事会话"),
                    "icon": "refresh"
                },
                {
                    "id": "write_mcp_config",
                    "label": tr(zh, "Generate MCP Setup Guide", "生成 MCP 配置说明"),
                    "icon": "save"
                }
            ]
        }));

        let mut cli_model_options = vec![json!({
            "value": "",
            "label": if guard.cli_probe.is_some() {
                tr(zh, "CLI Default Model", "CLI 默认模型")
            } else {
                tr(zh, "CLI Default (click 'Detect CLI & Fetch Models' above to load list)", "CLI 默认模型（点击上方“检测 CLI 并获取模型”拉取列表）")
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
                "label": if zh {
                    format!("{}（已保存）", cfg.agy_model)
                } else {
                    format!("{} (Saved)", cfg.agy_model)
                }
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
                "apply": tr(zh, "Save CLI Settings", "保存 CLI 设置"),
                "fields": [
                    {
                        "select": {
                            "id": "cli_provider",
                            "label": tr(zh, "CLI Agent Provider", "CLI Agent 提供商"),
                            "value": cfg.cli_provider.as_str(),
                            "options": provider_options,
                            "help": tr(zh, "Choose your installed CLI agent (Antigravity, Claude Code, Codex, or Gemini CLI). Save after switching, then click Detect CLI & Auto-Register MCP.", "选择本机已安装的 CLI Agent（Antigravity、Claude Code、Codex 或 Gemini CLI）。切换后请先保存，再点击检测 CLI 与自动注册 MCP。")
                        }
                    },
                    {
                        "text": {
                            "id": "agy_cli_path",
                            "label": tr(zh, "CLI Executable Path", "CLI 可执行文件路径"),
                            "value": cfg.agy_cli_path,
                            "placeholder": if zh {
                                format!("{}（点击检测 CLI 可自动填充）", cfg.cli_provider.default_executable())
                            } else {
                                format!("{} (auto-filled when you click Detect CLI)", cfg.cli_provider.default_executable())
                            },
                            "help": tr(zh, "Auto-detects PATH and standard Windows/Unix install folders when verified.", "点击检测时会自动扫描 PATH 及常见 Windows/Unix 安装路径。")
                        }
                    },
                    {
                        "select": {
                            "id": "agy_model",
                            "label": tr(zh, "CLI Model", "CLI 模型"),
                            "value": cfg.agy_model,
                            "options": cli_model_options,
                            "help": tr(zh, "Click 'Detect CLI & Fetch Models' above to populate available models. Fast low-effort models minimize radio latency.", "点击上方“检测 CLI 并获取模型”加载可用列表。选择低延迟快速模型可缩短电台响应时间。")
                        }
                    },
                    {
                        "select": {
                            "id": "agy_effort",
                            "label": tr(zh, "CLI Reasoning Effort", "CLI 推理强度"),
                            "value": cfg.agy_effort,
                            "options": [
                                { "value": "", "label": tr(zh, "CLI Default (Recommended when model already includes -low/-medium/-high)", "CLI 默认（模型名已带 -low/-medium/-high 时推荐）") },
                                { "value": "low", "label": tr(zh, "Low (Fastest Pit-Wall Radio)", "低（最快电台响应）") },
                                { "value": "medium", "label": tr(zh, "Medium (Balanced)", "中（均衡）") },
                                { "value": "high", "label": tr(zh, "High (Deep Strategy)", "高（深度策略分析）") }
                            ]
                        }
                    },
                    {
                        "text": {
                            "id": "agy_mcp_server_name",
                            "label": tr(zh, "MCP Server ID", "MCP 服务名称 ID"),
                            "value": cfg.agy_mcp_server_name,
                            "placeholder": "f1-25-ai-engineer",
                            "help": if zh {
                                format!("目标配置文件：{}。点击上方“自动注册 MCP 与权限”可一键完成配置。", cfg.cli_provider.mcp_config_hint())
                            } else {
                                format!("Config target: {}. Use 'Auto-Register MCP & Permissions' above to set up automatically.", cfg.cli_provider.mcp_config_hint())
                            }
                        }
                    },
                    {
                        "toggle": {
                            "id": "agy_skip_permissions",
                            "label": tr(zh, "CLI Skip Permissions / YOLO Mode", "跳过权限确认 / YOLO 模式"),
                            "value": cfg.agy_skip_permissions,
                            "help": tr(zh, "Off by default (recommended: use 'Auto-Register MCP & Permissions' above for scoped MCP-only allow rules).", "默认关闭（推荐使用上方“自动注册 MCP 与权限”仅放行本插件 MCP 工具）。")
                        }
                    }
                ]
            }
        }));

        cards.push(json!({
            "card": {
                "title": if zh {
                    format!("CLI Agent 设置 ({})", cfg.cli_provider.label())
                } else {
                    format!("CLI Agent Settings ({})", cfg.cli_provider.label())
                },
                "pills": [cli_pill, mcp_pill],
                "blocks": cli_blocks
            }
        }));
    }

    // Conditional Card B: OpenAI-Compatible / DeepSeek API Settings.
    if cfg.engineer_mode.uses_llm() {
        let api_pill = if let Some(verify) = &guard.api_verify {
            json!({
                "text": if zh {
                    format!("已验证 · {} 个模型", verify.models.len())
                } else {
                    format!("Verified · {} model(s)", verify.models.len())
                },
                "tone": "good",
                "dot": true
            })
        } else if guard.api_verify_error.is_some() {
            json!({ "text": tr(zh, "API Check Failed", "API 验证失败"), "tone": "bad", "dot": true })
        } else if cfg.llm_api_key.is_empty() {
            json!({ "text": tr(zh, "API Key Not Set", "未填写 API Key"), "tone": "warn" })
        } else {
            json!({ "text": tr(zh, "Ready to Verify", "待验证"), "tone": "accent" })
        };

        let mut api_blocks: Vec<Value> = Vec::new();
        let mut api_facts: Vec<Value> = Vec::new();
        if let Some(verify) = &guard.api_verify {
            api_facts.push(json!({
                "label": tr(zh, "Verified Endpoint", "已验证接口地址"),
                "value": if zh {
                    format!("{}（{} 个模型）", verify.base_url, verify.models.len())
                } else {
                    format!("{} ({} models)", verify.base_url, verify.models.len())
                }
            }));
        }
        if let Some(err) = &guard.api_verify_error {
            api_facts.push(json!({ "label": tr(zh, "Last API Verification Error", "最近一次 API 验证错误"), "value": err }));
        }
        if !api_facts.is_empty() {
            api_blocks.push(json!({ "facts": api_facts }));
        }

        api_blocks.push(json!({
            "buttons": [
                {
                    "id": "verify_llm_api",
                    "label": tr(zh, "Verify API & Fetch Models", "验证 API 并获取模型"),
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
                        "label": if zh {
                            format!("{}（已保存）", cfg.llm_model)
                        } else {
                            format!("{} (Saved)", cfg.llm_model)
                        }
                    }),
                );
            }
            json!({
                "select": {
                    "id": "llm_model",
                    "label": tr(zh, "LLM Model", "LLM 模型"),
                    "value": cfg.llm_model,
                    "options": opts,
                    "help": tr(zh, "Loaded from GET /models. Select a fast chat model for low-latency pit-wall radio.", "已从 GET /models 加载。建议选择快速对话模型以降低电台延迟。")
                }
            })
        } else {
            json!({
                "text": {
                    "id": "llm_model",
                    "label": tr(zh, "LLM Model Name", "LLM 模型名称"),
                    "value": cfg.llm_model,
                    "placeholder": "deepseek-chat",
                    "help": tr(zh, "Save Base URL & API Key first, then click 'Verify API & Fetch Models' above to pick from a dropdown.", "请先保存 Base URL 与 API Key，再点击上方“验证 API 并获取模型”以下拉选择。")
                }
            })
        };

        api_blocks.push(json!({
            "form": {
                "id": "api_settings_form",
                "columns": 2,
                "apply": tr(zh, "Save API Settings", "保存 API 设置"),
                "fields": [
                    {
                        "text": {
                            "id": "llm_base_url",
                            "label": tr(zh, "LLM API Base URL (DeepSeek / OpenAI)", "LLM API Base URL（DeepSeek / OpenAI 兼容）"),
                            "value": cfg.llm_base_url,
                            "placeholder": "https://api.deepseek.com/v1",
                            "help": tr(zh, "OpenAI-compatible /v1 endpoint. Save before clicking Verify.", "OpenAI 兼容的 /v1 接口地址。修改后请先保存再点击验证。")
                        }
                    },
                    {
                        "text": {
                            "id": "llm_api_key",
                            "label": tr(zh, "LLM API Key", "LLM API 密钥 (API Key)"),
                            "value": cfg.llm_api_key,
                            "placeholder": "sk-...",
                            "help": tr(zh, "Stored locally in your Swofty addon config.json only.", "仅保存在本地 Swofty 插件的 config.json 中。")
                        }
                    },
                    llm_model_field
                ]
            }
        }));

        cards.push(json!({
            "card": {
                "title": tr(zh, "LLM API Settings (DeepSeek / OpenAI-Compatible)", "LLM API 设置（DeepSeek / OpenAI 兼容）"),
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
                "title": tr(zh, "External MCP Server Endpoints", "外部 MCP 服务接口地址"),
                "blocks": [
                    {
                        "facts": [
                            { "label": tr(zh, "Streamable HTTP MCP", "Streamable HTTP MCP 地址"), "value": mcp_url },
                            { "label": tr(zh, "SSE Event Stream", "SSE 事件流地址"), "value": sse_url }
                        ]
                    },
                    {
                        "buttons": [
                            {
                                "id": "write_mcp_config",
                                "label": tr(zh, "Generate MCP Setup Guide", "生成 MCP 配置说明"),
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
                    "label": tr(zh, "Detect Local Windows Voices", "检测本机 Windows 语音"),
                    "icon": "refresh"
                }
            ]
        }));
    }

    let mut voice_fields: Vec<Value> = vec![json!({
        "select": {
            "id": "stt_provider",
            "label": tr(zh, "Voice-to-Text (STT) Backend", "语音转文字 (STT) 后端"),
            "value": cfg.stt_provider.as_str(),
            "options": [
                { "value": "windows_native", "label": stt_provider_label(SttProvider::WindowsNative, zh) },
                { "value": "openai_compatible", "label": stt_provider_label(SttProvider::OpenaiCompatible, zh) },
                { "value": "whisper_cli", "label": stt_provider_label(SttProvider::WhisperCli, zh) },
                { "value": "native_multimodal_audio", "label": stt_provider_label(SttProvider::NativeMultimodalAudio, zh) }
            ],
            "help": tr(zh, "Used when you press F1 25's Talk button. Save after switching to show matching backend options.", "按下 F1 25 车队电台说话键时使用。切换后请先保存以显示对应配置项。")
        }
    })];

    match cfg.stt_provider {
        SttProvider::WindowsNative => {}
        SttProvider::NativeMultimodalAudio => {
            let mode_note = if !cfg.engineer_mode.uses_llm() {
                tr(
                    zh,
                    "Warning: Current Engineer Mode is not an LLM API mode. Switch Engineer Mode to DeepSeek / OpenAI-Compatible API (or Both) to use Native Multimodal Audio.",
                    "警告：当前工程师接入模式不是 LLM API 模式。请将接入模式切换为 DeepSeek / OpenAI 兼容 API（或双模式）才能使用原生多模态音频直传。",
                )
            } else if cfg.llm_model.to_ascii_lowercase().contains("deepseek") {
                tr(
                    zh,
                    "Note: DeepSeek text models do not accept input_audio. Point LLM API Base URL + Model to an audio-capable OpenAI-compatible model (e.g. Gemini 2.5 Flash, GPT-4o Audio, Qwen-Omni).",
                    "提示：DeepSeek 纯文本模型不支持 input_audio。请将 LLM API Base URL 与模型切换为支持音频输入的 OpenAI 兼容模型（如 Gemini 2.5 Flash、GPT-4o Audio、Qwen-Omni）。",
                )
            } else {
                tr(
                    zh,
                    "Skips STT: sends 16 kHz WAV directly via OpenAI-compatible input_audio after local silence/energy filtering, and asks the model to return heard_transcript.",
                    "跳过 STT：本地静音/能量门限过滤后，直接通过 OpenAI 兼容 input_audio 发送 16 kHz WAV 音频，并由模型返回 heard_transcript。",
                )
            };
            voice_blocks.push(json!({
                "facts": [{
                    "label": tr(zh, "Native Multimodal Audio Mode", "原生多模态音频直传说明"),
                    "value": mode_note
                }]
            }));
        }
        SttProvider::OpenaiCompatible => {
            voice_fields.push(json!({
                "text": {
                    "id": "stt_base_url",
                    "label": tr(zh, "Cloud STT Base URL", "云端 STT Base URL"),
                    "value": cfg.stt_base_url,
                    "placeholder": "https://api.siliconflow.cn/v1"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "stt_model",
                    "label": tr(zh, "Cloud STT Model", "云端 STT 模型"),
                    "value": cfg.stt_model,
                    "placeholder": "FunAudioLLM/SenseVoiceSmall"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "stt_api_key",
                    "label": tr(zh, "Cloud STT API Key", "云端 STT API 密钥"),
                    "value": cfg.stt_api_key,
                    "placeholder": tr(zh, "API key for Groq / SiliconFlow / OpenAI STT", "Groq / 硅基流动 / OpenAI STT 的 API Key")
                }
            }));
        }
        SttProvider::WhisperCli => {
            voice_fields.push(json!({
                "text": {
                    "id": "whisper_cli_cmd",
                    "label": tr(zh, "Local Whisper CLI (exe|model)", "本地 Whisper CLI (exe路径|模型路径)"),
                    "value": cfg.whisper_cli_cmd,
                    "placeholder": "C:\\tools\\whisper-cli.exe|C:\\tools\\ggml-small.bin"
                }
            }));
        }
    }

    voice_fields.push(json!({
        "select": {
            "id": "tts_provider",
            "label": tr(zh, "Radio Voice Playback (TTS)", "电台语音播报 (TTS)"),
            "value": cfg.tts_provider.as_str(),
            "options": [
                { "value": "windows_sapi", "label": tts_provider_label(TtsProvider::WindowsSapi, zh) },
                { "value": "openai_compatible", "label": tts_provider_label(TtsProvider::OpenaiCompatible, zh) },
                { "value": "text_only", "label": tts_provider_label(TtsProvider::TextOnly, zh) }
            ],
            "help": tr(zh, "Save after switching to show only the selected TTS backend's options.", "切换后请点击保存，下方仅显示所选 TTS 后端的配置项。")
        }
    }));

    match cfg.tts_provider {
        TtsProvider::WindowsSapi => {
            let mut local_voice_opts = vec![json!({
                "value": "",
                "label": if guard.local_tts_voices.is_empty() {
                    tr(zh, "Auto (Match Language — click 'Detect Local Windows Voices' above)", "自动匹配语言（点击上方“检测本机 Windows 语音”获取音色列表）")
                } else {
                    tr(zh, "Auto (Match Language)", "自动匹配语言")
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
                    "label": if zh {
                        format!("{}（已保存）", cfg.tts_local_voice)
                    } else {
                        format!("{} (Saved)", cfg.tts_local_voice)
                    }
                }));
            }
            voice_fields.push(json!({
                "select": {
                    "id": "tts_local_voice",
                    "label": tr(zh, "Windows Local Voice (SAPI / OneCore)", "Windows 本地音色 (SAPI / OneCore / Edge)"),
                    "value": cfg.tts_local_voice,
                    "options": local_voice_opts,
                    "help": tr(zh, "Supports installed SAPI voices and Windows 10/11 OneCore voices (e.g. Kangkang Male / Yaoyao / Huihui).", "支持本机已安装的 SAPI、OneCore 及 NaturalVoiceSAPIAdapter（Edge）音色。")
                }
            }));
            voice_fields.push(json!({
                "select": {
                    "id": "tts_rate",
                    "label": tr(zh, "Windows Local Speech Rate", "Windows 本地语速"),
                    "value": cfg.tts_rate.to_string(),
                    "options": [
                        { "value": "-2", "label": tr(zh, "Slow (-2 · Calm)", "慢速 (-2 · 沉稳)") },
                        { "value": "-1", "label": tr(zh, "Slightly Slow (-1)", "稍慢 (-1)") },
                        { "value": "0", "label": tr(zh, "Normal (0 · Standard)", "正常 (0 · 标准)") },
                        { "value": "1", "label": tr(zh, "Brisk (+1 · Default)", "明快 (+1 · 默认)") },
                        { "value": "2", "label": tr(zh, "Fast (+2 · Race Pace)", "较快 (+2 · 正赛节奏)") },
                        { "value": "3", "label": tr(zh, "Very Fast (+3 · Rapid)", "很快 (+3 · 紧凑)") },
                        { "value": "4", "label": tr(zh, "Ultra Fast (+4)", "极快 (+4)") }
                    ],
                    "help": tr(zh, "Applies to offline Windows SAPI & OneCore voice playback.", "应用于 Windows SAPI / OneCore / Edge 语音合成播报。")
                }
            }));
        }
        TtsProvider::OpenaiCompatible => {
            voice_fields.push(json!({
                "text": {
                    "id": "tts_base_url",
                    "label": tr(zh, "Cloud TTS Base URL", "云端 TTS Base URL"),
                    "value": cfg.tts_base_url,
                    "placeholder": tr(zh, "Optional /v1 base URL", "可选 /v1 接口地址")
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_api_key",
                    "label": tr(zh, "Cloud TTS API Key", "云端 TTS API 密钥"),
                    "value": cfg.tts_api_key,
                    "placeholder": tr(zh, "Optional API key", "可选 API Key")
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_model",
                    "label": tr(zh, "Cloud TTS Model", "云端 TTS 模型"),
                    "value": cfg.tts_model,
                    "placeholder": "tts-1"
                }
            }));
            voice_fields.push(json!({
                "text": {
                    "id": "tts_voice",
                    "label": tr(zh, "Cloud TTS Voice", "云端 TTS 音色"),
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
                "label": tr(zh, "Radio Voice Volume (Gain)", "电台语音音量（增益）"),
                "value": cfg.tts_volume_pct,
                "min": 20,
                "max": 400,
                "step": 10,
                "unit": "%",
                "help": tr(
                    zh,
                    "Adjusts AI engineer voice loudness in F1 25 team radio (100% = normal; up to 400% soft-limited boost so Windows TTS cuts through engine noise without clipping).",
                    "调节 F1 25 车队电台中 AI 工程师语音响度（100% 为原音量；最高支持 400% 软限幅增益，穿透引擎轰鸣不破音）。"
                )
            }
        }));
    }

    voice_fields.push(json!({
        "toggle": {
            "id": "mute_stock_engineer_radio",
            "label": tr(zh, "Mute Stock Race Engineer Radio (F1 25)", "静音游戏原版赛道工程师电台 (F1 25)"),
            "value": cfg.mute_stock_engineer_radio,
            "help": tr(
                zh,
                "Silences F1 25's built-in race engineer team radio via Swofty speech::mute so AI replies never overlap stock chatter (syncs live in ~4s; even when off, AI radio auto-waits and retries if preempted).",
                "通过 Swofty speech::mute 静音 F1 25 原版赛道工程师语音，彻底避免与 AI 语音撞车（约 4 秒内实时生效；即使关闭，AI 语音也会自动避让并在被抢占时重试）。"
            )
        }
    }));

    voice_blocks.push(json!({
        "form": {
            "id": "voice_io_settings_form",
            "columns": 2,
            "apply": tr(zh, "Save Voice Settings", "保存语音设置"),
            "fields": voice_fields
        }
    }));

    cards.push(json!({
        "card": {
            "title": tr(zh, "Voice Input (STT) & Radio Playback (TTS)", "语音输入 (STT) 与电台播报 (TTS)"),
            "blocks": voice_blocks
        }
    }));

    let auto_strategy_card = json!({
        "card": {
            "title": tr(zh, "Auto Race Strategy Briefings (v0.4.0+)", "正赛自动策略播报 (v0.4.0+)"),
            "blocks": [{
                "form": {
                    "id": "auto_strategy_settings_form",
                    "columns": 2,
                    "apply": tr(zh, "Save Auto Strategy Settings", "保存自动策略设置"),
                    "fields": [
                        {
                            "toggle": {
                                "id": "auto_strategy_enabled",
                                "label": tr(zh, "Enable Auto Race Strategy Briefings", "启用正赛自动策略播报"),
                                "value": cfg.auto_strategy_enabled,
                                "help": tr(zh, "Automatically triggers AI Engineer briefings during Race / Race 2 / Race 3 sessions.", "在正赛 / 冲刺赛（Race / Race 2 / Race 3）中自动触发 AI 工程师播报。")
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_lap_interval",
                                "label": tr(zh, "Periodic Lap Interval (0 = off)", "定期播报间隔圈数（0 = 关闭）"),
                                "value": cfg.auto_strategy_lap_interval,
                                "min": 0,
                                "max": 50,
                                "step": 1,
                                "unit": tr(zh, "laps", "圈"),
                                "help": tr(zh, "Brief every N completed laps (suppressed for 30s after any emergency briefing).", "每完成 N 圈自动汇报一次（任意紧急播报后 30 秒内自动抑制）。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_safety_car",
                                "label": tr(zh, "Trigger on Safety Car / VSC", "安全车 / 虚拟安全车触发"),
                                "value": cfg.auto_strategy_on_safety_car
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_red_flag",
                                "label": tr(zh, "Trigger on Red Flag", "红旗触发"),
                                "value": cfg.auto_strategy_on_red_flag
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_damage",
                                "label": tr(zh, "Trigger on New Car Damage / Faults", "新增车损 / 系统故障触发"),
                                "value": cfg.auto_strategy_on_damage
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_damage_threshold_pct",
                                "label": tr(zh, "Damage Jump Threshold", "车损突增阈值"),
                                "value": cfg.auto_strategy_damage_threshold_pct,
                                "min": 1,
                                "max": 50,
                                "step": 1,
                                "unit": "%",
                                "help": tr(zh, "Minimum aero/tyre damage jump (%) to start or extend a damage incident burst (15s post-fire cooldown).", "触发或延长车损事件所需的最小空力/轮胎损伤增幅（触发后冷却 15 秒）。")
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_damage_debounce_s",
                                "label": tr(zh, "Damage Debounce Delay (0 = instant)", "车损防抖等待时间（0 = 立即触发）"),
                                "value": cfg.auto_strategy_damage_debounce_s,
                                "min": 0,
                                "max": 15,
                                "step": 1,
                                "unit": tr(zh, "s", "秒"),
                                "help": tr(zh, "Wait N seconds after the last non-terminal damage hit (resets on new hits, max 3× wait) so multi-impact crashes send one final summary.", "非致命车损发生后静默等待 N 秒（期间再撞击会重置计时，最长 3 倍等待），确保连环碰撞只发送最终一次汇总。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_final_laps",
                                "label": tr(zh, "Trigger Entering Final Laps", "进入最后几圈触发"),
                                "value": cfg.auto_strategy_on_final_laps
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_final_laps_count",
                                "label": tr(zh, "Final Laps Countdown", "尾声剩余圈数阈值"),
                                "value": cfg.auto_strategy_final_laps_count,
                                "min": 1,
                                "max": 20,
                                "step": 1,
                                "unit": tr(zh, "laps", "圈"),
                                "help": tr(zh, "Fires once when remaining laps <= N (and total laps > N).", "当剩余圈数 ≤ N（且总圈数 > N）时触发一次。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_on_weather",
                                "label": tr(zh, "Trigger on Weather / Rain Forecast Change", "天气 / 降雨预报变化触发"),
                                "value": cfg.auto_strategy_on_weather,
                                "help": tr(zh, "Briefs on live Dry/Inter/Wet weather shifts and upcoming rain/drying forecasts (ignores dry cloud-cover changes).", "在干地/半雨/大雨切换或预报即将降雨/转干时自动播报（忽略纯晴/多云变化）。")
                            }
                        },
                        {
                            "number": {
                                "id": "auto_strategy_weather_lead_min",
                                "label": tr(zh, "Weather Forecast Lead Window (0 = live only)", "天气预报提前预警窗口（0 = 仅实时变化）"),
                                "value": cfg.auto_strategy_weather_lead_min,
                                "min": 0,
                                "max": 30,
                                "step": 5,
                                "unit": tr(zh, "min", "分钟"),
                                "help": tr(zh, "Alert when current-session forecast predicts rain or drying within <= N minutes (0 = live weather changes only).", "当本节比赛预报在未来 N 分钟内即将降雨或转干时提前播报（0 表示仅在实时天气改变时触发）。")
                            }
                        },
                        {
                            "toggle": {
                                "id": "auto_strategy_allow_mfd_actions",
                                "label": tr(zh, "Allow MFD / Pit Actions in Auto Strategy", "允许自动策略执行 MFD / 进站操作"),
                                "value": cfg.auto_strategy_allow_mfd_actions,
                                "help": tr(zh, "Off by default (advisory only). Turn on only if you want automatic briefings to execute Box/MFD controls.", "默认关闭（仅语音建议）。仅在希望自动播报直接操控进站/MFD 时开启。")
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

fn build_radio_tab(guard: &AppState, zh: bool) -> Vec<Value> {
    let dll_connected = guard.radio_hub.is_dll_connected();
    let cfg = &guard.config;
    let sse_url = format!("http://127.0.0.1:{}/api/v1/events", cfg.mcp_http_port);

    let dll_pill = if dll_connected {
        json!({ "text": tr(zh, "In-Game Radio DLL Connected", "游戏内电台 DLL 已连接"), "tone": "good", "dot": true })
    } else {
        json!({ "text": tr(zh, "In-Game Radio DLL Offline (Start F1 25 via Swofty)", "游戏内电台 DLL 未连接（请通过 Swofty 启动 F1 25）"), "tone": "muted", "dot": true })
    };
    let agy = &guard.radio_hub.agy_status;
    let llm_pill = if cfg.engineer_mode.uses_agy_cli() {
        if agy.active {
            json!({
                "text": if zh {
                    format!("{} 已就绪（{} 轮对话）", cfg.cli_provider.label(), agy.turns_completed)
                } else {
                    format!("Antigravity CLI Warm ({} turns)", agy.turns_completed)
                },
                "tone": "good",
                "dot": true
            })
        } else if agy.last_error.is_some() {
            json!({
                "text": if zh {
                    format!("{} 异常（请检查登录状态或路径）", cfg.cli_provider.label())
                } else {
                    "Antigravity CLI Error (Check Sign-In / Path)".to_string()
                },
                "tone": "bad"
            })
        } else {
            json!({
                "text": if zh {
                    format!("{} 待命 ({})", cfg.cli_provider.label(), cfg.agy_cli_path)
                } else {
                    format!("Antigravity CLI Ready ({})", cfg.agy_cli_path)
                },
                "tone": "accent"
            })
        }
    } else if !cfg.engineer_mode.uses_llm() {
        json!({ "text": tr(zh, "Mode: MCP Only (Antigravity)", "模式：仅外部 MCP"), "tone": "accent" })
    } else if cfg.llm_api_key.is_empty() {
        json!({ "text": tr(zh, "DeepSeek API Key Not Set (MCP Fallback)", "未填写 API Key（已回退 MCP）"), "tone": "warn" })
    } else {
        json!({
            "text": if zh {
                format!("API 已就绪 ({})", cfg.llm_model)
            } else {
                format!("DeepSeek Ready ({})", cfg.llm_model)
            },
            "tone": "good"
        })
    };

    let auto_strat_summary = if cfg.auto_strategy_enabled {
        let on_txt = tr(zh, "ON", "开");
        let off_txt = tr(zh, "OFF", "关");
        let wx_part = if !cfg.auto_strategy_on_weather {
            off_txt.to_string()
        } else if cfg.auto_strategy_weather_lead_min == 0 {
            tr(zh, "LIVE", "实时").to_string()
        } else if zh {
            format!("开 (≤{}分)", cfg.auto_strategy_weather_lead_min)
        } else {
            format!("ON (≤{}m)", cfg.auto_strategy_weather_lead_min)
        };
        if zh {
            format!(
                "开启 · 每 {} 圈 · 安全车:{} · 红旗:{} · 天气:{} · 车损:{} (≥{}%) · 尾声:{} ({}圈) · MFD:{}",
                cfg.auto_strategy_lap_interval,
                if cfg.auto_strategy_on_safety_car {
                    on_txt
                } else {
                    off_txt
                },
                if cfg.auto_strategy_on_red_flag {
                    on_txt
                } else {
                    off_txt
                },
                wx_part,
                if cfg.auto_strategy_on_damage {
                    on_txt
                } else {
                    off_txt
                },
                cfg.auto_strategy_damage_threshold_pct,
                if cfg.auto_strategy_on_final_laps {
                    on_txt
                } else {
                    off_txt
                },
                cfg.auto_strategy_final_laps_count,
                if cfg.auto_strategy_allow_mfd_actions {
                    "自动执行"
                } else {
                    "仅建议"
                }
            )
        } else {
            format!(
                "ON · Every {}L · SC:{} · RF:{} · Wx:{} · Dmg:{} (≥{}%) · Final:{} ({}L) · MFD:{}",
                cfg.auto_strategy_lap_interval,
                if cfg.auto_strategy_on_safety_car {
                    on_txt
                } else {
                    off_txt
                },
                if cfg.auto_strategy_on_red_flag {
                    on_txt
                } else {
                    off_txt
                },
                wx_part,
                if cfg.auto_strategy_on_damage {
                    on_txt
                } else {
                    off_txt
                },
                cfg.auto_strategy_damage_threshold_pct,
                if cfg.auto_strategy_on_final_laps {
                    on_txt
                } else {
                    off_txt
                },
                cfg.auto_strategy_final_laps_count,
                if cfg.auto_strategy_allow_mfd_actions {
                    "AUTO"
                } else {
                    "ADVISORY"
                }
            )
        }
    } else {
        tr(zh, "OFF", "关闭").to_string()
    };

    let tts_display =
        if cfg.tts_provider == TtsProvider::WindowsSapi && !cfg.tts_local_voice.is_empty() {
            format!("{} ({})", cfg.tts_provider.as_str(), cfg.tts_local_voice)
        } else {
            cfg.tts_provider.as_str().to_string()
        };
    let export_dir = cfg.effective_export_dir(&guard.data_dir);
    let effective_pid = cfg.effective_persona_id();
    let active_mem_stats = crate::memory::collect_memory_stats(&crate::memory::persona_memory_dir(
        &export_dir,
        effective_pid,
    ));
    let persona_mem_fact = if cfg.persona_cards_enabled {
        let active_persona_loaded = crate::memory::load_active_persona_text(
            &export_dir,
            effective_pid,
            &cfg.engineer_custom_style_prompt,
        );
        if zh {
            format!(
                "{} [{}] · 记忆{}（{} 条）",
                active_persona_loaded.display_name,
                effective_pid,
                if cfg.race_memory_enabled {
                    "开启"
                } else {
                    "关闭"
                },
                active_mem_stats.total_entries
            )
        } else {
            format!(
                "{} [{}] · Memory {} ({} entries)",
                active_persona_loaded.display_name,
                effective_pid,
                if cfg.race_memory_enabled { "ON" } else { "OFF" },
                active_mem_stats.total_entries
            )
        }
    } else if zh {
        format!(
            "经典风格（默认）· 记忆{}（{} 条）",
            if cfg.race_memory_enabled {
                "开启"
            } else {
                "关闭"
            },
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
        json!({ "label": tr(zh, "Engineer Mode", "工程师接入模式"), "value": engineer_mode_label(cfg.engineer_mode, zh) }),
        json!({ "label": tr(zh, "Persona / Memory", "角色卡 / 赛事记忆"), "value": persona_mem_fact }),
        json!({
            "label": tr(zh, "Reply Style / Voice", "回复风格 / 语音"),
            "value": if zh {
                format!("{} ({}) · 语速 {:+} · 音量 {}%", cfg.engineer_style.as_str(), cfg.engineer_language, cfg.tts_rate, cfg.tts_volume_pct)
            } else {
                format!("{} ({}) · rate {:+} · vol {}%", cfg.engineer_style.as_str(), cfg.engineer_language, cfg.tts_rate, cfg.tts_volume_pct)
            }
        }),
        json!({
            "label": tr(zh, "Auto Race Strategy", "自动策略播报"),
            "value": if zh {
                format!("{auto_strat_summary} · 车损防抖 {}秒", cfg.auto_strategy_damage_debounce_s)
            } else {
                format!("{auto_strat_summary} · Dmg Debounce {}s", cfg.auto_strategy_damage_debounce_s)
            }
        }),
        json!({ "label": "STT / TTS", "value": format!("{} / {}", cfg.stt_provider.as_str(), tts_display) }),
        json!({ "label": tr(zh, "SSE Event Stream (Plan A)", "SSE 事件流 (Plan A)"), "value": sse_url }),
        json!({ "label": tr(zh, "MCP Radio, MFD & Memory Tools", "MCP 电台、MFD 与记忆工具"), "value": "execute_mfd_command · get_radio_requests · reply_to_radio · race_memory" }),
    ];
    if cfg.engineer_mode.uses_agy_cli() || agy.conversation_id.is_some() {
        status_facts.push(json!({
            "label": tr(zh, "Active CLI Provider", "当前 CLI 提供商"),
            "value": cfg.cli_provider.label()
        }));
        if let Some(cid) = &agy.conversation_id {
            status_facts.push(json!({
                "label": tr(zh, "CLI Session (Post-Race Resume)", "CLI 会话（赛后可续聊）"),
                "value": cfg.cli_provider.resume_command_hint(cid)
            }));
        }
        if let Some(ver) = &agy.last_cli_version {
            status_facts.push(json!({
                "label": if zh {
                    format!("检测到的 `{}` CLI", cfg.cli_provider.default_executable())
                } else {
                    format!("Detected `{}` CLI", cfg.cli_provider.default_executable())
                },
                "value": ver
            }));
        }
        if let Some(err) = &agy.last_error {
            status_facts.push(json!({
                "label": if zh {
                    format!("{} 最近错误", cfg.cli_provider.label())
                } else {
                    format!("{} Last Error", cfg.cli_provider.label())
                },
                "value": err
            }));
        }
    }
    if let Some(hb) = &guard.radio_hub.dll_heartbeat {
        let on_txt = tr(zh, "ON", "开");
        let off_txt = tr(zh, "OFF", "关");
        status_facts.push(json!({
            "label": tr(zh, "Radio / MFD Capabilities", "电台 / MFD 能力状态"),
            "value": if zh {
                format!(
                    "语音: {} · 电台: {} · MFD 页面: {} · 实时 MFD: {} · 燃油模式: {} · 进站胎压: {}（{} 个语音指令）",
                    if hb.voice_armed { on_txt } else { off_txt },
                    if hb.radio_available { on_txt } else { off_txt },
                    if hb.mfd_available { on_txt } else { off_txt },
                    if hb.cars_live_available { on_txt } else { off_txt },
                    if hb.fuel_mix_available { on_txt } else { off_txt },
                    if hb.setup_queue_available { on_txt } else { off_txt },
                    hb.available_voice_commands.len()
                )
            } else {
                format!(
                    "Voice: {} · Radio: {} · MFD Page: {} · Live Car MFD: {} · Fuel Mix: {} · Pit Pressure: {} ({} voice cmds)",
                    if hb.voice_armed { on_txt } else { off_txt },
                    if hb.radio_available { on_txt } else { off_txt },
                    if hb.mfd_available { on_txt } else { off_txt },
                    if hb.cars_live_available { on_txt } else { off_txt },
                    if hb.fuel_mix_available { on_txt } else { off_txt },
                    if hb.setup_queue_available { on_txt } else { off_txt },
                    hb.available_voice_commands.len()
                )
            }
        }));
    }
    if let Some(mic_status) = &guard.radio_hub.last_mic_status
        && !mic_status.is_empty()
    {
        status_facts.push(
            json!({ "label": tr(zh, "Last Mic Capture", "最近麦克风录音"), "value": mic_status }),
        );
    }
    if let Some(heard) = &guard.radio_hub.last_heard_text
        && !heard.is_empty()
    {
        status_facts.push(json!({ "label": tr(zh, "Last Heard Mic Speech", "最近识别到的语音内容"), "value": heard }));
    }
    if let Some(stt_err) = &guard.radio_hub.last_stt_error
        && !stt_err.is_empty()
    {
        status_facts.push(json!({ "label": tr(zh, "Last Mic / STT Error", "最近麦克风 / STT 错误"), "value": stt_err }));
    }

    let cli_exe = cfg.cli_provider.default_executable();
    let status_card = json!({
        "card": {
            "title": tr(zh, "In-Game Voice Radio & AI Engineer (CLI Agents / DeepSeek / MCP)", "游戏内语音电台与 AI 工程师（CLI Agent / API / MCP）"),
            "pills": [dll_pill, llm_pill],
            "blocks": [
                { "facts": status_facts },
                {
                    "buttons": [
                        { "id": "test_mic_stt", "label": tr(zh, "Test Mic & STT (3s)", "测试麦克风与语音识别 (3秒)"), "icon": "activity" },
                        {
                            "id": "test_agy_cli",
                            "label": if zh { format!("测试 `{cli_exe}` CLI") } else { format!("Test `{cli_exe}` CLI") },
                            "icon": "play"
                        },
                        {
                            "id": "reset_agy_session",
                            "label": if zh { format!("重置 `{cli_exe}` 赛事会话") } else { format!("Reset `{cli_exe}` Race Session") },
                            "icon": "refresh"
                        },
                        { "id": "write_mcp_config", "label": tr(zh, "Generate MCP & CLI Setup Guide", "生成 MCP 与 CLI 配置说明"), "icon": "save" }
                    ]
                },
                {
                    "form": {
                        "id": "radio_ask_form",
                        "columns": 1,
                        "apply": tr(zh, "Send Radio Call to AI Engineer", "向 AI 工程师发送电台呼叫"),
                        "fields": [{
                            "text": {
                                "id": "prompt",
                                "label": tr(zh, "Test / Manual Radio Call", "测试 / 手动电台呼叫"),
                                "value": "",
                                "placeholder": tr(
                                    zh,
                                    "e.g. Rain is picking up — check weather & gaps, box this lap for inters and add front wing",
                                    "例如：雨下大了，帮我看天气预报和前后车距，这圈进站换半雨胎并调高前翼"
                                )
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
                    "title": tr(zh, "No radio calls yet", "尚无电台呼叫记录"),
                    "blocks": [{
                        "text": {
                            "text": tr(
                                zh,
                                "Press F1 25's Radio Talk button to speak directly to your AI Engineer, press an item on the in-game MFD 'AI ENGINEER' page, or send a test call above.",
                                "在 F1 25 中按下电台说话键即可直接与 AI 工程师对话，或在游戏内 MFD“AI ENGINEER”页面触发快捷指令，也可以在上方发送文字测试呼叫。"
                            ),
                            "tone": "muted"
                        }
                    }]
                }
            }),
        ];
    }

    let columns = vec![
        json!({ "key": "id", "title": "ID", "width": 115 }),
        json!({ "key": "source", "title": tr(zh, "Source", "来源"), "width": 75 }),
        json!({ "key": "prompt", "title": tr(zh, "Driver Call", "车手呼叫") }),
        json!({ "key": "reply", "title": tr(zh, "Engineer Radio Reply", "工程师电台回复") }),
        json!({ "key": "status", "title": tr(zh, "Status", "状态"), "width": 120 }),
    ];

    let rows: Vec<Value> = guard
        .radio_hub
        .requests
        .iter()
        .rev()
        .map(|req| {
            let (st_text, st_tone) = match req.status {
                RadioRequestStatus::PendingMcp => (tr(zh, "Pending MCP", "等待 MCP"), "accent"),
                RadioRequestStatus::ProcessingLlm => (tr(zh, "Thinking…", "思考中…"), "warn"),
                RadioRequestStatus::Replied => (tr(zh, "Replied", "已回复"), "good"),
                RadioRequestStatus::Error => (tr(zh, "Error", "失败"), "bad"),
            };
            let reply_preview = req
                .radio_reply
                .as_deref()
                .or(req.error.as_deref())
                .unwrap_or_else(|| {
                    tr(
                        zh,
                        "Waiting for Antigravity MCP / DeepSeek…",
                        "等待 AI 工程师回复…",
                    )
                });

            let track_lap_val = if zh {
                format!("{} · 第 {} 圈", req.track, req.lap_number)
            } else {
                format!("{} · Lap {}", req.track, req.lap_number)
            };
            let mut detail_blocks = vec![json!({
                "facts": [
                    { "label": tr(zh, "Track / Lap", "赛道 / 圈数"), "value": track_lap_val },
                    { "label": tr(zh, "Source", "来源"), "value": req.source },
                    { "label": tr(zh, "Responder", "回复后端"), "value": req.responder.as_deref().unwrap_or("-") },
                    { "label": tr(zh, "Linked Setup Command", "关联调教/MFD 指令"), "value": req.linked_command_id.as_deref().unwrap_or(tr(zh, "None", "无")) }
                ]
            })];
            detail_blocks.push(json!({ "label": tr(zh, "DRIVER MESSAGE", "车手呼叫内容") }));
            detail_blocks.push(json!({ "text": { "text": req.prompt_text } }));
            if let Some(reply) = &req.radio_reply {
                detail_blocks.push(json!({ "label": tr(zh, "RADIO REPLY", "工程师电台回复") }));
                detail_blocks.push(json!({ "text": { "text": reply, "tone": "good" } }));
            }
            if let Some(notes) = &req.detailed_notes {
                detail_blocks.push(json!({ "label": tr(zh, "DETAILED ANALYSIS", "详细分析") }));
                detail_blocks.push(json!({ "text": { "text": notes } }));
            }
            if let Some(err) = &req.error {
                detail_blocks.push(json!({ "text": { "text": err, "tone": "bad" } }));
            }

            json!({
                "id": req.id,
                "title": format!("{} ({})", req.id, req.source),
                "subtitle": track_lap_val,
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
    zh: bool,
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
            if zh {
                format!(
                    "已启用工程师角色卡管理（当前：[{}]）；已重置 CLI 会话。",
                    cfg.active_persona_id
                )
            } else {
                format!(
                    "Enabled Engineer Persona Cards (active: [{}]); CLI session reset.",
                    cfg.active_persona_id
                )
            }
        } else {
            tr(
                zh,
                "Disabled Engineer Persona Cards — reverted to classic Reply Style & inline prompt (default memory space active; CLI session reset).",
                "已关闭工程师角色卡管理——已切回经典回复风格与单行提示词（使用默认记忆空间，已重置 CLI 会话）。",
            )
            .to_string()
        }
    } else if switched {
        if zh {
            format!(
                "已切换当前工程师角色为 [{}]（已切换至专属记忆空间并重置 CLI 会话）。",
                cfg.active_persona_id
            )
        } else {
            format!(
                "Switched active persona to [{}] (dedicated memory space active; CLI session reset).",
                cfg.active_persona_id
            )
        }
    } else if zh {
        format!(
            "已保存角色与记忆设置（角色卡={}，当前={}，记忆={}）。",
            if cfg.persona_cards_enabled {
                "开启"
            } else {
                "关闭"
            },
            effective_pid,
            if cfg.race_memory_enabled {
                "开启"
            } else {
                "关闭"
            }
        )
    } else {
        format!(
            "Saved persona & memory settings (cards={}, persona={}, memory={}).",
            if cfg.persona_cards_enabled {
                "ON"
            } else {
                "OFF"
            },
            effective_pid,
            if cfg.race_memory_enabled { "ON" } else { "OFF" }
        )
    };
    Ok(json!({ "notice": notice }))
}

fn apply_ai_voice_settings_submit(
    state: &Arc<Mutex<AppState>>,
    values: &Value,
    zh: bool,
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

    Ok(json!({
        "notice": tr(
            zh,
            "AI Race Engineer & Voice settings saved.",
            "AI 赛道工程师与语音设置已保存。"
        )
    }))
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
    zh: bool,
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

    Ok(json!({
        "notice": tr(
            zh,
            "Auto Race Strategy settings saved.",
            "正赛自动策略设置已保存。"
        )
    }))
}

fn apply_settings_submit(
    state: &Arc<Mutex<AppState>>,
    values: &Value,
    zh: bool,
) -> Result<Value, String> {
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

    Ok(json!({ "notice": tr(zh, "Settings saved.", "设置已保存。") }))
}

fn handle_click(state: &Arc<Mutex<AppState>>, click_id: &str, zh: bool) -> Result<Value, String> {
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
        return Ok(json!({
            "notice": if zh {
                format!("已将第 {lap_num} 圈导出为 latest/hotlap.csv")
            } else {
                format!("Exported Lap {lap_num} as latest/hotlap.csv")
            }
        }));
    }

    if let Some(cmd_id) = click_id.strip_prefix("apply_cmd:") {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let commands_dir = guard.config.commands_dir(&guard.data_dir);
        guard.command_bridge.mark_applied(cmd_id, &commands_dir)?;
        guard.bump_ui_version();
        return Ok(json!({
            "notice": if zh {
                format!("已将指令 {cmd_id} 标记为已应用。")
            } else {
                format!("Marked command {cmd_id} as applied.")
            }
        }));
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
            let target = report.export_root.join("latest");
            Ok(json!({
                "notice": if zh {
                    format!("已导出遥测数据至 {}", target.display())
                } else {
                    format!("Exported telemetry to {}", target.display())
                }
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
                if zh {
                    format!(
                        "（已从 {} 字符截断至 {} 字符）",
                        loaded.raw_char_count,
                        crate::memory::MAX_CUSTOM_PERSONA_CHARS
                    )
                } else {
                    format!(
                        " (truncated from {} to {} chars)",
                        loaded.raw_char_count,
                        crate::memory::MAX_CUSTOM_PERSONA_CHARS
                    )
                }
            } else if zh {
                format!("（{} 字符）", loaded.raw_char_count)
            } else {
                format!(" ({} chars)", loaded.raw_char_count)
            };
            Ok(json!({
                "notice": if zh {
                    format!(
                        "已重新加载角色卡“{}”[{}]{trunc}，CLI 会话已重置，修改立即生效。",
                        loaded.display_name, loaded.id
                    )
                } else {
                    format!(
                        "Reloaded persona '{}' [{}]{trunc}. CLI session reset so edits apply immediately.",
                        loaded.display_name, loaded.id
                    )
                }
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
                    if zh {
                        format!("已将角色 [{persona_id}] 的 {count} 份周末日志文件归档至 memory/weekends/archive/。")
                    } else {
                        format!("Archived {count} weekend log file(s) for persona [{persona_id}] into memory/weekends/archive/.")
                    }
                } else if zh {
                    format!("角色 [{persona_id}] 当前没有可归档的比赛周末日志。")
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
                "notice": if zh {
                    format!("已将角色卡 [{persona_id}] 及其记忆目录移至系统回收站，并切回默认角色。")
                } else {
                    format!("Moved persona [{persona_id}] (and its memory folder) to Recycle Bin and switched back to default.")
                }
            }))
        }
        "clear_session" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.tracker.clear_session();
            guard.bump_ui_version();
            Ok(json!({
                "notice": tr(zh, "Cleared in-memory session data.", "已清空当前内存中的赛段数据。")
            }))
        }
        "reset_export_dir" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.config.custom_export_dir.clear();
            let cfg = guard.config.clone();
            let data_dir = guard.data_dir.clone();
            cfg.save(&data_dir)?;
            let _ = write_mcp_config_example(&cfg, &data_dir);
            guard.bump_ui_version();
            let target = cfg.effective_export_dir(&data_dir);
            Ok(json!({
                "notice": if zh {
                    format!("已恢复默认导出目录：{}", target.display())
                } else {
                    format!("Reset export folder to default: {}", target.display())
                }
            }))
        }
        "write_mcp_config" => {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let path = write_mcp_config_example(&guard.config, &guard.data_dir)?;
            Ok(json!({
                "notice": if zh {
                    format!("已生成 MCP 与 CLI 配置说明：{}", path.display())
                } else {
                    format!("Wrote MCP & Antigravity CLI setup guide to {}", path.display())
                }
            }))
        }
        "test_mic_stt" => {
            let (cfg, cache_dir, already_listening) = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.radio_hub.mic_listening {
                    (guard.config.clone(), guard.cache_dir.clone(), true)
                } else {
                    guard.radio_hub.mic_listening = true;
                    guard.radio_hub.last_mic_status = Some(
                        tr(
                            zh,
                            "Testing mic (recording 3s — speak now)...",
                            "正在测试麦克风（录音 3 秒，请说话）…",
                        )
                        .to_string(),
                    );
                    guard.radio_hub.last_stt_error = None;
                    guard.bump_ui_version();
                    (guard.config.clone(), guard.cache_dir.clone(), false)
                }
            };
            if already_listening {
                return Ok(json!({
                    "notice": tr(
                        zh,
                        "Microphone capture is already active — please wait for it to finish.",
                        "麦克风正在录音中，请等待本次采集结束。"
                    )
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
                            Some(if zh {
                                format!(
                                    "3 秒测试期间 STT ({}) 未识别到文字。",
                                    cfg.stt_provider.as_str()
                                )
                            } else {
                                format!(
                                    "STT ({}) returned empty text during 3s test.",
                                    cfg.stt_provider.as_str()
                                )
                            })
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
                "notice": if zh {
                    format!(
                        "正在录音 3 秒（STT：{stt_label}）——请说话，结果将显示在下方的“最近麦克风录音 / 最近识别到的语音内容”中。"
                    )
                } else {
                    format!(
                        "Recording microphone for 3 seconds (STT: {stt_label}) — speak now, result will appear under Last Mic Capture / Last Heard Mic Speech."
                    )
                }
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
                        "notice": if zh {
                            format!(
                                "{} 验证通过（{ver}，路径 {exe}）— 已加载 {model_count} 个模型。MCP：{mcp_summary}",
                                provider.label()
                            )
                        } else {
                            format!(
                                "{} verified ({ver}) at {exe} — loaded {model_count} model(s). MCP: {mcp_summary}",
                                provider.label()
                            )
                        }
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
                    let notice = if zh {
                        format!(
                            "{} MCP 已自动配置：{}（{}）",
                            provider.label(),
                            status.summary,
                            status.config_files.join(", ")
                        )
                    } else {
                        format!(
                            "{} MCP configured: {} ({})",
                            provider.label(),
                            status.summary,
                            status.config_files.join(", ")
                        )
                    };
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
                        if zh {
                            format!(
                                "API 验证通过（{verified_url}）— 已加载 {model_count} 个模型，请在下方下拉框选择。"
                            )
                        } else {
                            format!(
                                "API verified ({verified_url}) — loaded {model_count} model(s). Select a model from the dropdown below."
                            )
                        }
                    } else if zh {
                        format!(
                            "API 可连通（{verified_url}），但 /models 返回 0 条记录，请手动输入模型名称。"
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
                    if zh {
                        format!(
                            "已检测到 {count} 个本机 Windows TTS 音色，请在下方下拉框选择后点击保存。"
                        )
                    } else {
                        format!(
                            "Detected {count} local Windows TTS voice(s). Pick one from the dropdown and click Save."
                        )
                    }
                } else {
                    tr(
                        zh,
                        "No local Windows TTS voices detected on this OS (auto language fallback active).",
                        "当前系统未检测到本地 Windows TTS 音色（将自动按语言回退）。",
                    )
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
            Ok(json!({
                "notice": tr(
                    zh,
                    "Reset Antigravity CLI race session. Next radio call will start a fresh conversation.",
                    "已重置 CLI 赛事会话，下一次电台呼叫将开启全新对话上下文。"
                )
            }))
        }
        "reload_pending_file" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let ingested = poll_pending_command_file(&mut guard)?;
            guard.bump_ui_version();
            let msg = if ingested {
                tr(
                    zh,
                    "Loaded and validated commands/pending_setup.json.",
                    "已加载并校验 commands/pending_setup.json。",
                )
            } else {
                tr(
                    zh,
                    "No new changes found in commands/pending_setup.json.",
                    "commands/pending_setup.json 中没有新变更。",
                )
            };
            Ok(json!({ "notice": msg }))
        }
        "mark_all_applied" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            let n = guard.command_bridge.mark_all_applied(&commands_dir)?;
            guard.bump_ui_version();
            Ok(json!({
                "notice": if zh {
                    format!("已将 {n} 条指令标记为已应用。")
                } else {
                    format!("Marked {n} command(s) as applied.")
                }
            }))
        }
        "clear_commands" => {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let commands_dir = guard.config.commands_dir(&guard.data_dir);
            guard.command_bridge.clear(&commands_dir)?;
            guard.bump_ui_version();
            Ok(json!({
                "notice": tr(zh, "Cleared AI command queue.", "已清空 AI 指令队列。")
            }))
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
    let zh = detect_swofty_ui_is_zh(&guard.data_dir);
    let mut items = vec![
        format!("UDP :{}", guard.config.udp_port),
        guard.config.sampling_mode.as_str().to_string(),
    ];
    if guard.config.mcp_http_enabled {
        items.push(format!("MCP :{}", guard.config.mcp_http_port));
    }
    json!({
        "label": tr(zh, "AI ENGINEER", "AI 赛道工程师"),
        "items": items
    })
}
