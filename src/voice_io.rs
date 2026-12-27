use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{AddonConfig, SttProvider, TtsProvider};

/// An installed Windows local TTS voice (either classic SAPI or Windows 10/11 OneCore).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTtsVoice {
    /// Persisted identifier (`Microsoft Huihui Desktop` for SAPI, or `onecore:<DisplayName>` for WinRT OneCore).
    pub id: String,
    /// Human-readable dropdown label (e.g. `Microsoft Kangkang (zh-CN · Male · OneCore)`).
    pub label: String,
    pub culture: String,
    pub gender: String,
    pub engine: String,
}

/// Parse tab-separated local voice discovery output (`engine\tid\tdisplay\tculture\tgender`).
pub fn parse_local_tts_voices_output(raw: &str) -> Vec<LocalTtsVoice> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() < 3 {
            continue;
        }
        let engine = cols[0].trim().to_ascii_lowercase();
        let id = cols[1].trim();
        let display = cols[2].trim();
        let culture = cols.get(3).map(|s| s.trim()).unwrap_or_default();
        let gender = cols.get(4).map(|s| s.trim()).unwrap_or_default();
        if id.is_empty() || display.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let engine_tag = if engine == "onecore" {
            "OneCore"
        } else {
            "SAPI"
        };
        let mut meta = Vec::new();
        if !culture.is_empty() {
            meta.push(culture);
        }
        if !gender.is_empty() && !gender.eq_ignore_ascii_case("NotSet") {
            meta.push(gender);
        }
        meta.push(engine_tag);
        let label = format!("{display} ({})", meta.join(" · "));
        out.push(LocalTtsVoice {
            id: id.to_string(),
            label,
            culture: culture.to_string(),
            gender: gender.to_string(),
            engine,
        });
    }
    out
}

/// Enumerate installed local Windows TTS voices (SAPI + Windows 10/11 OneCore).
/// Returns an empty list on non-Windows platforms.
#[cfg(windows)]
pub fn list_local_tts_voices() -> Result<Vec<LocalTtsVoice>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
try {
  Add-Type -AssemblyName System.Speech
  $s = New-Object System.Speech.Synthesis.SpeechSynthesizer
  foreach ($v in $s.GetInstalledVoices()) {
    if ($v.Enabled) {
      $i = $v.VoiceInfo
      Write-Output ("sapi`t{0}`t{1}`t{2}`t{3}" -f $i.Name, $i.Name, $i.Culture.Name, $i.Gender)
    }
  }
  $s.Dispose()
} catch {}
try {
  [Windows.Media.SpeechSynthesis.SpeechSynthesizer, Windows.Media.SpeechSynthesis, ContentType = WindowsRuntime] | Out-Null
  foreach ($v in [Windows.Media.SpeechSynthesis.SpeechSynthesizer]::AllVoices) {
    $id = "onecore:" + $v.DisplayName
    Write-Output ("onecore`t{0}`t{1}`t{2}`t{3}" -f $id, $v.DisplayName, $v.Language, $v.Gender)
  }
} catch {}
"#;

    let output = std::process::Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| format!("Failed to query Windows TTS voices: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("Windows voice enumeration exited with {}", output.status)
        } else {
            format!("Windows voice enumeration failed: {stderr}")
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_local_tts_voices_output(&stdout))
}

/// Enumerate installed local Windows TTS voices (no-op on non-Windows).
#[cfg(not(windows))]
pub fn list_local_tts_voices() -> Result<Vec<LocalTtsVoice>, String> {
    Ok(Vec::new())
}

/// Maximum UTF-8 bytes accepted by Swofty `vc::heard` (strictly under `SWOFTY_VOICE_TEXT_BYTES = 240`).
const MAX_VOICE_HEARD_BYTES: usize = 236;

/// Result of stopping a mic capture window and running STT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicTranscribeResult {
    pub heard_text: String,
    pub capture_summary: String,
}

/// Raw captured 16 kHz / 16-bit mono WAV clip plus local energy metrics for native multimodal audio mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicAudioClip {
    pub wav_bytes: Vec<u8>,
    pub duration_ms: u64,
    pub peak_abs: u16,
    pub rms: u16,
    pub is_speech_like: bool,
    pub capture_summary: String,
}

/// Standard RFC 4648 Base64 encoder (zero extra dependencies).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &c in chunks {
        let n = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Compute `(peak_abs, rms)` amplitude (0..=32767) over little-endian 16-bit signed PCM samples.
pub fn compute_pcm16_energy(pcm_bytes: &[u8]) -> (u16, u16) {
    let (chunks, _) = pcm_bytes.as_chunks::<2>();
    if chunks.is_empty() {
        return (0, 0);
    }
    let mut peak_abs: u16 = 0;
    let mut sum_sq: u128 = 0;
    for &c in chunks {
        let sample = i16::from_le_bytes(c);
        let mag = sample.unsigned_abs().min(32767);
        if mag > peak_abs {
            peak_abs = mag;
        }
        sum_sq += u128::from(mag) * u128::from(mag);
    }
    let mean_sq = (sum_sq / (chunks.len() as u128)) as f64;
    let rms = mean_sq.sqrt().round().clamp(0.0, 32767.0) as u16;
    (peak_abs, rms)
}

/// Local silence/accidental-tap filter before sending raw WAV audio to a multimodal LLM API.
pub fn is_audio_clip_speech_like(duration_ms: u64, peak_abs: u16, rms: u16) -> bool {
    duration_ms >= 200 && (peak_abs >= 350 || rms >= 120)
}

/// Build a standard 44-byte RIFF/WAVE header + 16-bit mono PCM payload.
pub fn build_pcm16_mono_wav(sample_rate: u32, pcm_bytes: &[u8]) -> Vec<u8> {
    let data_len = u32::try_from(pcm_bytes.len()).unwrap_or(u32::MAX - 36);
    let riff_len = 36u32.saturating_add(data_len);
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * u32::from(block_align);

    let mut out = Vec::with_capacity(44 + pcm_bytes.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm_bytes[..data_len as usize]);
    out
}

fn is_standalone_non_speech_marker(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    let wrapped = (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')'))
        || (t.starts_with('（') && t.ends_with('）'));
    if !wrapped {
        return false;
    }
    // Strip only standalone single-tag lines such as `[BLANK_AUDIO]`, `(music)`, `[静音]`.
    let inner = t
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .or_else(|| t.strip_prefix('(').and_then(|s| s.strip_suffix(')')))
        .or_else(|| t.strip_prefix('（').and_then(|s| s.strip_suffix('）')))
        .unwrap_or("");
    !inner.contains('[') && !inner.contains(']') && !inner.contains('(') && !inner.contains(')')
}

/// Clean STT transcript for Swofty `vc::heard`: drop whisper non-speech markers,
/// flatten whitespace/control characters, and clamp to a valid UTF-8 boundary `<= 236` bytes.
pub fn sanitize_stt_transcript(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_standalone_non_speech_marker(trimmed) {
            continue;
        }
        let cleaned: String = trimmed
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        for tok in cleaned.split_whitespace() {
            parts.push(tok.to_string());
        }
    }
    let joined = parts.join(" ");
    if joined.len() <= MAX_VOICE_HEARD_BYTES {
        return joined;
    }
    let mut end = MAX_VOICE_HEARD_BYTES;
    while end > 0 && !joined.is_char_boundary(end) {
        end -= 1;
    }
    joined[..end].trim_end().to_string()
}

/// Start capturing microphone audio when F1 25 opens its voice listening window.
pub fn start_mic_recording(cache_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("failed to create cache dir: {e}"))?;
    #[cfg(windows)]
    {
        win_audio::wavein_start_recording()
    }
    #[cfg(not(windows))]
    {
        let _ = cache_dir;
        Ok(())
    }
}

/// Stop capturing microphone audio and return the raw 16 kHz PCM WAV + energy metrics
/// (used by `SttProvider::NativeMultimodalAudio` to skip STT and send audio directly to the LLM).
pub fn stop_mic_capture_wav(cache_dir: &Path) -> Result<MicAudioClip, String> {
    let wav_path = cache_dir.join("voice_capture.wav");
    #[cfg(windows)]
    let _info = win_audio::wavein_stop_and_save(&wav_path)?;

    if !wav_path.exists() {
        return Err("No captured microphone WAV file found.".to_string());
    }
    let wav_bytes = std::fs::read(&wav_path)
        .map_err(|e| format!("failed to read {}: {e}", wav_path.display()))?;
    if wav_bytes.len() <= 44 {
        return Err("Captured WAV clip is empty (<= 44 bytes).".to_string());
    }
    let pcm = &wav_bytes[44..];
    let (peak_abs, rms) = compute_pcm16_energy(pcm);
    let duration_ms = ((pcm.len() as u64) * 1000) / 32_000;
    let is_speech_like = is_audio_clip_speech_like(duration_ms, peak_abs, rms);
    let secs = duration_ms as f64 / 1000.0;
    let peak_pct = ((u32::from(peak_abs) * 100) / 32767).min(100);
    let rms_pct = ((u32::from(rms) * 100) / 32767).min(100);
    let capture_summary = if !is_speech_like {
        format!(
            "{secs:.1}s · too quiet/short (peak {peak_pct}% · rms {rms_pct}%) · native_multimodal_audio"
        )
    } else {
        format!("{secs:.1}s · peak {peak_pct}% · rms {rms_pct}% · native_multimodal_audio")
    };
    Ok(MicAudioClip {
        wav_bytes,
        duration_ms,
        peak_abs,
        rms,
        is_speech_like,
        capture_summary,
    })
}

/// Stop capturing microphone audio and transcribe it according to `config.stt_provider`.
pub fn stop_mic_and_transcribe(config: &AddonConfig, cache_dir: &Path) -> Result<String, String> {
    stop_mic_and_transcribe_detailed(config, cache_dir).map(|res| res.heard_text)
}

/// Stop capturing microphone audio, transcribe it, and return diagnostic capture metadata.
pub fn stop_mic_and_transcribe_detailed(
    config: &AddonConfig,
    cache_dir: &Path,
) -> Result<MicTranscribeResult, String> {
    if config.stt_provider == SttProvider::NativeMultimodalAudio {
        let clip = stop_mic_capture_wav(cache_dir)?;
        return Ok(MicTranscribeResult {
            heard_text: if clip.is_speech_like {
                "[Audio captured for native multimodal API]".to_string()
            } else {
                String::new()
            },
            capture_summary: clip.capture_summary,
        });
    }

    let wav_path = cache_dir.join("voice_capture.wav");
    #[cfg(windows)]
    let capture_summary = {
        let info = win_audio::wavein_stop_and_save(&wav_path)?;
        let secs = info.duration_ms as f64 / 1000.0;
        let peak_pct = ((u32::from(info.peak_abs) * 100) / 32767).min(100);
        if info.peak_abs == 0 {
            format!(
                "{secs:.1}s · silent (peak 0% — check Windows mic privacy/default input) · {}",
                config.stt_provider.as_str()
            )
        } else {
            format!(
                "{secs:.1}s · peak {peak_pct}% · {}",
                config.stt_provider.as_str()
            )
        }
    };
    #[cfg(not(windows))]
    let capture_summary = {
        if !wav_path.exists() {
            return Ok(MicTranscribeResult {
                heard_text: String::new(),
                capture_summary: format!("no capture wav · {}", config.stt_provider.as_str()),
            });
        }
        format!("wav ready · {}", config.stt_provider.as_str())
    };

    if !wav_path.exists() {
        return Ok(MicTranscribeResult {
            heard_text: String::new(),
            capture_summary,
        });
    }

    let raw = match config.stt_provider {
        SttProvider::OpenaiCompatible => transcribe_openai_compatible(config, &wav_path),
        SttProvider::WhisperCli => transcribe_whisper_cli(config, &wav_path),
        SttProvider::WindowsNative => transcribe_windows_native(config, &wav_path),
        SttProvider::NativeMultimodalAudio => unreachable!(),
    }
    .map_err(|err| format!("{err} [mic: {capture_summary}]"))?;
    let heard_text = sanitize_stt_transcript(&raw);
    Ok(MicTranscribeResult {
        heard_text,
        capture_summary,
    })
}

/// Synthesize a 16-bit PCM WAV clip for `swofty::radio::post`.
pub fn synthesize_radio_wav(
    config: &AddonConfig,
    cache_dir: &Path,
    text: &str,
) -> Result<Option<Vec<u8>>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("failed to create cache dir: {e}"))?;

    match config.tts_provider {
        TtsProvider::TextOnly => Ok(None),
        TtsProvider::OpenaiCompatible => synthesize_openai_tts(config, text).map(Some),
        TtsProvider::WindowsSapi => synthesize_windows_sapi(
            cache_dir,
            text,
            &config.engineer_language,
            config.tts_rate,
            &config.tts_local_voice,
        ),
    }
}

fn transcribe_openai_compatible(config: &AddonConfig, wav_path: &Path) -> Result<String, String> {
    if config.stt_base_url.is_empty() || config.stt_api_key.is_empty() {
        return Err("STT base URL or API key is empty.".to_string());
    }
    let wav_bytes = std::fs::read(wav_path)
        .map_err(|e| format!("failed to read captured wav {}: {e}", wav_path.display()))?;
    if wav_bytes.len() <= 44 {
        return Ok(String::new());
    }

    let boundary = "----F1AiEngineerAudioBoundary98765";
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);
    let model = if config.stt_model.is_empty() {
        "whisper-1"
    } else {
        &config.stt_model
    };
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    if !config.engineer_language.is_empty() {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{}\r\n",
                config.engineer_language
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"radio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let url = format!(
        "{}/audio/transcriptions",
        config.stt_base_url.trim_end_matches('/')
    );
    let resp = ureq::post(&url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {}", config.stt_api_key))
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .map_err(|e| format!("STT HTTP error: {e}"))?;

    let val: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("STT JSON parse error: {e}"))?;
    Ok(val["text"].as_str().unwrap_or_default().trim().to_string())
}

fn transcribe_whisper_cli(config: &AddonConfig, wav_path: &Path) -> Result<String, String> {
    if config.whisper_cli_cmd.is_empty() {
        return Err(
            "whisper_cli_cmd is not configured (expected `whisper-cli.exe|model.bin`).".to_string(),
        );
    }
    let (exe, model) = config.whisper_cli_cmd.split_once('|').ok_or_else(|| {
        "whisper_cli_cmd must be formatted as `<exe_path>|<model_path>`".to_string()
    })?;
    let mut cmd = std::process::Command::new(exe.trim());
    cmd.args([
        "-m",
        model.trim(),
        "-f",
        &wav_path.display().to_string(),
        "-l",
        &config.engineer_language,
        "--no-timestamps",
    ])
    .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW so whisper-cli.exe never flashes a console or steals focus from F1 25.
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run whisper CLI: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "whisper CLI failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(windows)]
fn transcribe_windows_native(config: &AddonConfig, wav_path: &Path) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let culture = if config.engineer_language == "en" {
        "en-US"
    } else {
        "zh-CN"
    };
    let wav_str = wav_path.display().to_string().replace('\'', "''");
    let script = format!(
        r#"
Add-Type -AssemblyName System.Speech
$ci = [System.Globalization.CultureInfo]::GetCultureInfo('{culture}')
try {{
  $rec = New-Object System.Speech.Recognition.SpeechRecognitionEngine($ci)
}} catch {{
  $rec = New-Object System.Speech.Recognition.SpeechRecognitionEngine
}}
$rec.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
$rec.SetInputToWaveFile('{wav_str}')
$res = $rec.Recognize()
if ($res -ne $null) {{ [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Write-Output $res.Text }}
$rec.Dispose()
"#
    );
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| format!("Windows STT failed to start: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Windows STT failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(not(windows))]
fn transcribe_windows_native(_config: &AddonConfig, _wav_path: &Path) -> Result<String, String> {
    Ok(String::new())
}

fn synthesize_openai_tts(config: &AddonConfig, text: &str) -> Result<Vec<u8>, String> {
    if config.tts_base_url.is_empty() || config.tts_api_key.is_empty() {
        return Err("TTS base URL or API key is empty.".to_string());
    }
    let url = format!("{}/audio/speech", config.tts_base_url.trim_end_matches('/'));
    let model = if config.tts_model.is_empty() {
        "tts-1"
    } else {
        &config.tts_model
    };
    let voice = if config.tts_voice.is_empty() {
        "alloy"
    } else {
        &config.tts_voice
    };
    let resp = ureq::post(&url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {}", config.tts_api_key))
        .send_json(serde_json::json!({
            "model": model,
            "voice": voice,
            "input": text,
            "response_format": "wav"
        }))
        .map_err(|e| format!("TTS HTTP error: {e}"))?;

    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut bytes)
        .map_err(|e| format!("TTS read error: {e}"))?;
    Ok(bytes)
}

#[cfg(windows)]
fn synthesize_windows_sapi(
    cache_dir: &Path,
    text: &str,
    language: &str,
    tts_rate: i8,
    local_voice: &str,
) -> Result<Option<Vec<u8>>, String> {
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    static TTS_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    let seq = TTS_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let out_wav = cache_dir.join(format!("tts_reply_{pid}_{seq}.wav"));
    let txt_file = cache_dir.join(format!("tts_input_{pid}_{seq}.txt"));
    std::fs::write(&txt_file, text.as_bytes())
        .map_err(|e| format!("failed to write tts input: {e}"))?;

    let rate = tts_rate.clamp(-10, 10);
    let voice_prefix = if language == "en" { "en-" } else { "zh-" };
    let wav_str = out_wav.display().to_string().replace('\'', "''");
    let txt_str = txt_file.display().to_string().replace('\'', "''");
    let trimmed_voice = local_voice.trim();

    // If the user picked a Windows 10/11 OneCore voice (`onecore:<DisplayName>`),
    // synthesize via WinRT SpeechSynthesizer and fall back to SAPI if unavailable.
    if let Some(onecore_name) = trimmed_voice.strip_prefix("onecore:") {
        let speaking_rate = (1.0 + f64::from(rate) * 0.12).clamp(0.5, 2.0);
        let escaped_name = onecore_name.trim().replace('\'', "''");
        let onecore_script = format!(
            r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{
  $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
}})[0]
function Await-WinRT($op, $resultType) {{
  $asTask = $asTaskGeneric.MakeGenericMethod($resultType)
  $netTask = $asTask.Invoke($null, @($op))
  $netTask.Wait(-1) | Out-Null
  $netTask.Result
}}
[Windows.Media.SpeechSynthesis.SpeechSynthesizer, Windows.Media.SpeechSynthesis, ContentType = WindowsRuntime] | Out-Null
$synth = New-Object Windows.Media.SpeechSynthesis.SpeechSynthesizer
$v = [Windows.Media.SpeechSynthesis.SpeechSynthesizer]::AllVoices | Where-Object {{ $_.DisplayName -eq '{escaped_name}' }} | Select-Object -First 1
if ($v -eq $null) {{
  $v = [Windows.Media.SpeechSynthesis.SpeechSynthesizer]::AllVoices | Where-Object {{ $_.DisplayName -like '*{escaped_name}*' }} | Select-Object -First 1
}}
if ($v -ne $null) {{ $synth.Voice = $v }}
try {{ $synth.Options.SpeakingRate = {speaking_rate:.2} }} catch {{}}
$text = [System.IO.File]::ReadAllText('{txt_str}', [System.Text.Encoding]::UTF8)
$stream = Await-WinRT ($synth.SynthesizeTextToStreamAsync($text)) ([Windows.Media.SpeechSynthesis.SpeechSynthesisStream])
$inStream = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($stream)
$outStream = [System.IO.File]::Create('{wav_str}')
try {{ $inStream.CopyTo($outStream) }} finally {{
  $outStream.Dispose()
  $inStream.Dispose()
  $stream.Dispose()
  $synth.Dispose()
}}
"#
        );
        if let Ok(output) = std::process::Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &onecore_script,
            ])
            .output()
            && output.status.success()
            && let Ok(bytes) = std::fs::read(&out_wav)
            && bytes.len() > 44
        {
            let _ = std::fs::remove_file(&txt_file);
            let _ = std::fs::remove_file(&out_wav);
            return Ok(Some(bytes));
        }
        let _ = std::fs::remove_file(&out_wav);
    }

    let escaped_sapi_voice = trimmed_voice
        .strip_prefix("onecore:")
        .unwrap_or(trimmed_voice)
        .replace('\'', "''");
    let script = format!(
        r#"
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
$voices = $s.GetInstalledVoices() | Where-Object {{ $_.Enabled }}
$match = $null
$wanted = '{escaped_sapi_voice}'
if ($wanted -ne '') {{
  $match = $voices | Where-Object {{ $_.VoiceInfo.Name -eq $wanted }} | Select-Object -First 1
  if ($match -eq $null) {{
    $match = $voices | Where-Object {{ $_.VoiceInfo.Name -like "*$wanted*" }} | Select-Object -First 1
  }}
}}
if ($match -eq $null) {{
  $match = $voices | Where-Object {{ $_.VoiceInfo.Culture.Name.StartsWith('{voice_prefix}', [System.StringComparison]::OrdinalIgnoreCase) }} | Select-Object -First 1
}}
if ($match -ne $null) {{ $s.SelectVoice($match.VoiceInfo.Name) }}
$fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(22050, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)
$s.SetOutputToWaveFile('{wav_str}', $fmt)
$s.Rate = {rate}
$text = [System.IO.File]::ReadAllText('{txt_str}', [System.Text.Encoding]::UTF8)
$s.Speak($text)
$s.Dispose()
"#
    );
    let output = std::process::Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| {
            let _ = std::fs::remove_file(&txt_file);
            let _ = std::fs::remove_file(&out_wav);
            format!("Windows SAPI TTS failed: {e}")
        })?;
    let bytes = if output.status.success() {
        std::fs::read(&out_wav).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&txt_file);
    let _ = std::fs::remove_file(&out_wav);
    Ok(bytes.filter(|b| b.len() > 44))
}

#[cfg(not(windows))]
fn synthesize_windows_sapi(
    _cache_dir: &Path,
    _text: &str,
    _language: &str,
    _tts_rate: i8,
    _local_voice: &str,
) -> Result<Option<Vec<u8>>, String> {
    Ok(None)
}

#[cfg(windows)]
mod win_audio {
    use std::path::{Path, PathBuf};
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;

    use super::build_pcm16_mono_wav;

    const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_NULL: u32 = 0;
    const WHDR_DONE: u32 = 0x0000_0001;
    const SAMPLE_RATE: u32 = 16_000;
    const BYTES_PER_SEC: usize = 32_000;
    const BUF_COUNT: usize = 4;
    const BUF_BYTES: usize = 3_200; // 100 ms @ 16 kHz, 16-bit mono
    const MAX_PCM_BYTES: usize = BYTES_PER_SEC * 60;

    #[repr(C, packed)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    const _: () = assert!(std::mem::size_of::<WaveFormatEx>() == 18);
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<WaveHdr>() == 48);

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveInGetNumDevs() -> u32;
        fn waveInOpen(
            phwi: *mut usize,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInPrepareHeader(hwi: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInUnprepareHeader(hwi: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInAddBuffer(hwi: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInStart(hwi: usize) -> u32;
        fn waveInStop(hwi: usize) -> u32;
        fn waveInReset(hwi: usize) -> u32;
        fn waveInClose(hwi: usize) -> u32;
    }

    pub struct MicCaptureInfo {
        pub duration_ms: u64,
        pub peak_abs: u16,
    }

    enum AudioCmd {
        Start {
            reply: mpsc::Sender<Result<(), String>>,
        },
        StopAndSave {
            path: PathBuf,
            reply: mpsc::Sender<Result<MicCaptureInfo, String>>,
        },
    }

    fn describe_mmresult(code: u32) -> &'static str {
        match code {
            2 => "MMSYSERR_BADDEVICEID (no matching mic device)",
            4 => "MMSYSERR_ALLOCATED (microphone busy in exclusive mode)",
            6 => "MMSYSERR_NODRIVER (no audio capture driver)",
            11 => "MMSYSERR_INVALPARAM",
            32 => "WAVERR_BADFORMAT (16kHz 16-bit mono unsupported)",
            _ => "WinMM error",
        }
    }

    struct CaptureSession {
        hwi: usize,
        buffers: Box<[[u8; BUF_BYTES]]>,
        headers: Box<[WaveHdr]>,
        prepared: [bool; BUF_COUNT],
        next_idx: usize,
        pcm: Vec<u8>,
    }

    impl CaptureSession {
        fn start() -> Result<Self, String> {
            let num_devs = unsafe { waveInGetNumDevs() };
            if num_devs == 0 {
                return Err(
                    "No Windows microphone input device detected (waveInGetNumDevs = 0)."
                        .to_string(),
                );
            }

            let wfx = WaveFormatEx {
                w_format_tag: WAVE_FORMAT_PCM,
                n_channels: 1,
                n_samples_per_sec: SAMPLE_RATE,
                n_avg_bytes_per_sec: BYTES_PER_SEC as u32,
                n_block_align: 2,
                w_bits_per_sample: 16,
                cb_size: 0,
            };

            let mut hwi: usize = 0;
            let rc = unsafe { waveInOpen(&mut hwi, WAVE_MAPPER, &wfx, 0, 0, CALLBACK_NULL) };
            if rc != 0 || hwi == 0 {
                return Err(format!(
                    "waveInOpen failed (code {rc}: {})",
                    describe_mmresult(rc)
                ));
            }

            let mut buffers: Box<[[u8; BUF_BYTES]]> =
                vec![[0u8; BUF_BYTES]; BUF_COUNT].into_boxed_slice();
            let headers: Box<[WaveHdr]> = buffers
                .iter_mut()
                .map(|buf| WaveHdr {
                    lp_data: buf.as_mut_ptr(),
                    dw_buffer_length: BUF_BYTES as u32,
                    dw_bytes_recorded: 0,
                    dw_user: 0,
                    dw_flags: 0,
                    dw_loops: 0,
                    lp_next: std::ptr::null_mut(),
                    reserved: 0,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice();

            let mut session = Self {
                hwi,
                buffers,
                headers,
                prepared: [false; BUF_COUNT],
                next_idx: 0,
                pcm: Vec::with_capacity(BYTES_PER_SEC * 4),
            };

            let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
            for i in 0..BUF_COUNT {
                let ptr: *mut WaveHdr = &mut session.headers[i];
                let prep_rc = unsafe { waveInPrepareHeader(session.hwi, ptr, hdr_size) };
                if prep_rc != 0 {
                    session.close_now();
                    return Err(format!("waveInPrepareHeader failed (code {prep_rc})"));
                }
                session.prepared[i] = true;
                let add_rc = unsafe { waveInAddBuffer(session.hwi, ptr, hdr_size) };
                if add_rc != 0 {
                    session.close_now();
                    return Err(format!("waveInAddBuffer failed (code {add_rc})"));
                }
            }

            let start_rc = unsafe { waveInStart(session.hwi) };
            if start_rc != 0 {
                session.close_now();
                return Err(format!(
                    "waveInStart failed (code {start_rc}: {})",
                    describe_mmresult(start_rc)
                ));
            }
            Ok(session)
        }

        fn drain_ready(&mut self) {
            let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
            for _ in 0..BUF_COUNT {
                let idx = self.next_idx;
                let hdr_ptr: *mut WaveHdr = &mut self.headers[idx];
                let flags = unsafe { std::ptr::read_volatile(&(*hdr_ptr).dw_flags) };
                if (flags & WHDR_DONE) == 0 {
                    break;
                }
                let recorded = (unsafe { std::ptr::read_volatile(&(*hdr_ptr).dw_bytes_recorded) }
                    as usize)
                    .min(BUF_BYTES);
                if recorded > 0 && self.pcm.len() < MAX_PCM_BYTES {
                    let take = recorded.min(MAX_PCM_BYTES - self.pcm.len());
                    self.pcm.extend_from_slice(&self.buffers[idx][..take]);
                }
                unsafe {
                    std::ptr::write_volatile(&mut (*hdr_ptr).dw_bytes_recorded, 0);
                }
                let rc = unsafe { waveInAddBuffer(self.hwi, hdr_ptr, hdr_size) };
                self.next_idx = (idx + 1) % BUF_COUNT;
                if rc != 0 {
                    break;
                }
            }
        }

        fn finish_and_save(mut self, path: &Path) -> Result<MicCaptureInfo, String> {
            self.drain_ready();
            unsafe {
                let _ = waveInStop(self.hwi);
                let _ = waveInReset(self.hwi);
            }
            // Collect any partially filled buffers returned by waveInReset in chronological ring order.
            for offset in 0..BUF_COUNT {
                let idx = (self.next_idx + offset) % BUF_COUNT;
                let hdr_ptr: *const WaveHdr = &self.headers[idx];
                let recorded = (unsafe { std::ptr::read_volatile(&(*hdr_ptr).dw_bytes_recorded) }
                    as usize)
                    .min(BUF_BYTES);
                if recorded > 0 && self.pcm.len() < MAX_PCM_BYTES {
                    let take = recorded.min(MAX_PCM_BYTES - self.pcm.len());
                    self.pcm.extend_from_slice(&self.buffers[idx][..take]);
                }
            }
            self.close_now();

            if self.pcm.is_empty() {
                return Err(
                    "No microphone audio captured (0 bytes) — check Windows microphone privacy or default input device."
                        .to_string(),
                );
            }

            let mut peak_abs: u16 = 0;
            let (chunks, _) = self.pcm.as_chunks::<2>();
            for &chunk in chunks {
                let sample = i16::from_le_bytes(chunk);
                let mag = sample.unsigned_abs().min(32767);
                if mag > peak_abs {
                    peak_abs = mag;
                }
            }
            let duration_ms = ((self.pcm.len() as u64) * 1000) / (BYTES_PER_SEC as u64);
            let wav_bytes = build_pcm16_mono_wav(SAMPLE_RATE, &self.pcm);
            std::fs::write(path, &wav_bytes)
                .map_err(|e| format!("failed to write {}: {e}", path.display()))?;

            Ok(MicCaptureInfo {
                duration_ms,
                peak_abs,
            })
        }

        fn close_now(&mut self) {
            if self.hwi == 0 {
                return;
            }
            let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                let _ = waveInReset(self.hwi);
                for i in 0..BUF_COUNT {
                    if self.prepared[i] {
                        let ptr: *mut WaveHdr = &mut self.headers[i];
                        let _ = waveInUnprepareHeader(self.hwi, ptr, hdr_size);
                        self.prepared[i] = false;
                    }
                }
                let _ = waveInClose(self.hwi);
            }
            self.hwi = 0;
        }
    }

    impl Drop for CaptureSession {
        fn drop(&mut self) {
            self.close_now();
        }
    }

    fn worker_tx() -> &'static mpsc::Sender<AudioCmd> {
        static TX: OnceLock<mpsc::Sender<AudioCmd>> = OnceLock::new();
        TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<AudioCmd>();
            let _ = std::thread::Builder::new()
                .name("f1-mic-capture".to_string())
                .spawn(move || audio_worker_loop(rx));
            tx
        })
    }

    fn audio_worker_loop(rx: mpsc::Receiver<AudioCmd>) {
        let mut active: Option<CaptureSession> = None;
        loop {
            let cmd = if let Some(sess) = active.as_mut() {
                sess.drain_ready();
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(c) => c,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                }
            };

            match cmd {
                AudioCmd::Start { reply } => {
                    // Close any stale session if a previous Stop notification was missed.
                    if let Some(mut prev) = active.take() {
                        prev.close_now();
                    }
                    match CaptureSession::start() {
                        Ok(sess) => {
                            active = Some(sess);
                            let _ = reply.send(Ok(()));
                        }
                        Err(err) => {
                            let _ = reply.send(Err(err));
                        }
                    }
                }
                AudioCmd::StopAndSave { path, reply } => {
                    let res = match active.take() {
                        Some(sess) => sess.finish_and_save(&path),
                        None => {
                            Err("Microphone capture was not active when Talk stopped.".to_string())
                        }
                    };
                    let _ = reply.send(res);
                }
            }
        }
        if let Some(mut prev) = active.take() {
            prev.close_now();
        }
    }

    pub fn wavein_start_recording() -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        worker_tx()
            .send(AudioCmd::Start { reply: reply_tx })
            .map_err(|_| "Mic capture worker thread is not running.".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Timed out starting Windows microphone capture.".to_string())?
    }

    pub fn wavein_stop_and_save(path: &Path) -> Result<MicCaptureInfo, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        worker_tx()
            .send(AudioCmd::StopAndSave {
                path: path.to_path_buf(),
                reply: reply_tx,
            })
            .map_err(|_| "Mic capture worker thread is not running.".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Timed out stopping Windows microphone capture.".to_string())?
    }
}
