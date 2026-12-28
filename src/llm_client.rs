use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::command_bridge::{CarSetupPatch, PitStrategyPatch};
use crate::config::AddonConfig;
use crate::memory::{MemoryNoteDraft, execute_race_memory_tool, race_memory_openai_tool};
use crate::tracker::SummaryExport;
use crate::voice_io::base64_encode;

/// Optional persona & race memory context passed into LLM API queries.
#[derive(Debug, Clone)]
pub struct MemoryQueryContext {
    pub export_root: PathBuf,
    pub persona_id: String,
    pub current_track: Option<String>,
    pub hot_memory_context: Option<String>,
    pub resolved_style_instruction: Option<String>,
    pub enable_memory_tool: bool,
}

/// Structured engineering response parsed from DeepSeek / OpenAI-compatible chat completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineerLlmReply {
    /// Optional brief verbatim transcript of driver audio when using native multimodal `input_audio`.
    #[serde(default)]
    pub heard_transcript: String,
    /// Concise pit-wall radio message (<= 240 UTF-8 bytes, spoken back to driver over team radio).
    pub radio_reply: String,
    /// Optional detailed corner/strategy analysis shown in Swofty Launcher UI.
    #[serde(default)]
    pub detailed_notes: String,
    /// Optional validated car setup adjustments pushed into AI Commands.
    #[serde(default)]
    pub car_setup_patch: Option<CarSetupPatch>,
    /// Optional pit-stop / ERS / compound strategy patch.
    #[serde(default)]
    pub pit_strategy_patch: Option<PitStrategyPatch>,
    /// Optional stock F1 25 voice command to trigger (legacy single string, e.g. `"Box"`).
    #[serde(default)]
    pub run_game_command: Option<String>,
    /// Optional ordered list of stock F1 25 voice commands to execute (e.g. `["tyre:wet", "wing:up", "Box"]`).
    #[serde(default)]
    pub run_game_commands: Vec<String>,
    /// Optional durable note saved into the active persona's Markdown memory in the same turn (0 extra rounds).
    #[serde(default)]
    pub memory_note: Option<MemoryNoteDraft>,
}

/// Build the OpenAI-compatible `/chat/completions` JSON request body (text-only OR multimodal `input_audio`).
pub fn build_engineer_chat_body(
    config: &AddonConfig,
    driver_question: &str,
    summary: &SummaryExport,
    hotlap_csv: Option<&str>,
    available_voice_commands: &[String],
    allow_mfd_actions: bool,
    audio_wav: Option<&[u8]>,
) -> serde_json::Value {
    build_engineer_chat_body_with_memory(
        config,
        driver_question,
        summary,
        hotlap_csv,
        available_voice_commands,
        allow_mfd_actions,
        audio_wav,
        None,
    )
}

/// Build an OpenAI-compatible `/chat/completions` body with persona style override, compact hot
/// memory context, and optional `race_memory` Function Calling tool schema.
#[allow(clippy::too_many_arguments)]
pub fn build_engineer_chat_body_with_memory(
    config: &AddonConfig,
    driver_question: &str,
    summary: &SummaryExport,
    hotlap_csv: Option<&str>,
    available_voice_commands: &[String],
    allow_mfd_actions: bool,
    audio_wav: Option<&[u8]>,
    memory_ctx: Option<&MemoryQueryContext>,
) -> serde_json::Value {
    let summary_json = serde_json::to_string(summary).unwrap_or_else(|_| "{}".to_string());
    let trace_excerpt = compact_hotlap_for_prompt(hotlap_csv);
    let voice_cmds_str = if available_voice_commands.is_empty() {
        "(not reported yet; canonical tokens like tyre:wet, tyre:inter, tyre:soft, tyre:medium, tyre:hard, wing:up, wing:down, wing:balance, Box are still supported)".to_string()
    } else {
        available_voice_commands.join(", ")
    };

    let style_instruction = memory_ctx
        .and_then(|m| m.resolved_style_instruction.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| config.engineer_style_instruction());

    let action_instruction = if allow_mfd_actions {
        concat!(
            "Action boundaries (BE ACCURATE in radio_reply — NEVER claim garage-only fields were auto-applied in-game):\n",
            "- AUTO-APPLIED ON TRACK via pit_strategy_patch: brake_bias_pct (50-70), diff_on_throttle_pct (10-100), diff_off_throttle_pct (10-100), target_fuel_mix (Lean|Standard|Rich|Max). Note: returning to the garage in Practice/Qualifying shows the saved garage preset.\n",
            "- AUTO-APPLIED AT RACE PIT STOP: target_tyre_compound (Soft|Medium|Hard|Inter|Wet), box_this_lap (true), next_tyre_pressure_psi ({rl,rr,fl,fr} 18-32), strategy_prompt_response (confirm|keep), and (Race sessions ONLY, NOT Practice/Qualifying) next_front_wing_action (up|down|balance) / next_front_wing_value (0-50).\n",
            "- MANUAL IN GARAGE ONLY: car_setup_patch garage fields (front_wing, rear_wing, anti-roll bars, ride height, camber, toe, suspension, brake pressure, engine braking) CANNOT be written into F1 25's Garage Car Setup screen automatically; they are listed in Swofty's AI Commands tab for the driver to set manually in the garage. target_ers_deploy_mode is also advisory for the driver's wheel button."
        )
    } else {
        "ADVISORY ONLY MODE: Do NOT trigger Box, MFD, or pit-stop execution. Set car_setup_patch: null, pit_strategy_patch: null, and run_game_commands: []. Convey recommendations verbally in radio_reply and detailed_notes only."
    };

    let audio_schema_field = if audio_wav.is_some() {
        "  \"heard_transcript\": \"brief verbatim transcript of what the driver spoke in the attached WAV audio\",\n"
    } else {
        ""
    };

    let memory_instruction = if memory_ctx.is_some_and(|m| m.enable_memory_tool) {
        "\nOn-demand Race Memory: You have the `race_memory` tool (`index`/`search`/`read`/`note`). For live telemetry questions already answered by summary.json, answer immediately in 1 turn WITHOUT calling any tool. Call `race_memory` ONLY when recalling past sessions, prior setups/tyre wear baselines, driver preferences, or prior agreements. To save a durable preference/note alongside your final reply without an extra round, you may also populate optional `memory_note`."
    } else {
        ""
    };

    let system_prompt = format!(
        concat!(
            "You are an expert F1 25 / F1 26 Formula 1 Race Engineer on the pit wall. ",
            "Analyze the telemetry summary (track, weather & rain forecast, safety car & SC/VSC/red flag period counts, ",
            "race_position including rival laps_delta & result_status, live_tyres (compound, age, wear, surface/inner temps, live hot pressure_psi), ",
            "tyre_sets (remaining spare fresh/used sets, lifespan, lap delta vs fitted), ",
            "fuel_and_ers, car_damage with aero/tyre/brake/blister/faults/PU durability, ",
            "active CarSetupData, and recent_laps with S1/S2/S3, tyre wear delta, max/avg core temps, fuel_used_kg, ",
            "ers_deployed_mj, ers_harvested_total_mj, ers_net_energy_mj (+ charge, - drain), ers_deploy_mode_pct) and hotlap trace (including hot tyre_psi_*).\n",
            "{action_instruction}{memory_instruction}\n",
            "{style_instruction}\n",
            "Return ONLY a single valid JSON object (no markdown fences) with this schema:\n",
            "{{\n",
            "{audio_schema_field}",
            "  \"radio_reply\": \"spoken team radio reply following the requested style & length above (no newlines; in-game subtitle auto-truncates to 240 UTF-8 bytes)\",\n",
            "  \"detailed_notes\": \"concise multi-point technical breakdown\",\n",
            "  \"car_setup_patch\": null or partial object with any of: front_wing(0-50), rear_wing(0-50), on_throttle_diff_pct(10-100), off_throttle_diff_pct(10-100), front_camber(-4.5..0), rear_camber(-3..0), front_toe(-0.5..0.5), rear_toe(-0.5..0.5), front_suspension(1-41), rear_suspension(1-41), front_anti_roll_bar(1-41), rear_anti_roll_bar(1-41), front_ride_height(1-60), rear_ride_height(1-60), brake_pressure_pct(80-100), brake_bias_pct(50-70), engine_braking_pct(50-100), tyre_pressure_psi({{rl,rr,fl,fr}} 18-32),\n",
            "  \"pit_strategy_patch\": null or {{next_tyre_pressure_psi, next_front_wing_value, next_front_wing_action, target_tyre_compound, target_ers_deploy_mode, target_fuel_mix, brake_bias_pct, diff_on_throttle_pct, diff_off_throttle_pct, box_this_lap, strategy_prompt_response}},\n",
            "  \"run_game_commands\": [] or list of additional stock voice commands from active F1 25 list,\n",
            "  \"memory_note\": null or {{\"target\": \"driver_profile|track|weekend\", \"track\": \"optional track name\", \"text\": \"concise durable note\", \"tags\": [\"optional\"]}}\n",
            "}}"
        ),
        action_instruction = action_instruction,
        memory_instruction = memory_instruction,
        style_instruction = style_instruction,
        audio_schema_field = audio_schema_field,
    );

    let memory_block = memory_ctx
        .and_then(|m| m.hot_memory_context.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n\n=== Active Persona Memory Index ===\n{s}"))
        .unwrap_or_default();

    let user_content = if let Some(wav) = audio_wav {
        let b64 = base64_encode(wav);
        let text_context = format!(
            "Listen carefully to the attached driver team-radio WAV audio clip, transcribe what the driver asked into `heard_transcript`, and answer as their race engineer.{memory_block}\n\n=== Active F1 25 voice commands ===\n{voice_cmds_str}\n\n=== summary.json ===\n{summary_json}\n\n=== hotlap.csv (sampled) ===\n{trace_excerpt}"
        );
        json!([
            { "type": "text", "text": text_context },
            { "type": "input_audio", "input_audio": { "data": b64, "format": "wav" } }
        ])
    } else {
        let user_prompt = format!(
            "Driver radio message: {driver_question}{memory_block}\n\n=== Active F1 25 voice commands ===\n{voice_cmds_str}\n\n=== summary.json ===\n{summary_json}\n\n=== hotlap.csv (sampled) ===\n{trace_excerpt}"
        );
        json!(user_prompt)
    };

    let mut body = json!({
        "model": config.llm_model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_content }
        ],
        "temperature": 0.2
    });

    // DeepSeek chat & Gemini support JSON object mode; deepseek-reasoner and some audio-preview models reject it.
    let lower_model = config.llm_model.to_ascii_lowercase();
    if lower_model.contains("reasoner") {
        body.as_object_mut().unwrap().remove("temperature");
    } else if audio_wav.is_none() || !lower_model.contains("audio") {
        body["response_format"] = json!({ "type": "json_object" });
    }

    if memory_ctx.is_some_and(|m| m.enable_memory_tool) {
        body["tools"] = json!([race_memory_openai_tool()]);
        body["tool_choice"] = json!("auto");
    }

    body
}

/// Query DeepSeek (or any OpenAI-compatible Chat Completions endpoint) with the driver's question,
/// active telemetry summary, compact hotlap trace excerpt, and live F1 25 voice commands.
pub fn query_engineer_llm(
    config: &AddonConfig,
    driver_question: &str,
    summary: &SummaryExport,
    hotlap_csv: Option<&str>,
    available_voice_commands: &[String],
    allow_mfd_actions: bool,
) -> Result<EngineerLlmReply, String> {
    query_engineer_llm_with_audio(
        config,
        driver_question,
        summary,
        hotlap_csv,
        available_voice_commands,
        allow_mfd_actions,
        None,
    )
}

/// Query an OpenAI-compatible Chat Completions endpoint with either text or raw native multimodal WAV audio.
pub fn query_engineer_llm_with_audio(
    config: &AddonConfig,
    driver_question: &str,
    summary: &SummaryExport,
    hotlap_csv: Option<&str>,
    available_voice_commands: &[String],
    allow_mfd_actions: bool,
    audio_wav: Option<&[u8]>,
) -> Result<EngineerLlmReply, String> {
    query_engineer_llm_with_memory(
        config,
        driver_question,
        summary,
        hotlap_csv,
        available_voice_commands,
        allow_mfd_actions,
        audio_wav,
        None,
    )
}

fn post_chat_completion(
    endpoint: &str,
    api_key: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, (Option<u16>, String)> {
    match ureq::post(endpoint)
        .timeout(std::time::Duration::from_secs(45))
        .set("Authorization", &format!("Bearer {api_key}"))
        .set("Content-Type", "application/json")
        .send_json(body.clone())
    {
        Ok(resp) => resp
            .into_json::<serde_json::Value>()
            .map_err(|e| (None, format!("LLM response was not JSON: {e}"))),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err((Some(code), format!("LLM HTTP {code}: {text}")))
        }
        Err(ureq::Error::Transport(t)) => Err((None, format!("LLM HTTP request failed: {t}"))),
    }
}

/// Query an OpenAI-compatible Chat Completions endpoint with persona memory context and bounded
/// on-demand Function Calling (`race_memory`, max 2 tool rounds + graceful fallback if provider rejects `tools`).
#[allow(clippy::too_many_arguments)]
pub fn query_engineer_llm_with_memory(
    config: &AddonConfig,
    driver_question: &str,
    summary: &SummaryExport,
    hotlap_csv: Option<&str>,
    available_voice_commands: &[String],
    allow_mfd_actions: bool,
    audio_wav: Option<&[u8]>,
    memory_ctx: Option<&MemoryQueryContext>,
) -> Result<EngineerLlmReply, String> {
    if config.llm_api_key.is_empty() {
        return Err("LLM API key is not configured in Settings.".to_string());
    }

    let endpoint = format!(
        "{}/chat/completions",
        config.llm_base_url.trim_end_matches('/')
    );
    let mut body = build_engineer_chat_body_with_memory(
        config,
        driver_question,
        summary,
        hotlap_csv,
        available_voice_commands,
        allow_mfd_actions,
        audio_wav,
        memory_ctx,
    );

    let mut val = match post_chat_completion(&endpoint, &config.llm_api_key, &body) {
        Ok(v) => v,
        Err((Some(code), _)) if (code == 400 || code == 422) && body.get("tools").is_some() => {
            // Graceful fallback for OpenAI-compatible gateways/models that reject `tools`.
            if let Some(obj) = body.as_object_mut() {
                obj.remove("tools");
                obj.remove("tool_choice");
            }
            post_chat_completion(&endpoint, &config.llm_api_key, &body).map_err(|(_, e)| e)?
        }
        Err((_, e)) => return Err(e),
    };

    const MAX_TOOL_ROUNDS: usize = 2;
    let is_en = config.engineer_language == "en";

    if let Some(mctx) = memory_ctx
        && mctx.enable_memory_tool
    {
        for round in 0..MAX_TOOL_ROUNDS {
            let tool_calls = val["choices"][0]["message"]["tool_calls"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if tool_calls.is_empty() {
                break;
            }

            let assistant_msg = val["choices"][0]["message"].clone();
            if let Some(messages) = body["messages"].as_array_mut() {
                messages.push(assistant_msg);
                for (tc_idx, tc) in tool_calls.iter().enumerate() {
                    let call_id = tc["id"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{round}_{tc_idx}"));
                    let fn_name = tc["function"]["name"].as_str().unwrap_or_default();
                    let raw_args = &tc["function"]["arguments"];
                    let parsed_args: serde_json::Value = if let Some(s) = raw_args.as_str() {
                        serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                    } else if raw_args.is_object() {
                        raw_args.clone()
                    } else {
                        json!({})
                    };

                    let tool_result_str = if fn_name == "race_memory" {
                        match execute_race_memory_tool(
                            &mctx.export_root,
                            &mctx.persona_id,
                            mctx.current_track.as_deref(),
                            &parsed_args,
                            is_en,
                        ) {
                            Ok(res) => {
                                serde_json::to_string(&res).unwrap_or_else(|_| "{}".to_string())
                            }
                            Err(err) => json!({ "error": err }).to_string(),
                        }
                    } else {
                        json!({ "error": format!("Unsupported tool `{fn_name}`") }).to_string()
                    };

                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": tool_result_str
                    }));
                }
            }

            // On the last allowed tool round, remove `tools` to guarantee a final JSON reply.
            if round + 1 >= MAX_TOOL_ROUNDS
                && let Some(obj) = body.as_object_mut()
            {
                obj.remove("tools");
                obj.remove("tool_choice");
            }

            val =
                post_chat_completion(&endpoint, &config.llm_api_key, &body).map_err(|(_, e)| e)?;
        }
    }

    let raw_content = val["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| format!("LLM response missing choices[0].message.content: {val}"))?;

    parse_llm_reply_json(raw_content)
}

/// Extract and parse the JSON object from LLM text (gracefully stripping markdown code fences if present).
pub fn parse_llm_reply_json(raw: &str) -> Result<EngineerLlmReply, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or(trimmed);

    if let Ok(parsed) = serde_json::from_str::<EngineerLlmReply>(stripped) {
        return Ok(parsed);
    }

    // Fallback: locate the outermost `{ ... }` block.
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}'))
        && end > start
        && let Ok(parsed) = serde_json::from_str::<EngineerLlmReply>(&stripped[start..=end])
    {
        return Ok(parsed);
    }

    // Final graceful fallback: treat raw text as spoken radio reply.
    Ok(EngineerLlmReply {
        heard_transcript: String::new(),
        radio_reply: trimmed.chars().take(120).collect(),
        detailed_notes: trimmed.to_string(),
        car_setup_patch: None,
        pit_strategy_patch: None,
        run_game_command: None,
        run_game_commands: Vec::new(),
        memory_note: None,
    })
}

/// Downsample `hotlap.csv` further if > 160 rows so DeepSeek radio replies stay fast (< 3s) and token-lean.
fn compact_hotlap_for_prompt(hotlap_csv: Option<&str>) -> String {
    let Some(csv) = hotlap_csv else {
        return "(no completed hotlap recorded yet)".to_string();
    };
    let lines: Vec<&str> = csv.lines().collect();
    if lines.len() <= 165 {
        return csv.to_string();
    }
    let header = lines[0];
    let data = &lines[1..];
    let stride = (data.len() / 150).max(1);
    let mut out = String::with_capacity(header.len() + 160 * 160);
    out.push_str(header);
    out.push('\n');
    for (idx, line) in data.iter().enumerate() {
        if idx % stride == 0 || idx + 1 == data.len() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Result of verifying an OpenAI-compatible LLM API endpoint and fetching `GET /models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiVerifyResult {
    pub base_url: String,
    pub models: Vec<String>,
}

/// Verify an OpenAI-compatible LLM API endpoint by calling `GET {base_url}/models`
/// with the configured Bearer API key and extracting the available model IDs.
pub fn verify_llm_api_and_list_models(
    base_url: &str,
    api_key: &str,
) -> Result<ApiVerifyResult, String> {
    let base = base_url.trim().trim_end_matches('/');
    let key = api_key.trim();
    if base.is_empty() || !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(
            "LLM Base URL must start with http:// or https:// (e.g. https://api.deepseek.com/v1)."
                .to_string(),
        );
    }
    if key.is_empty() {
        return Err(
            "LLM API Key is empty. Enter your API key and click Save before verifying.".to_string(),
        );
    }

    let endpoint = format!("{base}/models");
    let resp = match ureq::get(&endpoint)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {key}"))
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            let preview: String = body.trim().chars().take(200).collect();
            let hint = match code {
                401 | 403 => "invalid or unauthorized API key",
                404 => "provider may not expose /models (check Base URL or set model manually)",
                _ => "API returned error status",
            };
            return Err(if preview.is_empty() {
                format!("HTTP {code} from {endpoint} ({hint}).")
            } else {
                format!("HTTP {code} from {endpoint} ({hint}): {preview}")
            });
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(format!("Failed connecting to {endpoint}: {t}"));
        }
    };

    let val: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("API /models response was not valid JSON: {e}"))?;

    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    let items = val["data"]
        .as_array()
        .or_else(|| val["models"].as_array())
        .or_else(|| val.as_array());
    if let Some(arr) = items {
        for item in arr {
            let id = item["id"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .or_else(|| item.as_str())
                .unwrap_or_default()
                .trim();
            if !id.is_empty() && seen.insert(id.to_string()) {
                models.push(id.to_string());
            }
        }
    }
    models.sort();

    Ok(ApiVerifyResult {
        base_url: base.to_string(),
        models,
    })
}
