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

/// Start capturing microphone audio when F1 25 opens its voice listening window.
pub fn start_mic_recording(cache_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("failed to create cache dir: {e}"))?;
    #[cfg(windows)]
    {
        win_audio::mci_start_recording()
    }
    #[cfg(not(windows))]
    {
        let _ = cache_dir;
        Ok(())
    }
}

/// Stop capturing microphone audio and transcribe it according to `config.stt_provider`.
pub fn stop_mic_and_transcribe(config: &AddonConfig, cache_dir: &Path) -> Result<String, String> {
    let wav_path = cache_dir.join("voice_capture.wav");
    #[cfg(windows)]
    {
        win_audio::mci_stop_and_save(&wav_path)?;
    }
    #[cfg(not(windows))]
    {
        if !wav_path.exists() {
            return Ok(String::new());
        }
    }

    if !wav_path.exists() {
        return Ok(String::new());
    }

    match config.stt_provider {
        SttProvider::OpenaiCompatible => transcribe_openai_compatible(config, &wav_path),
        SttProvider::WhisperCli => transcribe_whisper_cli(config, &wav_path),
        SttProvider::WindowsNative => transcribe_windows_native(config, &wav_path),
    }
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
    use std::path::Path;

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn mciSendStringW(
            lpszCommand: *const u16,
            lpszReturnString: *mut u16,
            cchReturn: u32,
            hwndCallback: usize,
        ) -> u32;
    }

    fn run_mci(cmd: &str) -> u32 {
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { mciSendStringW(wide.as_ptr(), std::ptr::null_mut(), 0, 0) }
    }

    pub fn mci_start_recording() -> Result<(), String> {
        let _ = run_mci("close f1ai_mic");
        let rc = run_mci("open new type waveaudio alias f1ai_mic");
        if rc != 0 {
            return Err(format!("winmm MCI open failed (code {rc})"));
        }
        let _ =
            run_mci("set f1ai_mic time format ms bitspersample 16 channels 1 samplespersec 16000");
        let rc2 = run_mci("record f1ai_mic");
        if rc2 != 0 {
            let _ = run_mci("close f1ai_mic");
            return Err(format!("winmm MCI record failed (code {rc2})"));
        }
        Ok(())
    }

    pub fn mci_stop_and_save(path: &Path) -> Result<(), String> {
        let _ = run_mci("stop f1ai_mic");
        let _ = std::fs::remove_file(path);
        let save_cmd = format!("save f1ai_mic \"{}\"", path.display());
        let rc = run_mci(&save_cmd);
        let _ = run_mci("close f1ai_mic");
        if rc != 0 {
            return Err(format!("winmm MCI save failed (code {rc})"));
        }
        Ok(())
    }
}
