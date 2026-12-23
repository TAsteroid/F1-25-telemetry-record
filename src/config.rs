use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Downsampling strategy for `hotlap.csv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingMode {
    /// 5 Hz time-based sampling (every 200 ms; ~400-450 rows for an 80-90s lap).
    #[serde(rename = "5hz")]
    Hz5,
    /// 10 Hz time-based sampling (every 100 ms; ~800-900 rows per lap).
    #[serde(rename = "10hz")]
    Hz10,
    /// Distance-based sampling every 12 m (~440 rows on a 5.3 km track).
    Distance12m,
    /// Distance-based sampling every 15 m (~350-400 rows on a 5.3-6.0 km track).
    Distance15m,
}

impl SamplingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hz5 => "5hz",
            Self::Hz10 => "10hz",
            Self::Distance12m => "distance_12m",
            Self::Distance15m => "distance_15m",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Hz5 => "5 Hz (Recommended, ~400-450 rows/lap)",
            Self::Hz10 => "10 Hz (~800-900 rows/lap)",
            Self::Distance12m => "Every 12 m (~440 rows/lap)",
            Self::Distance15m => "Every 15 m (~360 rows/lap)",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "5hz" => Some(Self::Hz5),
            "10hz" => Some(Self::Hz10),
            "distance_12m" => Some(Self::Distance12m),
            "distance_15m" => Some(Self::Distance15m),
            _ => None,
        }
    }
}

/// Strategy used to automatically choose which completed lap is exported as `latest/hotlap.csv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotlapSelectionMode {
    /// Fastest valid lap in the current session (falls back to latest completed lap if none valid).
    FastestValid,
    /// Always export the most recently completed lap.
    LatestCompleted,
}

impl HotlapSelectionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FastestValid => "fastest_valid",
            Self::LatestCompleted => "latest_completed",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "fastest_valid" => Some(Self::FastestValid),
            "latest_completed" => Some(Self::LatestCompleted),
            _ => None,
        }
    }
}

/// How in-game radio / MFD requests are handled (Antigravity CLI, MCP, DeepSeek API, or Both).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineerMode {
    /// Automatically wake a warm persistent Antigravity CLI (`agy --input-format stream-json`) session that drives MCP tools and replies to team radio.
    AntigravityCli,
    /// Record into MCP inbox + SSE (for Antigravity) AND auto-reply via DeepSeek / OpenAI-compatible API when API key is set.
    Both,
    /// Only auto-reply via DeepSeek / OpenAI-compatible API.
    DeepseekApi,
    /// Only queue into MCP inbox + SSE for external MCP clients (Antigravity / custom agents).
    McpOnly,
}

impl EngineerMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AntigravityCli => "antigravity_cli",
            Self::Both => "both",
            Self::DeepseekApi => "deepseek_api",
            Self::McpOnly => "mcp_only",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::AntigravityCli => "Antigravity CLI (agy Auto-Wake + MCP, Hands-Free)",
            Self::Both => "Both (MCP Inbox for Antigravity + DeepSeek API Auto-Reply)",
            Self::DeepseekApi => "DeepSeek / OpenAI-Compatible API Only",
            Self::McpOnly => "MCP Inbox & SSE Only (Manual Antigravity / Agent)",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "antigravity_cli" => Some(Self::AntigravityCli),
            "both" => Some(Self::Both),
            "deepseek_api" => Some(Self::DeepseekApi),
            "mcp_only" => Some(Self::McpOnly),
            _ => None,
        }
    }

    pub fn uses_llm(&self) -> bool {
        matches!(self, Self::Both | Self::DeepseekApi)
    }

    pub fn uses_agy_cli(&self) -> bool {
        matches!(self, Self::AntigravityCli)
    }
}

/// Speech-to-Text provider used when the player presses F1 25's Talk key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SttProvider {
    /// Built-in offline Windows System.Speech recognition (zero install, zero API key).
    WindowsNative,
    /// OpenAI-compatible `/audio/transcriptions` API (Groq Whisper, SiliconFlow SenseVoice, OpenAI Whisper).
    OpenaiCompatible,
    /// Local whisper.cpp CLI binary (`whisper-cli.exe`).
    WhisperCli,
}

impl SttProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WindowsNative => "windows_native",
            Self::OpenaiCompatible => "openai_compatible",
            Self::WhisperCli => "whisper_cli",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "windows_native" => Some(Self::WindowsNative),
            "openai_compatible" => Some(Self::OpenaiCompatible),
            "whisper_cli" => Some(Self::WhisperCli),
            _ => None,
        }
    }
}

/// Text-to-Speech provider used to play AI Engineer replies back over F1 25 team radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsProvider {
    /// Built-in offline Windows SAPI SpeechSynthesizer (16-bit PCM WAV, Chinese & English, zero setup).
    WindowsSapi,
    /// OpenAI-compatible `/audio/speech` endpoint returning WAV audio.
    OpenaiCompatible,
    /// Text-only radio subtitle / Swofty UI log (no WAV audio).
    TextOnly,
}

impl TtsProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WindowsSapi => "windows_sapi",
            Self::OpenaiCompatible => "openai_compatible",
            Self::TextOnly => "text_only",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "windows_sapi" => Some(Self::WindowsSapi),
            "openai_compatible" => Some(Self::OpenaiCompatible),
            "text_only" => Some(Self::TextOnly),
            _ => None,
        }
    }
}

/// Persistent addon configuration stored in `$DATA/addon-data/<id>/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddonConfig {
    /// UDP port to listen on for F1 25 / F1 26 telemetry packets.
    pub udp_port: u16,
    /// Optional UDP forward target (e.g. `127.0.0.1:20778`) to share UDP packets with SimHub, etc.
    pub udp_forward_addr: String,
    /// Sampling mode for `hotlap.csv` (defaults to 5 Hz).
    pub sampling_mode: SamplingMode,
    /// Number of recent laps included in `summary.json` (default 5, range 1..=20).
    pub recent_laps_window: usize,
    /// Automatic hotlap selection policy.
    pub hotlap_selection: HotlapSelectionMode,
    /// Custom directory for telemetry exports (`latest/`, `sessions/`, `commands/`).
    /// Empty string means use the default `<data_dir>/exports`.
    pub custom_export_dir: String,
    /// Whether to save individual per-lap CSV files under `sessions/<id>/laps/`.
    pub save_per_lap_csv: bool,
    /// Enable the built-in localhost HTTP + Streamable HTTP MCP server (`127.0.0.1`).
    pub mcp_http_enabled: bool,
    /// Localhost port for the built-in MCP / REST HTTP server (default 20779).
    pub mcp_http_port: u16,
    /// Automatically watch `<export_dir>/commands/pending_setup.json` for AI file commands.
    pub watch_command_file: bool,

    // --- v0.2.0 AI Race Engineer & Radio Voice Settings ---
    /// Routing mode for radio/MFD requests (`both` | `deepseek_api` | `mcp_only`).
    pub engineer_mode: EngineerMode,
    /// Preferred reply language (`zh` or `en`).
    pub engineer_language: String,
    /// OpenAI-compatible chat completions base URL (default DeepSeek: `https://api.deepseek.com/v1`).
    pub llm_base_url: String,
    /// API key for DeepSeek / OpenAI-compatible LLM (stored locally in config.json only).
    pub llm_api_key: String,
    /// Model name (e.g. `deepseek-chat`, `deepseek-reasoner`).
    pub llm_model: String,

    /// Speech-to-Text backend for in-game Radio Talk key.
    pub stt_provider: SttProvider,
    /// OpenAI-compatible STT base URL (e.g. `https://api.siliconflow.cn/v1` or `https://api.groq.com/openai/v1`).
    pub stt_base_url: String,
    /// Optional API key for cloud STT.
    pub stt_api_key: String,
    /// Cloud STT model (e.g. `FunAudioLLM/SenseVoiceSmall` or `whisper-large-v3-turbo`).
    pub stt_model: String,
    /// Optional local `whisper-cli.exe` path & model path separated by `|` (`whisper-cli.exe|ggml-small.bin`).
    pub whisper_cli_cmd: String,

    /// Text-to-Speech backend for playing AI replies back over F1 25 team radio.
    pub tts_provider: TtsProvider,
    /// Optional OpenAI-compatible TTS base URL.
    pub tts_base_url: String,
    /// Optional API key for cloud TTS.
    pub tts_api_key: String,
    /// Optional TTS model & voice (`tts-1`, `alloy`, etc.).
    pub tts_model: String,
    pub tts_voice: String,

    // --- v0.3.0 Antigravity CLI (`agy`) Auto-Wake Headless Settings ---
    /// Path or executable name for Antigravity CLI (default: `"agy"`).
    pub agy_cli_path: String,
    /// Optional Antigravity model slug (e.g. `gemini-4-hydrogen-medium`, `gemini-3.8-flash-medium`; empty = CLI default).
    pub agy_model: String,
    /// Optional reasoning effort (`""` default, `"low"`, `"medium"`, `"high"`).
    pub agy_effort: String,
    /// MCP server ID registered in Antigravity (`~/.gemini/config/mcp_config.json`), default `"f1-25-ai-engineer"`.
    pub agy_mcp_server_name: String,
    /// Optional: pass `--dangerously-skip-permissions` to `agy` (default `false`; prefer scoped `mcp(f1-25-ai-engineer/*)` in settings.json).
    pub agy_skip_permissions: bool,

    // --- v0.4.0 Auto Race Strategy Briefings ---
    /// Master switch for automatic race strategy briefings during races/sprints.
    pub auto_strategy_enabled: bool,
    /// Trigger every N completed laps (`0` = disabled, range `0..=50`).
    pub auto_strategy_lap_interval: u8,
    /// Trigger when Full Safety Car or Virtual Safety Car deploys.
    pub auto_strategy_on_safety_car: bool,
    /// Trigger when a Red Flag is shown.
    pub auto_strategy_on_red_flag: bool,
    /// Trigger on sudden aero/tyre damage spikes, DRS/ERS faults, or engine blown/seized.
    pub auto_strategy_on_damage: bool,
    /// Damage delta threshold in percentage points (`1..=50`).
    pub auto_strategy_damage_threshold_pct: u8,
    /// Trigger once when entering the final N laps.
    pub auto_strategy_on_final_laps: bool,
    /// Remaining laps threshold for final-laps briefing (`1..=20`).
    pub auto_strategy_final_laps_count: u8,
    /// Allow auto-strategy briefings to execute live MFD/pit/Box actions (`false` = advisory only).
    pub auto_strategy_allow_mfd_actions: bool,
}

impl Default for AddonConfig {
    fn default() -> Self {
        Self {
            udp_port: 20777,
            udp_forward_addr: String::new(),
            sampling_mode: SamplingMode::Hz5,
            recent_laps_window: 5,
            hotlap_selection: HotlapSelectionMode::FastestValid,
            custom_export_dir: String::new(),
            save_per_lap_csv: true,
            mcp_http_enabled: true,
            mcp_http_port: 20779,
            watch_command_file: true,

            engineer_mode: EngineerMode::Both,
            engineer_language: "zh".to_string(),
            llm_base_url: "https://api.deepseek.com/v1".to_string(),
            llm_api_key: String::new(),
            llm_model: "deepseek-chat".to_string(),

            stt_provider: SttProvider::WindowsNative,
            stt_base_url: "https://api.siliconflow.cn/v1".to_string(),
            stt_api_key: String::new(),
            stt_model: "FunAudioLLM/SenseVoiceSmall".to_string(),
            whisper_cli_cmd: String::new(),

            tts_provider: TtsProvider::WindowsSapi,
            tts_base_url: String::new(),
            tts_api_key: String::new(),
            tts_model: "tts-1".to_string(),
            tts_voice: "alloy".to_string(),

            agy_cli_path: "agy".to_string(),
            agy_model: String::new(),
            agy_effort: "low".to_string(),
            agy_mcp_server_name: "f1-25-ai-engineer".to_string(),
            agy_skip_permissions: false,

            auto_strategy_enabled: true,
            auto_strategy_lap_interval: 10,
            auto_strategy_on_safety_car: true,
            auto_strategy_on_red_flag: true,
            auto_strategy_on_damage: true,
            auto_strategy_damage_threshold_pct: 10,
            auto_strategy_on_final_laps: true,
            auto_strategy_final_laps_count: 5,
            auto_strategy_allow_mfd_actions: false,
        }
    }
}

impl AddonConfig {
    pub fn config_path(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::config_path(data_dir);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .map(|mut c| {
                    c.sanitize();
                    c
                })
                .unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("failed to create data dir {}: {e}", data_dir.display()))?;
        let path = Self::config_path(data_dir);
        let tmp = data_dir.join("config.json.tmp");
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, body).map_err(|e| format!("failed to write config: {e}"))?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                std::fs::write(
                    &path,
                    serde_json::to_string_pretty(self).unwrap_or_default(),
                )
                .map_err(|e| format!("failed to commit config: {e}"))?;
            }
        }
        Ok(())
    }

    pub fn sanitize(&mut self) {
        if self.udp_port == 0 {
            self.udp_port = 20777;
        }
        if self.mcp_http_port == 0 {
            self.mcp_http_port = 20779;
        }
        self.recent_laps_window = self.recent_laps_window.clamp(1, 20);
        self.custom_export_dir = self.custom_export_dir.trim().to_string();
        self.udp_forward_addr = self.udp_forward_addr.trim().to_string();
        self.llm_base_url = self.llm_base_url.trim().trim_end_matches('/').to_string();
        if self.llm_base_url.is_empty() {
            self.llm_base_url = "https://api.deepseek.com/v1".to_string();
        }
        self.llm_api_key = self.llm_api_key.trim().to_string();
        self.llm_model = self.llm_model.trim().to_string();
        if self.llm_model.is_empty() {
            self.llm_model = "deepseek-chat".to_string();
        }
        if self.engineer_language != "en" {
            self.engineer_language = "zh".to_string();
        }
        self.stt_base_url = self.stt_base_url.trim().trim_end_matches('/').to_string();
        self.stt_api_key = self.stt_api_key.trim().to_string();
        self.stt_model = self.stt_model.trim().to_string();
        self.whisper_cli_cmd = self.whisper_cli_cmd.trim().to_string();
        self.tts_base_url = self.tts_base_url.trim().trim_end_matches('/').to_string();
        self.tts_api_key = self.tts_api_key.trim().to_string();
        self.tts_model = self.tts_model.trim().to_string();
        self.tts_voice = self.tts_voice.trim().to_string();

        self.agy_cli_path = self.agy_cli_path.trim().to_string();
        if self.agy_cli_path.is_empty() {
            self.agy_cli_path = "agy".to_string();
        }
        self.agy_model = self.agy_model.trim().to_string();
        self.agy_effort = match self.agy_effort.trim().to_ascii_lowercase().as_str() {
            "low" => "low".to_string(),
            "medium" => "medium".to_string(),
            "high" => "high".to_string(),
            "xhigh" => "xhigh".to_string(),
            "max" => "max".to_string(),
            _ => String::new(),
        };
        self.agy_mcp_server_name = self.agy_mcp_server_name.trim().to_string();
        if self.agy_mcp_server_name.is_empty() {
            self.agy_mcp_server_name = "f1-25-ai-engineer".to_string();
        }

        self.auto_strategy_lap_interval = self.auto_strategy_lap_interval.min(50);
        self.auto_strategy_damage_threshold_pct =
            self.auto_strategy_damage_threshold_pct.clamp(1, 50);
        self.auto_strategy_final_laps_count = self.auto_strategy_final_laps_count.clamp(1, 20);
    }

    /// Resolve the active export root directory (custom path if set, else `<data_dir>/exports`).
    pub fn effective_export_dir(&self, data_dir: &Path) -> PathBuf {
        if self.custom_export_dir.is_empty() {
            data_dir.join("exports")
        } else {
            PathBuf::from(&self.custom_export_dir)
        }
    }

    /// Directory containing `pending_setup.json`, `command_queue.json`, and `command_status.json`.
    pub fn commands_dir(&self, data_dir: &Path) -> PathBuf {
        self.effective_export_dir(data_dir).join("commands")
    }
}
