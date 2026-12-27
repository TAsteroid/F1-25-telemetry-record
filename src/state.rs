use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::agy_cli::{AgyCliBridge, CliMcpStatus, CliProbeResult};
use crate::command_bridge::CommandBridge;
use crate::config::AddonConfig;
use crate::llm_client::ApiVerifyResult;
use crate::radio_hub::RadioHub;
use crate::tracker::TelemetryTracker;
use crate::voice_io::LocalTtsVoice;

/// Shared runtime state synchronized across the Swofty RPC loop, UDP listener, and MCP HTTP server.
pub struct AppState {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub config: AddonConfig,
    pub tracker: TelemetryTracker,
    pub command_bridge: CommandBridge,
    pub radio_hub: RadioHub,
    pub agy_bridge: AgyCliBridge,

    pub udp_bound_port: Option<u16>,
    pub udp_error: Option<String>,
    pub mcp_bound_port: Option<u16>,
    pub mcp_error: Option<String>,
    pub last_export_path: Option<PathBuf>,
    pub last_export_error: Option<String>,

    /// Cached result from the latest CLI agent detection & `models` probe.
    pub cli_probe: Option<CliProbeResult>,
    pub cli_probe_error: Option<String>,
    /// Cached result from the latest CLI MCP registration & permissions check/merge.
    pub cli_mcp_status: Option<CliMcpStatus>,
    pub cli_mcp_error: Option<String>,
    /// Cached result from the latest LLM API verification (`GET /models`).
    pub api_verify: Option<ApiVerifyResult>,
    pub api_verify_error: Option<String>,
    /// Cached local Windows TTS voices (SAPI + OneCore) enumerated on demand / startup.
    pub local_tts_voices: Vec<LocalTtsVoice>,
    pub local_tts_voices_probed: bool,

    pub ui_version: Arc<AtomicU64>,
}

impl AppState {
    pub fn new(data_dir: PathBuf, cache_dir: PathBuf, config: AddonConfig) -> Self {
        let mut command_bridge = CommandBridge::new();
        let commands_dir = config.commands_dir(&data_dir);
        command_bridge.load_existing_queue(&commands_dir);

        Self {
            data_dir,
            cache_dir,
            config,
            tracker: TelemetryTracker::new(),
            command_bridge,
            radio_hub: RadioHub::new(),
            agy_bridge: AgyCliBridge::new(),
            udp_bound_port: None,
            udp_error: None,
            mcp_bound_port: None,
            mcp_error: None,
            last_export_path: None,
            last_export_error: None,
            cli_probe: None,
            cli_probe_error: None,
            cli_mcp_status: None,
            cli_mcp_error: None,
            api_verify: None,
            api_verify_error: None,
            local_tts_voices: Vec::new(),
            local_tts_voices_probed: false,
            ui_version: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn bump_ui_version(&self) {
        self.ui_version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ui_version_value(&self) -> u64 {
        self.ui_version.load(Ordering::Relaxed)
    }
}
