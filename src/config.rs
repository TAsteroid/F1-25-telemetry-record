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
        std::fs::rename(&tmp, &path).map_err(|e| format!("failed to commit config: {e}"))?;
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
