use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::Sender;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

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

/// Outbound radio message queued for `native/ai_engineer_radio.dll` to play over F1 25 team radio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundRadioItem {
    pub id: String,
    pub text: String,
    pub vehicle: u8,
    pub has_audio: bool,
    pub run_game_command: String,
}

#[derive(Debug, Clone)]
pub struct RadioDllHeartbeat {
    pub dll_version: String,
    pub voice_armed: bool,
    pub radio_available: bool,
    pub mfd_available: bool,
    pub last_seen_utc: DateTime<Utc>,
}

/// Central hub for Plan A (MCP radio inbox + SSE) and Plan B (DeepSeek API + outbound team radio).
#[derive(Debug, Default)]
pub struct RadioHub {
    pub requests: Vec<RadioRequestRecord>,
    pub outbound_queue: VecDeque<OutboundRadioItem>,
    pub audio_clips: HashMap<String, Vec<u8>>,
    pub dll_heartbeat: Option<RadioDllHeartbeat>,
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

    pub fn record_heartbeat(
        &mut self,
        dll_version: String,
        voice_armed: bool,
        radio_available: bool,
        mfd_available: bool,
    ) {
        self.dll_heartbeat = Some(RadioDllHeartbeat {
            dll_version,
            voice_armed,
            radio_available,
            mfd_available,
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
        run_game_command: Option<String>,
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
                // Keep clip cache bounded.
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

        let outbound = OutboundRadioItem {
            id: clip_id,
            text: sanitized_text,
            vehicle: vehicle.min(21),
            has_audio,
            run_game_command: run_game_command.unwrap_or_default(),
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
            }),
        );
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
