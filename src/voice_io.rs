use std::path::Path;

use crate::config::{AddonConfig, SttProvider, TtsProvider};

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
        TtsProvider::WindowsSapi => {
            synthesize_windows_sapi(cache_dir, text, &config.engineer_language, config.tts_rate)
        }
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
    let output = std::process::Command::new(exe.trim())
        .args([
            "-m",
            model.trim(),
            "-f",
            &wav_path.display().to_string(),
            "-l",
            &config.engineer_language,
            "--no-timestamps",
        ])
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
) -> Result<Option<Vec<u8>>, String> {
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    const CREATE_NO_WINDOW: u32 = 0x08000000;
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
    let script = format!(
        r#"
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
$match = $s.GetInstalledVoices() | Where-Object {{ $_.Enabled -and $_.VoiceInfo.Culture.Name.StartsWith('{voice_prefix}', [System.StringComparison]::OrdinalIgnoreCase) }} | Select-Object -First 1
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
