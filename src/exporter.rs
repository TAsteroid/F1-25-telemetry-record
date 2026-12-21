use std::path::{Path, PathBuf};

use serde_json::json;

use crate::config::AddonConfig;
use crate::tracker::TelemetryTracker;

/// Write file contents safely on both Windows and Linux without leaving partial files behind.
pub fn atomic_write_file(target: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let tmp = target.with_extension(format!(
        "{}.tmp",
        target
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("part")
    ));
    std::fs::write(&tmp, contents)
        .map_err(|e| format!("failed to write temp file {}: {e}", tmp.display()))?;

    // On Windows `fs::rename` fails if the destination already exists, so remove it first when needed.
    if std::fs::rename(&tmp, target).is_err() {
        let _ = std::fs::remove_file(target);
        if let Err(rename_err) = std::fs::rename(&tmp, target) {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(target, contents).map_err(|write_err| {
                format!(
                    "failed to write {}: rename={rename_err}, direct={write_err}",
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ExportReport {
    pub export_root: PathBuf,
    pub latest_summary_path: PathBuf,
    pub latest_hotlap_path: Option<PathBuf>,
    pub session_dir: PathBuf,
}

/// Export `summary.json`, `hotlap.csv`, and optional per-lap CSVs to `<export_dir>/latest/` & `sessions/`.
pub fn export_telemetry(
    tracker: &mut TelemetryTracker,
    config: &AddonConfig,
    data_dir: &Path,
    export_summary: bool,
    export_hotlap: bool,
    completed_lap_num: Option<u8>,
) -> Result<ExportReport, String> {
    let root = config.effective_export_dir(data_dir);
    let latest_dir = root.join("latest");
    let session_folder = tracker.active_session_folder();
    let session_dir = root.join("sessions").join(&session_folder);

    std::fs::create_dir_all(&latest_dir)
        .map_err(|e| format!("failed to create {}: {e}", latest_dir.display()))?;
    std::fs::create_dir_all(&session_dir)
        .map_err(|e| format!("failed to create {}: {e}", session_dir.display()))?;

    let latest_summary_path = latest_dir.join("summary.json");
    if export_summary {
        let summary = tracker.build_summary(config, None);
        let json_bytes = serde_json::to_vec_pretty(&summary).map_err(|e| e.to_string())?;
        atomic_write_file(&latest_summary_path, &json_bytes)?;
        atomic_write_file(&session_dir.join("summary.json"), &json_bytes)?;
    }

    let mut latest_hotlap_path = None;
    if export_hotlap && let Some(csv) = tracker.render_hotlap_csv(config.hotlap_selection) {
        let path = latest_dir.join("hotlap.csv");
        atomic_write_file(&path, csv.as_bytes())?;
        atomic_write_file(&session_dir.join("hotlap.csv"), csv.as_bytes())?;
        latest_hotlap_path = Some(path);
    }

    if config.save_per_lap_csv
        && let Some(lap_num) = completed_lap_num
        && let Some(lap_csv) = tracker.render_lap_csv(lap_num)
    {
        let lap_path = session_dir
            .join("laps")
            .join(format!("lap_{lap_num:02}.csv"));
        atomic_write_file(&lap_path, lap_csv.as_bytes())?;
    }

    Ok(ExportReport {
        export_root: root,
        latest_summary_path,
        latest_hotlap_path,
        session_dir,
    })
}

/// Write a ready-to-copy `mcp_config.example.json` into the active export directory.
pub fn write_mcp_config_example(config: &AddonConfig, data_dir: &Path) -> Result<PathBuf, String> {
    let root = config.effective_export_dir(data_dir);
    let exe_path = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "bin/f1-ai-engineer-helper.exe".to_string());
    let http_url = format!("http://127.0.0.1:{}/mcp", config.mcp_http_port);
    let api_base = format!("http://127.0.0.1:{}", config.mcp_http_port);
    let export_dir_str = root.display().to_string();

    let srv_name = &config.agy_mcp_server_name;
    let payload = json!({
        "_note": "Choose streamable_http (recommended) OR stdio. For hands-free Antigravity CLI (`agy`) auto-wake during races, register the MCP server and add the scoped permissions.allow rule below.",
        "streamable_http_example": {
            "mcpServers": {
                srv_name: {
                    "url": http_url
                }
            }
        },
        "stdio_example": {
            "mcpServers": {
                srv_name: {
                    "command": exe_path,
                    "args": [
                        "--mcp",
                        "--api-url", api_base,
                        "--export-dir", export_dir_str
                    ]
                }
            }
        },
        "antigravity_cli_setup": {
            "step_1_sign_in_once": "agy",
            "step_2_register_mcp_http": format!("agy mcp add {srv_name} {http_url}"),
            "step_3_scoped_permissions_file": "~/.gemini/antigravity-cli/settings.json (Windows: %USERPROFILE%\\.gemini\\antigravity-cli\\settings.json)",
            "step_3_permissions_json": {
                "permissions": {
                    "allow": [format!("mcp({srv_name}/*)")]
                }
            }
        }
    });

    let target = root.join("mcp_config.example.json");
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
    atomic_write_file(&target, &bytes)?;
    Ok(target)
}
