use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Maximum Unicode character length for custom persona / style Markdown instructions.
pub const MAX_CUSTOM_PERSONA_CHARS: usize = 8_000;

/// Built-in default persona directory slug (cannot be deleted).
pub const DEFAULT_PERSONA_ID: &str = "default";

/// Maximum characters returned from a single `race_memory(action="read")` response.
const MAX_READ_CHARS: usize = 4_000;

/// Maximum note length written via `race_memory(action="note")`.
const MAX_NOTE_CHARS: usize = 1_000;

/// Metadata for an installed engineer persona under `<export_dir>/personas/<id>/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaMeta {
    pub id: String,
    pub display_name: String,
    pub persona_path: PathBuf,
    pub memory_dir: PathBuf,
    pub has_persona_file: bool,
    pub raw_char_count: usize,
    pub effective_char_count: usize,
    pub truncated: bool,
    pub memory_stats: PersonaMemoryStats,
}

/// Summary counts for a persona's isolated Markdown memory directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaMemoryStats {
    pub driver_notes: usize,
    pub track_files: usize,
    pub track_entries: usize,
    pub weekend_files: usize,
    pub weekend_entries: usize,
    pub total_entries: usize,
}

/// Active persona text loaded fresh from disk (with hash for CLI deduplication).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaLoaded {
    pub id: String,
    pub display_name: String,
    pub text: String,
    pub raw_char_count: usize,
    pub truncated: bool,
    pub content_hash: u64,
    pub from_file: bool,
}

/// Result returned when importing a `.md` / `.txt` character card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaImportResult {
    pub id: String,
    pub display_name: String,
    pub persona_path: PathBuf,
    pub memory_dir: PathBuf,
    pub raw_char_count: usize,
    pub truncated: bool,
}

/// Optional durable note that an LLM API reply can piggyback in a single turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryNoteDraft {
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Per-compound stint summary captured at session end.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompoundSessionStats {
    pub compound: String,
    pub laps: u16,
    pub avg_wear_pct_per_lap: Option<f32>,
    pub avg_core_temp_c: Option<f32>,
    pub avg_hot_psi: Option<f32>,
}

/// Compact session summary produced locally by `TelemetryTracker` when a session finishes or transitions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMemorySnapshot {
    pub track_name: String,
    pub session_type: String,
    pub weather: String,
    pub track_temp_c: i8,
    pub completed_laps: u16,
    pub fastest_valid_lap_ms: Option<u32>,
    pub fastest_s1_ms: Option<u32>,
    pub fastest_s2_ms: Option<u32>,
    pub fastest_s3_ms: Option<u32>,
    pub compound_stats: Vec<CompoundSessionStats>,
    pub avg_fuel_kg_per_lap: Option<f32>,
    pub avg_ers_net_mj_per_lap: Option<f32>,
    pub pit_stops: u8,
    pub sc_periods: u8,
    pub vsc_periods: u8,
    pub red_flag_periods: u8,
    pub final_position: Option<u8>,
    pub total_cars: Option<u8>,
    pub raw_archive_hint: Option<String>,
}

/// Compact radio / strategy / MFD event recorded into the active persona's weekend log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioMemoryEntry {
    pub track_name: String,
    pub session_type: String,
    pub lap_num: u8,
    pub tag: String,
    pub driver_prompt: String,
    pub engineer_reply: String,
    pub actions_summary: Option<String>,
}

/// Result of writing a durable note via `race_memory(action="note")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteWriteResult {
    pub saved: bool,
    pub duplicate: bool,
    pub entry_id: String,
    pub file_ref: String,
    pub path: String,
}

/// Recent in-session radio exchange passed into hot memory context.
#[derive(Debug, Clone)]
pub struct HotRadioTurn {
    pub lap_num: u8,
    pub source: String,
    pub driver: String,
    pub engineer: String,
}

/// Deterministic 64-bit FNV-1a hash (zero external dependencies).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn is_windows_reserved_name(s: &str) -> bool {
    let upper = s.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validate a persona directory ID against path traversal and Windows filename hazards.
pub fn is_valid_persona_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    if trimmed.starts_with('.') || trimmed.starts_with('_') || trimmed.ends_with('.') {
        return false;
    }
    if trimmed.contains("..") {
        return false;
    }
    if is_windows_reserved_name(trimmed) {
        return false;
    }
    trimmed.chars().all(|c| {
        !c.is_control()
            && !matches!(
                c,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
    })
}

/// Normalize an arbitrary filename or display title into a safe persona directory slug.
pub fn sanitize_persona_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            Some(ch)
        } else if ch.is_whitespace() || matches!(ch, '.' | '/' | '\\' | ':' | '|' | ',') {
            Some('-')
        } else {
            None
        };
        if let Some(c) = mapped {
            if c == '-' {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                    prev_dash = true;
                }
            } else {
                out.push(c);
                prev_dash = false;
            }
        }
        if out.chars().count() >= 48 {
            break;
        }
    }
    let cleaned = out
        .trim_matches(|c: char| c == '-' || c == '_' || c == '.')
        .to_string();
    if cleaned.is_empty() || !is_valid_persona_id(&cleaned) {
        "persona".to_string()
    } else {
        cleaned
    }
}

/// Slugify a track name for stable per-track Markdown filenames under `memory/tracks/<slug>.md`.
pub fn sanitize_track_slug(track_name: &str) -> String {
    let base = sanitize_persona_id(track_name);
    if base == "persona" {
        "unknown-track".to_string()
    } else {
        base
    }
}

pub fn personas_root(export_root: &Path) -> PathBuf {
    export_root.join("personas")
}

pub fn persona_dir(export_root: &Path, persona_id: &str) -> PathBuf {
    let safe_id = if is_valid_persona_id(persona_id) {
        persona_id
    } else {
        DEFAULT_PERSONA_ID
    };
    personas_root(export_root).join(safe_id)
}

pub fn persona_md_path(export_root: &Path, persona_id: &str) -> PathBuf {
    persona_dir(export_root, persona_id).join("persona.md")
}

pub fn persona_memory_dir(export_root: &Path, persona_id: &str) -> PathBuf {
    persona_dir(export_root, persona_id).join("memory")
}

fn driver_profile_path(memory_dir: &Path) -> PathBuf {
    memory_dir.join("driver_profile.md")
}

fn tracks_dir(memory_dir: &Path) -> PathBuf {
    memory_dir.join("tracks")
}

fn weekends_dir(memory_dir: &Path) -> PathBuf {
    memory_dir.join("weekends")
}

/// Extract a human-readable display name from YAML frontmatter `name:` / `title:` or first `# Heading`.
pub fn extract_persona_display_name(persona_id: &str, md_text: &str) -> String {
    let trimmed = md_text.trim_start_matches('\u{feff}').trim();
    if let Some(after_open) = trimmed.strip_prefix("---") {
        let mut lines = after_open.lines();
        // Skip rest of opening `---` line if any.
        let _ = lines.next();
        for line in lines {
            let l = line.trim();
            if l == "---" {
                break;
            }
            if let Some(rest) = l
                .strip_prefix("name:")
                .or_else(|| l.strip_prefix("title:"))
                .or_else(|| l.strip_prefix("Name:"))
                .or_else(|| l.strip_prefix("Title:"))
            {
                let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !val.is_empty() {
                    return val.chars().take(60).collect();
                }
            }
        }
    }
    for line in trimmed.lines().take(20) {
        let l = line.trim();
        if let Some(heading) = l.strip_prefix("# ") {
            let val = heading.trim();
            if !val.is_empty() {
                return val.chars().take(60).collect();
            }
        }
    }
    if persona_id == DEFAULT_PERSONA_ID {
        "Default Engineer".to_string()
    } else {
        persona_id.to_string()
    }
}

/// Ensure a persona's `memory/` directory and starter `driver_profile.md` exist.
pub fn ensure_persona_memory_space(
    export_root: &Path,
    persona_id: &str,
    is_en: bool,
) -> Result<PathBuf, String> {
    let mem_dir = persona_memory_dir(export_root, persona_id);
    fs::create_dir_all(tracks_dir(&mem_dir))
        .map_err(|e| format!("failed to create memory/tracks dir: {e}"))?;
    fs::create_dir_all(weekends_dir(&mem_dir))
        .map_err(|e| format!("failed to create memory/weekends dir: {e}"))?;

    let profile = driver_profile_path(&mem_dir);
    if !profile.exists() {
        let now = Utc::now().to_rfc3339();
        let starter = if is_en {
            format!(
                "---\npersona: {persona_id}\nscope: driver_profile\nupdated_utc: {now}\n---\n\n# Driver Profile & Preferences\n\n<!-- You can edit this file directly in Notepad / VS Code / Obsidian. The AI Race Engineer searches it on demand. -->\n"
            )
        } else {
            format!(
                "---\npersona: {persona_id}\nscope: driver_profile\nupdated_utc: {now}\n---\n\n# 车手档案与偏好（角色专属记忆）\n\n<!-- 你可以直接用记事本 / VS Code / Obsidian 编辑本文件，AI 赛道工程师会按需检索这里的偏好与约定。 -->\n"
            )
        };
        fs::write(&profile, starter)
            .map_err(|e| format!("failed to initialize {}: {e}", profile.display()))?;
    }
    Ok(mem_dir)
}

/// Ensure `personas/<id>/persona.md` exists (creating a helpful template for `default` if absent)
/// and return its path so Swofty can open it in the user's external editor.
pub fn ensure_persona_file_for_edit(
    export_root: &Path,
    persona_id: &str,
    is_en: bool,
) -> Result<PathBuf, String> {
    let safe_id = if is_valid_persona_id(persona_id) {
        persona_id
    } else {
        DEFAULT_PERSONA_ID
    };
    let dir = persona_dir(export_root, safe_id);
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create persona dir: {e}"))?;
    let _ = ensure_persona_memory_space(export_root, safe_id, is_en);
    let path = persona_md_path(export_root, safe_id);
    if !path.exists() {
        let template = if is_en {
            "---\nname: Default Engineer\n---\n\n# Default F1 Race Engineer Persona\n\n- Address the driver calmly and concisely like a real Formula 1 pit-wall race engineer.\n- Always prioritize actionable numbers: tyre wear/temps, gap to cars ahead/behind, pit window, fuel and ERS margin.\n- Under Safety Car / rain / car damage, state the call first (Box / Stay Out) before brief reasoning.\n\n<!-- Edit this Markdown file (up to 8,000 chars) and save. Click Reload Persona in Settings or wait for the next radio call to apply. -->\n"
        } else {
            "---\nname: 默认赛道工程师\n---\n\n# 默认 F1 赛道工程师角色卡\n\n- 身份与口吻：冷静、专业、果断的 F1 维修墙赛道工程师。\n- 称呼与风格：优先给出明确动作（进站/留场/调刹车平衡/切动力模式），再简短附上关键遥测依据（胎耗、胎温、前后车距、燃油与 ERS 余量）。\n- 关键工况：安全车、降雨或新增车损时先报决策，不讲多余废话。\n\n<!-- 提示：可直接用记事本 / VS Code 编辑本文件（上限 8,000 字符），保存后下次电台自动生效，也可在设置页点 Reload Persona 立即刷新。 -->\n"
        };
        fs::write(&path, template)
            .map_err(|e| format!("failed to write starter persona template: {e}"))?;
    }
    Ok(path)
}

/// Import a user-selected Markdown or text file into `<export_dir>/personas/<unique_id>/persona.md`.
pub fn import_persona_markdown(
    export_root: &Path,
    source_path: &Path,
    is_en: bool,
) -> Result<PersonaImportResult, String> {
    let raw_bytes = fs::read(source_path)
        .map_err(|e| format!("failed to read {}: {e}", source_path.display()))?;
    let raw_text = String::from_utf8(raw_bytes)
        .map_err(|_| "Persona file must be valid UTF-8 Markdown or plain text.".to_string())?;
    let cleaned = raw_text.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return Err("Selected persona file is empty.".to_string());
    }

    let file_stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("persona");
    let display_candidate = extract_persona_display_name(file_stem, cleaned);
    let base_slug = sanitize_persona_id(if file_stem.trim().is_empty() {
        &display_candidate
    } else {
        file_stem
    });

    // Reserve `"default"` so imports always create a dedicated persona folder.
    let initial_slug = if base_slug == DEFAULT_PERSONA_ID {
        "custom-engineer".to_string()
    } else {
        base_slug
    };
    let root = personas_root(export_root);
    fs::create_dir_all(&root).map_err(|e| format!("failed to create personas dir: {e}"))?;

    let mut chosen_id = initial_slug.clone();
    let mut suffix = 2u32;
    while root.join(&chosen_id).exists() {
        chosen_id = format!("{initial_slug}-{suffix}");
        suffix += 1;
    }

    let dest_dir = root.join(&chosen_id);
    fs::create_dir_all(&dest_dir).map_err(|e| format!("failed to create persona folder: {e}"))?;
    let dest_md = dest_dir.join("persona.md");
    fs::write(&dest_md, format!("{cleaned}\n"))
        .map_err(|e| format!("failed to save imported persona.md: {e}"))?;
    let mem_dir = ensure_persona_memory_space(export_root, &chosen_id, is_en)?;

    let raw_char_count = cleaned.chars().count();
    let truncated = raw_char_count > MAX_CUSTOM_PERSONA_CHARS;
    let display_name = extract_persona_display_name(&chosen_id, cleaned);

    Ok(PersonaImportResult {
        id: chosen_id,
        display_name,
        persona_path: dest_md,
        memory_dir: mem_dir,
        raw_char_count,
        truncated,
    })
}

/// Load the active persona's Markdown text fresh from disk (truncated to `MAX_CUSTOM_PERSONA_CHARS`).
pub fn load_active_persona_text(
    export_root: &Path,
    persona_id: &str,
    fallback_inline_prompt: &str,
) -> PersonaLoaded {
    let safe_id = if is_valid_persona_id(persona_id) {
        persona_id
    } else {
        DEFAULT_PERSONA_ID
    };
    let path = persona_md_path(export_root, safe_id);
    if let Ok(raw) = fs::read_to_string(&path) {
        let cleaned = raw.trim_start_matches('\u{feff}').trim();
        if !cleaned.is_empty() {
            let raw_char_count = cleaned.chars().count();
            let truncated = raw_char_count > MAX_CUSTOM_PERSONA_CHARS;
            let text: String = cleaned.chars().take(MAX_CUSTOM_PERSONA_CHARS).collect();
            let display_name = extract_persona_display_name(safe_id, cleaned);
            let content_hash = fnv1a64(format!("{safe_id}\n{text}").as_bytes());
            return PersonaLoaded {
                id: safe_id.to_string(),
                display_name,
                text,
                raw_char_count,
                truncated,
                content_hash,
                from_file: true,
            };
        }
    }

    let inline = fallback_inline_prompt.trim();
    let raw_char_count = inline.chars().count();
    let truncated = raw_char_count > MAX_CUSTOM_PERSONA_CHARS;
    let text: String = inline.chars().take(MAX_CUSTOM_PERSONA_CHARS).collect();
    let display_name = if safe_id == DEFAULT_PERSONA_ID {
        "Default Engineer".to_string()
    } else {
        safe_id.to_string()
    };
    let content_hash = fnv1a64(format!("{safe_id}\n{text}").as_bytes());
    PersonaLoaded {
        id: safe_id.to_string(),
        display_name,
        text,
        raw_char_count,
        truncated,
        content_hash,
        from_file: false,
    }
}

/// List all personas under `<export_dir>/personas/` (always including `default` first).
pub fn list_personas(export_root: &Path) -> Vec<PersonaMeta> {
    let root = personas_root(export_root);
    let mut ids = BTreeSet::new();
    ids.insert(DEFAULT_PERSONA_ID.to_string());

    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
                && is_valid_persona_id(name)
            {
                ids.insert(name.to_string());
            }
        }
    }

    let mut out = Vec::with_capacity(ids.len());
    // Ensure `default` is always first, followed by alphabetical order.
    let ordered: Vec<String> = std::iter::once(DEFAULT_PERSONA_ID.to_string())
        .chain(ids.into_iter().filter(|id| id != DEFAULT_PERSONA_ID))
        .collect();

    for id in ordered {
        let p_path = persona_md_path(export_root, &id);
        let mem_dir = persona_memory_dir(export_root, &id);
        let raw_opt = fs::read_to_string(&p_path).ok();
        let (has_persona_file, display_name, raw_char_count) = match raw_opt {
            Some(ref raw) => {
                let cleaned = raw.trim_start_matches('\u{feff}').trim();
                (
                    true,
                    extract_persona_display_name(&id, cleaned),
                    cleaned.chars().count(),
                )
            }
            None => (
                false,
                if id == DEFAULT_PERSONA_ID {
                    "Default Engineer".to_string()
                } else {
                    id.clone()
                },
                0,
            ),
        };
        let effective_char_count = raw_char_count.min(MAX_CUSTOM_PERSONA_CHARS);
        let truncated = raw_char_count > MAX_CUSTOM_PERSONA_CHARS;
        let memory_stats = collect_memory_stats(&mem_dir);
        out.push(PersonaMeta {
            id,
            display_name,
            persona_path: p_path,
            memory_dir: mem_dir,
            has_persona_file,
            raw_char_count,
            effective_char_count,
            truncated,
            memory_stats,
        });
    }
    out
}

/// Delete a non-default persona directory by sending it to the OS Recycle Bin on Windows
/// (`SHFileOperationW` with `FOF_ALLOWUNDO`), or moving to `<export_dir>/.trash/` on non-Windows.
pub fn delete_persona_to_recycle_bin(export_root: &Path, persona_id: &str) -> Result<(), String> {
    if !is_valid_persona_id(persona_id) {
        return Err("Invalid persona ID.".to_string());
    }
    if persona_id == DEFAULT_PERSONA_ID {
        return Err("The built-in default persona cannot be deleted.".to_string());
    }
    let dir = persona_dir(export_root, persona_id);
    if !dir.exists() {
        return Ok(());
    }
    send_path_to_recycle_bin(export_root, &dir)
}

#[cfg(windows)]
fn send_path_to_recycle_bin(_export_root: &Path, path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;

    #[repr(C)]
    struct ShFileOpStructW {
        hwnd: *mut c_void,
        w_func: u32,
        p_from: *const u16,
        p_to: *const u16,
        f_flags: u16,
        f_any_operations_aborted: i32,
        h_name_mappings: *mut c_void,
        lpsz_progress_title: *const u16,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHFileOperationW(lp_file_op: *mut ShFileOpStructW) -> i32;
    }

    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let abs_str = abs.to_string_lossy();
    // SHFileOperationW rejects extended-length `\\?\` prefixes.
    let clean_path = abs_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&abs_str)
        .replace('/', "\\");
    let mut wide: Vec<u16> = std::ffi::OsStr::new(&clean_path).encode_wide().collect();
    wide.push(0);
    wide.push(0);

    let mut op = ShFileOpStructW {
        hwnd: std::ptr::null_mut(),
        w_func: FO_DELETE,
        p_from: wide.as_ptr(),
        p_to: std::ptr::null(),
        f_flags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI,
        f_any_operations_aborted: 0,
        h_name_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.f_any_operations_aborted != 0 {
        return Err(format!(
            "Failed to move {} to Windows Recycle Bin (SHFileOperationW rc={rc}).",
            clean_path
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn send_path_to_recycle_bin(export_root: &Path, path: &Path) -> Result<(), String> {
    let trash_dir = export_root.join(".trash");
    fs::create_dir_all(&trash_dir)
        .map_err(|e| format!("failed to create trash directory: {e}"))?;
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("persona");
    let ts = Utc::now().format("%Y%m%d_%H%M%S");
    let dest = trash_dir.join(format!("{base}_{ts}"));
    fs::rename(path, &dest)
        .map_err(|e| format!("failed to move {} to trash: {e}", path.display()))?;
    Ok(())
}

/// Archive the active persona's current weekend Markdown logs into `memory/weekends/archive/`.
pub fn archive_active_weekend(
    export_root: &Path,
    persona_id: &str,
    current_track: Option<&str>,
) -> Result<usize, String> {
    let mem_dir = persona_memory_dir(export_root, persona_id);
    let wk_dir = weekends_dir(&mem_dir);
    if !wk_dir.exists() {
        return Ok(0);
    }
    let archive_dir = wk_dir.join("archive");
    let mut moved = 0usize;
    let target_slug = current_track
        .filter(|t| !t.trim().is_empty())
        .map(sanitize_track_slug);

    if let Ok(entries) = fs::read_dir(&wk_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Some(ref slug) = target_slug {
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                if !fname.contains(slug) {
                    continue;
                }
            }
            fs::create_dir_all(&archive_dir)
                .map_err(|e| format!("failed to create weekends/archive: {e}"))?;
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("weekend");
            let ts = Utc::now().format("%H%M%S");
            let dest = archive_dir.join(format!("{stem}_{ts}.md"));
            fs::rename(&p, &dest)
                .map_err(|e| format!("failed to archive {}: {e}", p.display()))?;
            moved += 1;
        }
    }
    Ok(moved)
}

fn format_lap_time_ms(ms: u32) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    let millis = ms % 1000;
    if mins > 0 {
        format!("{mins}:{secs:02}.{millis:03}")
    } else {
        format!("{secs}.{millis:03}")
    }
}

fn make_entry_id(prefix_seed: &str) -> String {
    let ts = Utc::now().format("%Y%m%d-%H%M%S");
    let h = fnv1a64(prefix_seed.as_bytes()) & 0xffff;
    format!("mem-{ts}-{h:04x}")
}

fn active_weekend_file_path(memory_dir: &Path, track_name: &str) -> PathBuf {
    let track_slug = sanitize_track_slug(track_name);
    let wk_dir = weekends_dir(memory_dir);
    // Reuse an existing weekend file for the same track from the last 4 days (Fri-Mon race weekend).
    if let Ok(entries) = fs::read_dir(&wk_dir) {
        let mut matching: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("md")
                    && p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.ends_with(&format!("_{track_slug}.md")))
            })
            .collect();
        matching.sort();
        if let Some(latest) = matching.pop()
            && let Ok(meta) = fs::metadata(&latest)
            && let Ok(modified) = meta.modified()
            && modified
                .elapsed()
                .map(|d| d.as_secs() <= 4 * 24 * 3600)
                .unwrap_or(false)
        {
            return latest;
        }
    }
    let date = Utc::now().format("%Y-%m-%d");
    wk_dir.join(format!("{date}_{track_slug}.md"))
}

fn ensure_markdown_with_frontmatter(
    path: &Path,
    persona_id: &str,
    scope: &str,
    track: Option<&str>,
    title: &str,
) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let now = Utc::now().to_rfc3339();
    let track_line = match track {
        Some(t) if !t.trim().is_empty() => format!("track: {}\n", t.trim()),
        _ => String::new(),
    };
    let header = format!(
        "---\npersona: {persona_id}\nscope: {scope}\n{track_line}updated_utc: {now}\n---\n\n# {title}\n"
    );
    fs::write(path, header).map_err(|e| format!("failed to create {}: {e}", path.display()))
}

fn append_markdown_block(path: &Path, block: &str) -> Result<(), String> {
    let mut existing = fs::read_to_string(path).unwrap_or_default();
    if !existing.ends_with('\n') && !existing.is_empty() {
        existing.push('\n');
    }
    existing.push('\n');
    existing.push_str(block.trim());
    existing.push('\n');
    fs::write(path, existing).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// Append a compact, locally-aggregated session summary (10-15 lines, zero LLM calls) to both
/// the active persona's weekend log and per-track baseline file.
pub fn append_session_summary(
    export_root: &Path,
    persona_id: &str,
    snap: &SessionMemorySnapshot,
    is_en: bool,
) -> Result<String, String> {
    let mem_dir = ensure_persona_memory_space(export_root, persona_id, is_en)?;
    let track = if snap.track_name.trim().is_empty() {
        "Unknown Track"
    } else {
        snap.track_name.trim()
    };
    let session = if snap.session_type.trim().is_empty() {
        "Session"
    } else {
        snap.session_type.trim()
    };

    let wk_path = active_weekend_file_path(&mem_dir, track);
    ensure_markdown_with_frontmatter(
        &wk_path,
        persona_id,
        "weekend",
        Some(track),
        &format!("Race Weekend Log — {track}"),
    )?;

    let now_display = Utc::now().format("%Y-%m-%d %H:%M UTC");
    let seed = format!(
        "session:{persona_id}:{track}:{session}:{}:{:?}",
        snap.completed_laps, snap.fastest_valid_lap_ms
    );
    let entry_id = make_entry_id(&seed);

    let best_lap = match snap.fastest_valid_lap_ms {
        Some(ms) => {
            let mut s = format_lap_time_ms(ms);
            if let (Some(s1), Some(s2), Some(s3)) =
                (snap.fastest_s1_ms, snap.fastest_s2_ms, snap.fastest_s3_ms)
                && s1 > 0
                && s2 > 0
                && s3 > 0
            {
                s.push_str(&format!(
                    " (S1 {} / S2 {} / S3 {})",
                    format_lap_time_ms(s1),
                    format_lap_time_ms(s2),
                    format_lap_time_ms(s3)
                ));
            }
            s
        }
        None => "N/A".to_string(),
    };

    let pos_str = match (snap.final_position, snap.total_cars) {
        (Some(p), Some(t)) if p > 0 && t > 0 => format!("P{p}/{t}"),
        (Some(p), _) if p > 0 => format!("P{p}"),
        _ => "N/A".to_string(),
    };

    let tyres_str = if snap.compound_stats.is_empty() {
        "N/A".to_string()
    } else {
        snap.compound_stats
            .iter()
            .map(|c| {
                let mut details = Vec::new();
                if let Some(w) = c.avg_wear_pct_per_lap {
                    details.push(format!("wear {w:.1}%/L"));
                }
                if let Some(t) = c.avg_core_temp_c {
                    details.push(format!("core {t:.0}°C"));
                }
                if let Some(p) = c.avg_hot_psi {
                    details.push(format!("hot {p:.1} PSI"));
                }
                if details.is_empty() {
                    format!("{} {}L", c.compound, c.laps)
                } else {
                    format!("{} {}L ({})", c.compound, c.laps, details.join(", "))
                }
            })
            .collect::<Vec<_>>()
            .join(" · ")
    };

    let fuel_str = snap
        .avg_fuel_kg_per_lap
        .map(|f| format!("{f:.2} kg/L"))
        .unwrap_or_else(|| "N/A".to_string());
    let ers_str = snap
        .avg_ers_net_mj_per_lap
        .map(|e| format!("{e:+.2} MJ/L"))
        .unwrap_or_else(|| "N/A".to_string());

    let mut block = format!(
        "## [{entry_id}] {now_display} | {session} | [session_summary]\n\
         - **Track / Weather**: {track} · {} (Track {}°C)\n\
         - **Result / Laps**: {pos_str} · {} completed laps · Best valid: {best_lap}\n\
         - **Tyres**: {tyres_str}\n\
         - **Fuel / ERS / Pits**: Fuel {fuel_str} · ERS net {ers_str} · Pit stops: {} · SC/VSC/RF: {}/{}/{}",
        snap.weather,
        snap.track_temp_c,
        snap.completed_laps,
        snap.pit_stops,
        snap.sc_periods,
        snap.vsc_periods,
        snap.red_flag_periods
    );
    if let Some(ref archive) = snap.raw_archive_hint
        && !archive.trim().is_empty()
    {
        block.push_str(&format!("\n- **Raw Archive**: `{}`", archive.trim()));
    }

    append_markdown_block(&wk_path, &block)?;

    // Also record a concise 1-entry telemetry baseline in `memory/tracks/<track>.md`.
    let track_slug = sanitize_track_slug(track);
    let track_path = tracks_dir(&mem_dir).join(format!("{track_slug}.md"));
    ensure_markdown_with_frontmatter(
        &track_path,
        persona_id,
        "track",
        Some(track),
        &format!("Track Knowledge — {track}"),
    )?;
    let baseline_id = make_entry_id(&format!("track_baseline:{seed}"));
    let baseline_block = format!(
        "## [{baseline_id}] {now_display} | {session} | [baseline]\n\
         - **Summary**: {pos_str}, {}L, Best {best_lap}, Weather {} ({}°C)\n\
         - **Tyres & Fuel**: {tyres_str} | Fuel {fuel_str} | ERS {ers_str}",
        snap.completed_laps, snap.weather, snap.track_temp_c
    );
    append_markdown_block(&track_path, &baseline_block)?;

    Ok(entry_id)
}

/// Append a completed radio Q&A, auto-strategy briefing, or live MFD action into the weekend log.
pub fn append_radio_exchange(
    export_root: &Path,
    persona_id: &str,
    entry: &RadioMemoryEntry,
    is_en: bool,
) -> Result<String, String> {
    let mem_dir = ensure_persona_memory_space(export_root, persona_id, is_en)?;
    let track = if entry.track_name.trim().is_empty() {
        "Unknown Track"
    } else {
        entry.track_name.trim()
    };
    let wk_path = active_weekend_file_path(&mem_dir, track);
    ensure_markdown_with_frontmatter(
        &wk_path,
        persona_id,
        "weekend",
        Some(track),
        &format!("Race Weekend Log — {track}"),
    )?;

    let now_display = Utc::now().format("%Y-%m-%d %H:%M UTC");
    let session = if entry.session_type.trim().is_empty() {
        "Session"
    } else {
        entry.session_type.trim()
    };
    let tag = if entry.tag.trim().is_empty() {
        "radio"
    } else {
        entry.tag.trim()
    };
    let lap_label = if entry.lap_num > 0 {
        format!("{session} L{}", entry.lap_num)
    } else {
        session.to_string()
    };

    let driver_clean = collapse_single_line(&entry.driver_prompt, 240);
    let eng_clean = collapse_single_line(&entry.engineer_reply, 360);
    let entry_id = make_entry_id(&format!("{persona_id}:{track}:{driver_clean}:{eng_clean}"));

    let mut block = format!("## [{entry_id}] {now_display} | {lap_label} | [{tag}]");
    if !driver_clean.is_empty() {
        block.push_str(&format!("\n- **Driver**: {driver_clean}"));
    }
    if !eng_clean.is_empty() {
        block.push_str(&format!("\n- **Engineer**: {eng_clean}"));
    }
    if let Some(ref acts) = entry.actions_summary {
        let acts_clean = collapse_single_line(acts, 200);
        if !acts_clean.is_empty() {
            block.push_str(&format!("\n- **Actions**: {acts_clean}"));
        }
    }

    append_markdown_block(&wk_path, &block)?;
    Ok(entry_id)
}

/// Write a durable note to `driver_profile`, `track`, or `weekend` with FNV-1a content deduplication.
pub fn append_durable_note(
    export_root: &Path,
    persona_id: &str,
    target: &str,
    track_opt: Option<&str>,
    note_text: &str,
    tags: &[String],
    is_en: bool,
) -> Result<NoteWriteResult, String> {
    let text_clean: String = note_text.trim().chars().take(MAX_NOTE_CHARS).collect();
    if text_clean.is_empty() {
        return Err("note_text must not be empty.".to_string());
    }
    let mem_dir = ensure_persona_memory_space(export_root, persona_id, is_en)?;

    let normalized_target = target.trim().to_ascii_lowercase();
    let (file_path, file_ref, scope_name, track_label) = match normalized_target.as_str() {
        "driver" | "driver_profile" | "profile" => (
            driver_profile_path(&mem_dir),
            "driver_profile".to_string(),
            "driver_profile",
            None,
        ),
        "weekend" => {
            let track = track_opt
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Unknown Track");
            let p = active_weekend_file_path(&mem_dir, track);
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("weekend")
                .to_string();
            ensure_markdown_with_frontmatter(
                &p,
                persona_id,
                "weekend",
                Some(track),
                &format!("Race Weekend Log — {track}"),
            )?;
            (p, format!("weekend:{stem}"), "weekend", Some(track.to_string()))
        }
        _ => {
            let track = track_opt
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("General");
            let slug = sanitize_track_slug(track);
            let p = tracks_dir(&mem_dir).join(format!("{slug}.md"));
            ensure_markdown_with_frontmatter(
                &p,
                persona_id,
                "track",
                Some(track),
                &format!("Track Knowledge — {track}"),
            )?;
            (p, format!("track:{slug}"), "track", Some(track.to_string()))
        }
    };

    // Content-hash deduplication: normalize whitespace & case.
    let norm_for_hash: String = text_clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let hash_hex = format!("{:016x}", fnv1a64(norm_for_hash.as_bytes()));
    let existing = fs::read_to_string(&file_path).unwrap_or_default();
    if existing.contains(&format!("hash:{hash_hex}"))
        || (!norm_for_hash.is_empty() && existing.to_lowercase().contains(&norm_for_hash))
    {
        return Ok(NoteWriteResult {
            saved: false,
            duplicate: true,
            entry_id: String::new(),
            file_ref,
            path: file_path.display().to_string(),
        });
    }

    let now_display = Utc::now().format("%Y-%m-%d %H:%M UTC");
    let entry_id = make_entry_id(&format!("note:{persona_id}:{scope_name}:{hash_hex}"));
    let clean_tags: Vec<String> = tags
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .take(6)
        .collect();
    let tags_suffix = if clean_tags.is_empty() {
        "[note]".to_string()
    } else {
        format!("[note, {}]", clean_tags.join(", "))
    };
    let track_ctx = track_label
        .as_deref()
        .map(|t| format!(" | {t}"))
        .unwrap_or_default();
    let block = format!(
        "## [{entry_id}] {now_display}{track_ctx} | {tags_suffix}\n\
         <!-- hash:{hash_hex} -->\n\
         {text_clean}"
    );
    append_markdown_block(&file_path, &block)?;

    Ok(NoteWriteResult {
        saved: true,
        duplicate: false,
        entry_id,
        file_ref,
        path: file_path.display().to_string(),
    })
}

fn collapse_single_line(text: &str, max_chars: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let mut s: String = compact.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

/// A parsed searchable section inside a persona's Markdown memory directory.
#[derive(Debug, Clone)]
struct MemorySection {
    entry_id: String,
    file_ref: String,
    scope: String,
    track: String,
    heading: String,
    timestamp: String,
    body: String,
    order_rank: usize,
}

fn strip_frontmatter(raw: &str) -> (HashMap<String, String>, &str) {
    let mut meta = HashMap::new();
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed.strip_prefix("---\n").or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some(end_idx) = rest.find("\n---")
    {
        let fm = &rest[..end_idx];
        for line in fm.lines() {
            if let Some((k, v)) = line.split_once(':') {
                meta.insert(
                    k.trim().to_ascii_lowercase(),
                    v.trim().trim_matches('"').trim_matches('\'').to_string(),
                );
            }
        }
        let after = &rest[end_idx + 4..];
        let body = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
        return (meta, body);
    }
    (meta, trimmed)
}

fn parse_markdown_sections(
    path: &Path,
    file_ref: &str,
    scope: &str,
    default_track: &str,
    base_order: &mut usize,
) -> Vec<MemorySection> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let (fm, body) = strip_frontmatter(&raw);
    let track = fm
        .get("track")
        .cloned()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| default_track.to_string());

    let mut sections = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();
    let mut preamble_lines: Vec<&str> = Vec::new();
    let mut synthetic_idx = 1usize;

    let flush_section = |heading: String,
                         lines: &[&str],
                         out: &mut Vec<MemorySection>,
                         syn_idx: &mut usize,
                         order: &mut usize| {
        let content = lines
            .iter()
            .copied()
            .filter(|l| {
                let t = l.trim();
                !(t.starts_with("<!--") && t.ends_with("-->"))
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if content.is_empty() && heading.is_empty() {
            return;
        }
        let (entry_id, timestamp) = if let Some(rest) = heading.strip_prefix('[')
            && let Some((id_part, after)) = rest.split_once(']')
        {
            let ts = after
                .trim()
                .split('|')
                .next()
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            (id_part.trim().to_string(), ts)
        } else {
            let id = format!("{file_ref}#s{}", *syn_idx);
            *syn_idx += 1;
            (id, String::new())
        };
        *order += 1;
        out.push(MemorySection {
            entry_id,
            file_ref: file_ref.to_string(),
            scope: scope.to_string(),
            track: track.clone(),
            heading,
            timestamp,
            body: content,
            order_rank: *order,
        });
    };

    for line in body.lines() {
        let t = line.trim();
        if let Some(h2) = t.strip_prefix("## ") {
            if let Some(prev_h) = current_heading.take() {
                flush_section(
                    prev_h,
                    &current_lines,
                    &mut sections,
                    &mut synthetic_idx,
                    base_order,
                );
                current_lines.clear();
            }
            current_heading = Some(h2.trim().to_string());
        } else if current_heading.is_some() {
            current_lines.push(line);
        } else if !t.starts_with("# ")
            && !(t.starts_with("<!--") && t.ends_with("-->"))
            && !t.is_empty()
        {
            preamble_lines.push(line);
        }
    }

    if let Some(prev_h) = current_heading.take() {
        flush_section(
            prev_h,
            &current_lines,
            &mut sections,
            &mut synthetic_idx,
            base_order,
        );
    }

    // Index hand-edited Markdown prose above the first `## ` heading so manual user edits are searchable too!
    if !preamble_lines.is_empty() {
        flush_section(
            "Manual Notes".to_string(),
            &preamble_lines,
            &mut sections,
            &mut synthetic_idx,
            base_order,
        );
    }

    sections
}

fn load_all_memory_sections(memory_dir: &Path) -> Vec<MemorySection> {
    let mut out = Vec::new();
    let mut order = 0usize;

    let profile = driver_profile_path(memory_dir);
    if profile.exists() {
        out.extend(parse_markdown_sections(
            &profile,
            "driver_profile",
            "driver_profile",
            "",
            &mut order,
        ));
    }

    let t_dir = tracks_dir(memory_dir);
    if let Ok(entries) = fs::read_dir(&t_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        for f in files {
            let slug = f
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("track")
                .to_string();
            out.extend(parse_markdown_sections(
                &f,
                &format!("track:{slug}"),
                "track",
                &slug,
                &mut order,
            ));
        }
    }

    let w_dir = weekends_dir(memory_dir);
    if let Ok(entries) = fs::read_dir(&w_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        for f in files {
            let stem = f
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("weekend")
                .to_string();
            let track_guess = stem
                .split_once('_')
                .map(|(_, t)| t)
                .unwrap_or(&stem)
                .to_string();
            out.extend(parse_markdown_sections(
                &f,
                &format!("weekend:{stem}"),
                "weekend",
                &track_guess,
                &mut order,
            ));
        }
    }

    out
}

/// Collect lightweight file and entry counts for a persona's memory directory.
pub fn collect_memory_stats(memory_dir: &Path) -> PersonaMemoryStats {
    if !memory_dir.exists() {
        return PersonaMemoryStats::default();
    }
    let sections = load_all_memory_sections(memory_dir);
    let mut stats = PersonaMemoryStats::default();
    let mut track_files = BTreeSet::new();
    let mut weekend_files = BTreeSet::new();
    for s in &sections {
        match s.scope.as_str() {
            "driver_profile" => stats.driver_notes += 1,
            "track" => {
                stats.track_entries += 1;
                track_files.insert(s.file_ref.clone());
            }
            "weekend" => {
                stats.weekend_entries += 1;
                weekend_files.insert(s.file_ref.clone());
            }
            _ => {}
        }
    }
    stats.track_files = track_files.len();
    stats.weekend_files = weekend_files.len();
    stats.total_entries = sections.len();
    stats
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

/// Bilingual tokenizer: lowercase ASCII/Latin word tokens + CJK unigrams & overlapping bigrams.
fn tokenize_bilingual(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            out.push(std::mem::take(buf));
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        for &c in run.iter() {
            out.push(c.to_string());
        }
        for pair in run.windows(2) {
            let mut bi = String::with_capacity(6);
            bi.push(pair[0]);
            bi.push(pair[1]);
            out.push(bi);
        }
        run.clear();
    };

    for ch in text.chars() {
        if is_cjk(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            for lc in ch.to_lowercase() {
                ascii_buf.push(lc);
            }
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
}

/// Build the ultra-compact hot memory context injected into prompts (~250-350 chars):
/// recent 3-5 radio exchanges from the active session + 1-line index of searchable memory.
pub fn build_hot_memory_context(
    export_root: &Path,
    persona_id: &str,
    persona_display_name: &str,
    current_track: Option<&str>,
    recent_turns: &[HotRadioTurn],
    is_en: bool,
) -> String {
    let mem_dir = persona_memory_dir(export_root, persona_id);
    let sections = load_all_memory_sections(&mem_dir);

    let active_track_slug = current_track
        .filter(|t| !t.trim().is_empty())
        .map(sanitize_track_slug);
    let mut driver_count = 0usize;
    let mut track_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut current_weekend_entries = 0usize;
    let mut total_weekend_entries = 0usize;

    for s in &sections {
        match s.scope.as_str() {
            "driver_profile" => driver_count += 1,
            "track" => {
                let slug = s
                    .file_ref
                    .strip_prefix("track:")
                    .unwrap_or(&s.track)
                    .to_string();
                *track_counts.entry(slug).or_insert(0) += 1;
            }
            "weekend" => {
                total_weekend_entries += 1;
                if let Some(ref cur) = active_track_slug
                    && sanitize_track_slug(&s.track) == *cur
                {
                    current_weekend_entries += 1;
                }
            }
            _ => {}
        }
    }

    let current_track_notes = active_track_slug
        .as_ref()
        .and_then(|s| track_counts.get(s).copied())
        .unwrap_or(0);
    let other_tracks: Vec<String> = track_counts
        .keys()
        .filter(|k| active_track_slug.as_ref() != Some(*k))
        .take(6)
        .cloned()
        .collect();

    let mut lines = Vec::new();
    let track_label = current_track
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("none");
    let other_str = if other_tracks.is_empty() {
        "none".to_string()
    } else {
        other_tracks.join(", ")
    };

    if is_en {
        lines.push(format!(
            "Memory Index [persona={persona_display_name} ({persona_id})]: driver_profile={driver_count}, track({track_label})={current_track_notes}, weekend({track_label})={current_weekend_entries}/{total_weekend_entries}, other_tracks=[{other_str}]. Use tool `race_memory` (index/search/read/note) ONLY when past sessions, setups, preferences, or prior agreements are needed."
        ));
    } else {
        lines.push(format!(
            "记忆索引 [角色={persona_display_name} ({persona_id})]: 车手档案={driver_count}条, 当前赛道({track_label})档案={current_track_notes}条, 本周末日志={current_weekend_entries}/{total_weekend_entries}条, 其他赛道=[{other_str}]。仅在需要回溯前序节次数据、历史调校/胎耗或之前约定时，按需调用 `race_memory` 工具（index/search/read/note）。"
        ));
    }

    if !recent_turns.is_empty() {
        let header = if is_en {
            "Recent Radio (current session):"
        } else {
            "本场近期电台："
        };
        lines.push(header.to_string());
        for t in recent_turns.iter().rev().take(4).rev() {
            let lap_tag = if t.lap_num > 0 {
                format!("L{}", t.lap_num)
            } else {
                t.source.clone()
            };
            let q = collapse_single_line(&t.driver, 60);
            let a = collapse_single_line(&t.engineer, 90);
            lines.push(format!("- [{lap_tag}] D: {q} -> E: {a}"));
        }
    }

    lines.join("\n")
}

/// Shared JSON Schema definition for the unified `race_memory` tool (used by both MCP & OpenAI Function Calling).
pub fn race_memory_tool_schema() -> Value {
    json!({
        "name": "race_memory",
        "description": "On-demand access to the active engineer persona's isolated local Markdown race memory (driver preferences, track baselines/notes, and race weekend session summaries & radio logs). Follow progressive disclosure: use `index` or `search` first to get concise hits with entry_id/file refs, then `read` only the specific item you need. Use `note` to save durable driver preferences or track insights (auto-deduplicated).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["index", "search", "read", "note"],
                    "description": "Operation: `index` (directory & counts), `search` (BM25 keyword search in EN/ZH), `read` (expand one entry_id or file_ref), or `note` (save a durable note)."
                },
                "query": {
                    "type": "string",
                    "description": "Search keywords (English or Chinese) when action='search'."
                },
                "scope": {
                    "type": "string",
                    "enum": ["all", "driver_profile", "track", "weekend"],
                    "description": "Optional scope filter for action='search' (default: 'all')."
                },
                "track": {
                    "type": "string",
                    "description": "Optional track name filter for `search` or target track for `note` (defaults to current session track)."
                },
                "entry_id": {
                    "type": "string",
                    "description": "Entry ID (e.g. `mem-...`) or file ref (`driver_profile`, `track:<slug>`, `weekend:<stem>`) to expand when action='read'."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 15,
                    "description": "Maximum search results to return (default 6, max 15)."
                },
                "note_target": {
                    "type": "string",
                    "enum": ["driver_profile", "track", "weekend"],
                    "description": "Where to save the note when action='note' (default: 'track')."
                },
                "note_text": {
                    "type": "string",
                    "description": "Concise durable note to persist when action='note' (max 1000 chars)."
                },
                "note_tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional tags such as ['tyre_wear', 'setup', 'preference']."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

/// Convert `race_memory_tool_schema()` into an OpenAI-compatible `tools` array entry.
pub fn race_memory_openai_tool() -> Value {
    let schema = race_memory_tool_schema();
    json!({
        "type": "function",
        "function": {
            "name": schema["name"],
            "description": schema["description"],
            "parameters": schema["inputSchema"]
        }
    })
}

/// Execute `race_memory` (`index` | `search` | `read` | `note`) scoped to the active persona.
pub fn execute_race_memory_tool(
    export_root: &Path,
    persona_id: &str,
    current_track: Option<&str>,
    args: &Value,
    is_en: bool,
) -> Result<Value, String> {
    let safe_id = if is_valid_persona_id(persona_id) {
        persona_id
    } else {
        DEFAULT_PERSONA_ID
    };
    let mem_dir = persona_memory_dir(export_root, safe_id);
    let action = args["action"]
        .as_str()
        .unwrap_or("index")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "index" => {
            let sections = load_all_memory_sections(&mem_dir);
            let mut track_index: BTreeMap<String, usize> = BTreeMap::new();
            let mut weekend_index: BTreeMap<String, usize> = BTreeMap::new();
            let mut driver_entries = Vec::new();
            let mut recent_entries = Vec::new();

            for s in &sections {
                match s.scope.as_str() {
                    "driver_profile" => {
                        driver_entries.push(json!({
                            "entry_id": s.entry_id,
                            "heading": s.heading,
                            "preview": collapse_single_line(&s.body, 90)
                        }));
                    }
                    "track" => {
                        *track_index.entry(s.file_ref.clone()).or_insert(0) += 1;
                    }
                    "weekend" => {
                        *weekend_index.entry(s.file_ref.clone()).or_insert(0) += 1;
                    }
                    _ => {}
                }
            }
            for s in sections.iter().rev().take(8) {
                recent_entries.push(json!({
                    "entry_id": s.entry_id,
                    "file_ref": s.file_ref,
                    "scope": s.scope,
                    "track": s.track,
                    "heading": s.heading,
                    "preview": collapse_single_line(&s.body, 100)
                }));
            }

            Ok(json!({
                "persona_id": safe_id,
                "current_track": current_track,
                "memory_dir": mem_dir.display().to_string(),
                "total_entries": sections.len(),
                "driver_profile_entries": driver_entries,
                "tracks": track_index,
                "weekends": weekend_index,
                "recent_entries": recent_entries
            }))
        }
        "search" => {
            let query = args["query"].as_str().unwrap_or_default().trim();
            let scope_filter = args["scope"]
                .as_str()
                .unwrap_or("all")
                .trim()
                .to_ascii_lowercase();
            let track_filter = args["track"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(sanitize_track_slug);
            let limit = args["limit"]
                .as_u64()
                .map(|v| (v as usize).clamp(1, 15))
                .unwrap_or(6);

            let sections = load_all_memory_sections(&mem_dir);
            let filtered: Vec<&MemorySection> = sections
                .iter()
                .filter(|s| {
                    if scope_filter != "all" && s.scope != scope_filter {
                        return false;
                    }
                    if let Some(ref tf) = track_filter {
                        let s_track = sanitize_track_slug(&s.track);
                        let s_ref = s.file_ref.to_ascii_lowercase();
                        if s_track != *tf && !s_ref.contains(tf) {
                            return false;
                        }
                    }
                    true
                })
                .collect();

            if filtered.is_empty() {
                return Ok(json!({
                    "persona_id": safe_id,
                    "query": query,
                    "hits": [],
                    "message": "No matching memory entries found for this persona."
                }));
            }

            let cur_track_slug = current_track
                .filter(|t| !t.trim().is_empty())
                .map(sanitize_track_slug);

            let mut scored: Vec<(f64, &MemorySection)> = if query.is_empty() {
                // No query keywords: return most recent entries within the filtered scope/track.
                filtered
                    .iter()
                    .map(|&s| {
                        let track_bonus = if cur_track_slug
                            .as_ref()
                            .is_some_and(|ct| sanitize_track_slug(&s.track) == *ct)
                        {
                            0.5
                        } else {
                            0.0
                        };
                        (s.order_rank as f64 + track_bonus, s)
                    })
                    .collect()
            } else {
                let q_tokens = tokenize_bilingual(query);
                let doc_tokens: Vec<Vec<String>> = filtered
                    .iter()
                    .map(|s| {
                        let combined = format!("{} {} {} {}", s.track, s.scope, s.heading, s.body);
                        tokenize_bilingual(&combined)
                    })
                    .collect();

                let n_docs = doc_tokens.len() as f64;
                let avg_dl = (doc_tokens.iter().map(Vec::len).sum::<usize>() as f64 / n_docs)
                    .max(1.0);
                let mut df: HashMap<&str, usize> = HashMap::new();
                for toks in &doc_tokens {
                    let unique: BTreeSet<&str> = toks.iter().map(String::as_str).collect();
                    for tok in unique {
                        *df.entry(tok).or_insert(0) += 1;
                    }
                }

                let k1 = 1.2_f64;
                let b = 0.75_f64;
                let max_order = filtered.iter().map(|s| s.order_rank).max().unwrap_or(1) as f64;

                filtered
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, &sec)| {
                        let toks = &doc_tokens[idx];
                        let dl = toks.len() as f64;
                        let mut tf_map: HashMap<&str, usize> = HashMap::new();
                        for tok in toks {
                            *tf_map.entry(tok.as_str()).or_insert(0) += 1;
                        }
                        let mut score = 0.0_f64;
                        for qt in &q_tokens {
                            if let Some(&tf_raw) = tf_map.get(qt.as_str()) {
                                let tf = tf_raw as f64;
                                let df_t = df.get(qt.as_str()).copied().unwrap_or(1) as f64;
                                let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln();
                                let weight = if qt.chars().count() >= 2 { 1.4 } else { 0.8 };
                                score += weight
                                    * idf
                                    * ((tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avg_dl)));
                            }
                        }
                        if score <= 0.0 {
                            return None;
                        }
                        if cur_track_slug
                            .as_ref()
                            .is_some_and(|ct| sanitize_track_slug(&sec.track) == *ct)
                        {
                            score += 0.35;
                        }
                        // Slight recency tie-breaker.
                        score += 0.15 * (sec.order_rank as f64 / max_order);
                        Some((score, sec))
                    })
                    .collect()
            };

            scored.sort_by(|a, b| b.0.total_cmp(&a.0));
            scored.truncate(limit);

            let hits: Vec<Value> = scored
                .into_iter()
                .map(|(score, s)| {
                    json!({
                        "entry_id": s.entry_id,
                        "file_ref": s.file_ref,
                        "scope": s.scope,
                        "track": s.track,
                        "timestamp": s.timestamp,
                        "heading": s.heading,
                        "score": (score * 100.0).round() / 100.0,
                        "snippet": collapse_single_line(&s.body, 220)
                    })
                })
                .collect();

            Ok(json!({
                "persona_id": safe_id,
                "query": query,
                "scope": scope_filter,
                "hits_count": hits.len(),
                "hits": hits
            }))
        }
        "read" => {
            let target_ref = args["entry_id"].as_str().unwrap_or_default().trim();
            if target_ref.is_empty() {
                return Err(
                    "entry_id is required when action='read' (pass an entry_id or file_ref from index/search)."
                        .to_string(),
                );
            }
            let sections = load_all_memory_sections(&mem_dir);
            if let Some(sec) = sections.iter().find(|s| s.entry_id == target_ref) {
                let text: String = sec.body.chars().take(MAX_READ_CHARS).collect();
                return Ok(json!({
                    "persona_id": safe_id,
                    "entry_id": sec.entry_id,
                    "file_ref": sec.file_ref,
                    "scope": sec.scope,
                    "track": sec.track,
                    "heading": sec.heading,
                    "content": text
                }));
            }

            // Otherwise try reading a whole file by file_ref (`driver_profile`, `track:<slug>`, `weekend:<stem>`).
            let file_path = if target_ref == "driver_profile" {
                Some(driver_profile_path(&mem_dir))
            } else if let Some(slug) = target_ref.strip_prefix("track:") {
                let safe_slug = sanitize_track_slug(slug);
                Some(tracks_dir(&mem_dir).join(format!("{safe_slug}.md")))
            } else if let Some(stem) = target_ref.strip_prefix("weekend:") {
                if stem.contains("..") || stem.contains('/') || stem.contains('\\') {
                    return Err("Invalid weekend file reference.".to_string());
                }
                Some(weekends_dir(&mem_dir).join(format!("{stem}.md")))
            } else {
                None
            };

            if let Some(p) = file_path
                && p.exists()
                && let Ok(raw) = fs::read_to_string(&p)
            {
                let total_chars = raw.chars().count();
                let content: String = raw.chars().take(MAX_READ_CHARS).collect();
                return Ok(json!({
                    "persona_id": safe_id,
                    "file_ref": target_ref,
                    "truncated": total_chars > MAX_READ_CHARS,
                    "total_chars": total_chars,
                    "content": content
                }));
            }

            Err(format!("Memory entry or file_ref `{target_ref}` not found."))
        }
        "note" => {
            let note_target = args["note_target"].as_str().unwrap_or("track");
            let note_text = args["note_text"].as_str().unwrap_or_default();
            let track_arg = args["track"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .or(current_track);
            let tags: Vec<String> = args["note_tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let res = append_durable_note(
                export_root,
                safe_id,
                note_target,
                track_arg,
                note_text,
                &tags,
                is_en,
            )?;
            Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({ "saved": true })))
        }
        other => Err(format!(
            "Unknown race_memory action `{other}`. Expected one of: index, search, read, note."
        )),
    }
}
