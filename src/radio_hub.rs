use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::Sender;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::command_bridge::{CarSetupPatch, PitStrategyPatch};
use crate::protocol::types::CarSetupSnapshot;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RadioRequestStatus {
    /// Queued in MCP inbox / SSE waiting for Antigravity or another MCP client.
    PendingMcp,
    /// Currently being analyzed by DeepSeek / OpenAI-compatible LLM API.
    ProcessingLlm,
    /// Replied (by DeepSeek API or by MCP `reply_to_radio`).
    Replied,
    /// Failed to get an automated LLM reply.
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadioRequestRecord {
    pub id: String,
    pub created_at_utc: String,
    pub source: String,
    pub track: String,
    pub lap_number: u8,
    pub prompt_text: String,
    pub status: RadioRequestStatus,
    pub responder: Option<String>,
    pub radio_reply: Option<String>,
    pub detailed_notes: Option<String>,
    pub linked_command_id: Option<String>,
    pub error: Option<String>,
}

/// Structured live MFD, pit-stop, and voice actions executed in-game by `native/ai_engineer_radio.dll`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveGameActions {
    /// Linked `CommandBridge` command ID so the DLL can report execution results back.
    #[serde(default)]
    pub command_id: String,
    /// Instant live MFD brake bias (0.50 .. 0.70; `<= 0.0` means unchanged).
    #[serde(default)]
    pub brake_bias_ratio: f32,
    /// Instant live MFD on-throttle differential (0.10 .. 1.00; `<= 0.0` means unchanged).
    #[serde(default)]
    pub diff_on_throttle_ratio: f32,
    /// Instant live MFD off-throttle differential (0.10 .. 1.00; `<= 0.0` means unchanged).
    #[serde(default)]
    pub diff_off_throttle_ratio: f32,
    /// Instant live MFD fuel mix (`""` | `"lean"` | `"standard"` | `"rich"` | `"max"`).
    #[serde(default)]
    pub fuel_mix: String,
    /// Next pit-stop tyre pressures in PSI (`<= 0.0` means unchanged), UDP wheel order: `[rl, rr, fl, fr]`.
    #[serde(default)]
    pub pit_tyre_pressure_psi: [f32; 4],
    /// Ordered sequence of F1 25 stock voice/MFD commands executed with speech-safe pacing.
    /// Supports canonical intent tokens (`"tyre:wet"`, `"tyre:inter"`, `"tyre:soft"`,
    /// `"tyre:medium"`, `"tyre:hard"`, `"wing:up"`, `"wing:down"`, `"wing:balance"`,
    /// `"strategy:confirm"`, `"strategy:keep"`, `"Box"`) or literal command strings from `vc::commands()`.
    #[serde(default)]
    pub voice_commands: Vec<String>,
}

impl LiveGameActions {
    pub fn is_empty(&self) -> bool {
        self.brake_bias_ratio <= 0.0
            && self.diff_on_throttle_ratio <= 0.0
            && self.diff_off_throttle_ratio <= 0.0
            && self.fuel_mix.is_empty()
            && self.pit_tyre_pressure_psi.iter().all(|&p| p <= 0.0)
            && self.voice_commands.is_empty()
    }

    /// Translate structured setup/pit patches and explicit game voice commands into an executable DLL batch.
    pub fn from_patches(
        command_id: Option<&str>,
        car_setup_patch: Option<&CarSetupPatch>,
        pit_strategy_patch: Option<&PitStrategyPatch>,
        current_setup: Option<&CarSetupSnapshot>,
        extra_voice_commands: &[String],
        allow_live_setup_mfd: bool,
    ) -> Self {
        let mut out = Self {
            command_id: command_id.unwrap_or_default().to_string(),
            ..Self::default()
        };

        let mut push_voice = |cmd: String| {
            let trimmed = cmd.trim();
            if trimmed.is_empty() {
                return;
            }
            if !out
                .voice_commands
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.voice_commands.push(trimmed.to_string());
            }
        };

        // 1. Live MFD sliders from CarSetupPatch (when apply_mode permits live MFD execution)
        if allow_live_setup_mfd && let Some(s) = car_setup_patch {
            if let Some(bb) = s.brake_bias_pct {
                out.brake_bias_ratio = (bb as f32 / 100.0).clamp(0.50, 0.70);
            }
            if let Some(diff_on) = s.on_throttle_diff_pct {
                out.diff_on_throttle_ratio = (diff_on as f32 / 100.0).clamp(0.10, 1.00);
            }
            if let Some(diff_off) = s.off_throttle_diff_pct {
                out.diff_off_throttle_ratio = (diff_off as f32 / 100.0).clamp(0.10, 1.00);
            }
        }

        // 2. Pit strategy & live MFD overrides (higher priority than car_setup_patch)
        if let Some(p) = pit_strategy_patch {
            if let Some(bb) = p.brake_bias_pct {
                out.brake_bias_ratio = (bb as f32 / 100.0).clamp(0.50, 0.70);
            }
            if let Some(diff_on) = p.diff_on_throttle_pct {
                out.diff_on_throttle_ratio = (diff_on as f32 / 100.0).clamp(0.10, 1.00);
            }
            if let Some(diff_off) = p.diff_off_throttle_pct {
                out.diff_off_throttle_ratio = (diff_off as f32 / 100.0).clamp(0.10, 1.00);
            }
            if let Some(mix) = &p.target_fuel_mix {
                let norm = mix.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "lean" | "standard" | "rich" | "max") {
                    out.fuel_mix = norm;
                }
            }
            if let Some(tp) = &p.next_tyre_pressure_psi {
                out.pit_tyre_pressure_psi = [
                    tp.rl.unwrap_or(0.0),
                    tp.rr.unwrap_or(0.0),
                    tp.fl.unwrap_or(0.0),
                    tp.fr.unwrap_or(0.0),
                ];
            }
            if let Some(comp) = &p.target_tyre_compound
                && let Some(token) = normalize_tyre_compound_token(comp)
            {
                push_voice(token.to_string());
            }
            if let Some(action) = &p.next_front_wing_action {
                if let Some(token) = normalize_wing_action_token(action) {
                    push_voice(token.to_string());
                }
            } else if let Some(target_wing) = p.next_front_wing_value
                && let Some(cur) = current_setup
            {
                let baseline = if cur.next_front_wing_value > 0.0 {
                    cur.next_front_wing_value
                } else {
                    cur.front_wing as f32
                };
                if target_wing > baseline + 0.4 {
                    push_voice("wing:up".to_string());
                } else if target_wing < baseline - 0.4 {
                    push_voice("wing:down".to_string());
                }
            }
            if let Some(resp) = &p.strategy_prompt_response {
                let lower = resp.trim().to_ascii_lowercase();
                if lower.starts_with("confirm") {
                    push_voice("strategy:confirm".to_string());
                } else if lower.starts_with("keep") {
                    push_voice("strategy:keep".to_string());
                }
            }
            if p.box_this_lap == Some(true) {
                push_voice("Box".to_string());
            }
        }

        // 3. Explicit raw or canonical voice commands
        for raw in extra_voice_commands {
            push_voice(raw.clone());
        }

        out
    }
}

fn normalize_tyre_compound_token(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("full wet")
        || lower == "wet"
        || lower == "wets"
        || lower == "w"
        || raw.contains("全雨")
        || raw.contains("大雨")
    {
        Some("tyre:wet")
    } else if lower.contains("inter")
        || lower == "i"
        || raw.contains("半雨")
        || raw.contains("中性雨")
    {
        Some("tyre:inter")
    } else if lower.contains("soft") || lower == "s" || raw.contains("软胎") {
        Some("tyre:soft")
    } else if lower.contains("med") || lower == "m" || raw.contains("中性") || raw.contains("黄胎")
    {
        Some("tyre:medium")
    } else if lower.contains("hard") || lower == "h" || raw.contains("硬胎") || raw.contains("白胎")
    {
        Some("tyre:hard")
    } else {
        None
    }
}

fn normalize_wing_action_token(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "up" | "increase" | "more" | "+" => Some("wing:up"),
        "down" | "decrease" | "less" | "-" => Some("wing:down"),
        "balance" | "balanced" | "reset" | "default" => Some("wing:balance"),
        _ => None,
    }
}

/// Outbound radio message and/or live MFD action batch queued for `native/ai_engineer_radio.dll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundRadioItem {
    pub id: String,
    pub text: String,
    pub vehicle: u8,
    pub has_audio: bool,
    /// Legacy single-command field (kept populated with first voice command for backwards compatibility).
    pub run_game_command: String,
    /// Full live MFD, pit-stop, and multi-command voice action bundle.
    #[serde(default)]
    pub live_actions: LiveGameActions,
}

#[derive(Debug, Clone)]
pub struct RadioDllHeartbeat {
    pub dll_version: String,
    pub voice_armed: bool,
    pub radio_available: bool,
    pub mfd_available: bool,
    pub cars_live_available: bool,
    pub fuel_mix_available: bool,
    pub setup_queue_available: bool,
    pub available_voice_commands: Vec<String>,
    pub last_seen_utc: DateTime<Utc>,
}

/// Central hub for Plan A (MCP radio inbox + SSE), Antigravity CLI (`agy`), and Plan B (DeepSeek API + outbound team radio).
#[derive(Debug, Default)]
pub struct RadioHub {
    pub requests: Vec<RadioRequestRecord>,
    pub outbound_queue: VecDeque<OutboundRadioItem>,
    pub audio_clips: HashMap<String, Vec<u8>>,
    pub dll_heartbeat: Option<RadioDllHeartbeat>,
    pub agy_status: crate::agy_cli::AgyCliStatus,
    pub last_heard_text: Option<String>,
    pub mic_listening: bool,
    sse_subscribers: Vec<Sender<String>>,
    next_seq: u64,
}

impl RadioHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_dll_connected(&self) -> bool {
        self.dll_heartbeat.as_ref().is_some_and(|hb| {
            Utc::now()
                .signed_duration_since(hb.last_seen_utc)
                .num_seconds()
                .abs()
                <= 15
        })
    }

    pub fn available_voice_commands(&self) -> &[String] {
        self.dll_heartbeat
            .as_ref()
            .map(|hb| hb.available_voice_commands.as_slice())
            .unwrap_or(&[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_heartbeat(
        &mut self,
        dll_version: String,
        voice_armed: bool,
        radio_available: bool,
        mfd_available: bool,
        cars_live_available: bool,
        fuel_mix_available: bool,
        setup_queue_available: bool,
        available_voice_commands: Vec<String>,
    ) {
        self.dll_heartbeat = Some(RadioDllHeartbeat {
            dll_version,
            voice_armed,
            radio_available,
            mfd_available,
            cars_live_available,
            fuel_mix_available,
            setup_queue_available,
            available_voice_commands,
            last_seen_utc: Utc::now(),
        });
    }

    pub fn add_sse_subscriber(&mut self, tx: Sender<String>) {
        self.sse_subscribers.push(tx);
    }

    pub fn broadcast_sse(&mut self, event_name: &str, payload: &serde_json::Value) {
        let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
        let frame = format!("event: {event_name}\ndata: {data}\n\n");
        self.sse_subscribers
            .retain(|tx| tx.send(frame.clone()).is_ok());
    }

    pub fn create_request(
        &mut self,
        source: &str,
        prompt_text: String,
        track: String,
        lap_number: u8,
        initial_status: RadioRequestStatus,
    ) -> RadioRequestRecord {
        self.next_seq += 1;
        let now = Utc::now();
        let id = format!("rad-{}-{:03}", now.format("%H%M%S"), self.next_seq);
        let rec = RadioRequestRecord {
            id,
            created_at_utc: now.to_rfc3339(),
            source: source.to_string(),
            track,
            lap_number,
            prompt_text,
            status: initial_status,
            responder: None,
            radio_reply: None,
            detailed_notes: None,
            linked_command_id: None,
            error: None,
        };
        self.requests.push(rec.clone());
        if self.requests.len() > 30 {
            let drain = self.requests.len() - 30;
            self.requests.drain(..drain);
        }
        self.broadcast_sse(
            "radio_request",
            &serde_json::to_value(&rec).unwrap_or_default(),
        );
        rec
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_replied(
        &mut self,
        request_id: Option<&str>,
        responder: &str,
        radio_reply: String,
        detailed_notes: Option<String>,
        linked_command_id: Option<String>,
        vehicle: u8,
        audio_wav: Option<Vec<u8>>,
        live_actions: LiveGameActions,
    ) -> OutboundRadioItem {
        let clip_id = if let Some(req_id) = request_id {
            if let Some(req) = self.requests.iter_mut().rev().find(|r| r.id == req_id) {
                req.status = RadioRequestStatus::Replied;
                req.responder = Some(responder.to_string());
                req.radio_reply = Some(radio_reply.clone());
                req.detailed_notes = detailed_notes.clone();
                req.linked_command_id = linked_command_id.clone();
                req.error = None;
            }
            req_id.to_string()
        } else if let Some(req) = self.requests.iter_mut().rev().find(|r| {
            matches!(
                r.status,
                RadioRequestStatus::PendingMcp | RadioRequestStatus::ProcessingLlm
            )
        }) {
            req.status = RadioRequestStatus::Replied;
            req.responder = Some(responder.to_string());
            req.radio_reply = Some(radio_reply.clone());
            req.detailed_notes = detailed_notes.clone();
            req.linked_command_id = linked_command_id.clone();
            req.error = None;
            req.id.clone()
        } else {
            self.next_seq += 1;
            format!("msg-{:03}", self.next_seq)
        };

        let sanitized_text = sanitize_for_radio(&radio_reply);
        let has_audio = if let Some(wav) = audio_wav {
            if wav.len() > 44 {
                self.audio_clips.insert(clip_id.clone(), wav);
                if self.audio_clips.len() > 16 {
                    let keys: Vec<String> = self.audio_clips.keys().take(4).cloned().collect();
                    for k in keys {
                        if k != clip_id {
                            self.audio_clips.remove(&k);
                        }
                    }
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        let legacy_cmd = live_actions
            .voice_commands
            .first()
            .cloned()
            .unwrap_or_default();
        let outbound = OutboundRadioItem {
            id: clip_id,
            text: sanitized_text,
            vehicle: vehicle.min(21),
            has_audio,
            run_game_command: legacy_cmd,
            live_actions,
        };
        self.outbound_queue.push_back(outbound.clone());
        while self.outbound_queue.len() > 16 {
            self.outbound_queue.pop_front();
        }
        self.broadcast_sse(
            "radio_reply",
            &serde_json::json!({
                "id": outbound.id,
                "responder": responder,
                "radio_reply": outbound.text,
                "detailed_notes": detailed_notes,
                "linked_command_id": linked_command_id,
                "live_actions": outbound.live_actions,
            }),
        );
        outbound
    }

    /// Queue a live MFD / pit action batch for the DLL without speaking a team radio message.
    pub fn enqueue_live_actions(
        &mut self,
        vehicle: u8,
        live_actions: LiveGameActions,
    ) -> OutboundRadioItem {
        self.next_seq += 1;
        let legacy_cmd = live_actions
            .voice_commands
            .first()
            .cloned()
            .unwrap_or_default();
        let outbound = OutboundRadioItem {
            id: format!("act-{:03}", self.next_seq),
            text: String::new(),
            vehicle: vehicle.min(21),
            has_audio: false,
            run_game_command: legacy_cmd,
            live_actions,
        };
        self.outbound_queue.push_back(outbound.clone());
        while self.outbound_queue.len() > 16 {
            self.outbound_queue.pop_front();
        }
        outbound
    }

    pub fn mark_error(&mut self, request_id: &str, err: String) {
        if let Some(req) = self.requests.iter_mut().rev().find(|r| r.id == request_id) {
            req.status = RadioRequestStatus::Error;
            req.error = Some(err);
        }
    }

    pub fn pop_outbound(&mut self) -> Option<OutboundRadioItem> {
        self.outbound_queue.pop_front()
    }

    pub fn get_clip(&self, id: &str) -> Option<&[u8]> {
        self.audio_clips.get(id).map(Vec::as_slice)
    }

    pub fn pending_count(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    RadioRequestStatus::PendingMcp | RadioRequestStatus::ProcessingLlm
                )
            })
            .count()
    }
}

/// Sanitize reply text to Swofty `swofty::radio::Message` constraints (<= 240 UTF-8 bytes, no control chars).
pub fn sanitize_for_radio(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !clean.ends_with(' ') && !clean.is_empty() {
                clean.push(' ');
            }
        } else if !ch.is_control() {
            clean.push(ch);
        }
    }
    let trimmed = clean.trim();
    if trimmed.len() <= 240 {
        return trimmed.to_string();
    }
    let mut end = 240;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}
