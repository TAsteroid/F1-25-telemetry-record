// SPDX-License-Identifier: MIT
// In-game Swofty Engine Plugin for F1 25 AI Engineer Telemetry (v0.5.4).
// Bridges F1 25's native voice recogniser, MFD quick actions, team radio channel,
// and live MFD / pit-stop controls (brake bias, differential, fuel mix, pit tyre pressures,
// next pit tyre compound, front wing adjust, Box This Lap) with the companion Rust helper.

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <winhttp.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <swofty/events.hpp>
#include <swofty/json.hpp>
#include <swofty/mfd.hpp>
#include <swofty/mixin.hpp>
#include <swofty/systems/cars.hpp>
#include <swofty/systems/radio.hpp>
#include <swofty/systems/speech.hpp>
#include <swofty/systems/voice.hpp>

namespace cars = swofty::cars;
namespace ev = swofty::events;
namespace mfd = swofty::hud::mfd;
namespace rd = swofty::radio;
namespace sp = swofty::speech;
namespace vc = swofty::voice;

SWOFTY_SETTING(bool, enable_voice_takeover, true);
SWOFTY_SETTING(bool, enable_radio_playback, true);
SWOFTY_SETTING(bool, enable_live_mfd_control, true);
SWOFTY_SETTING(bool, mute_stock_engineer_radio, false);

namespace {

constexpr const char *ADDON_ID = "tasteroid.ai-engineer-telemetry";
constexpr const char *DLL_VERSION = "0.5.4";
constexpr uint16_t DEFAULT_API_PORT = 20779;

struct WorkerTask {
    enum class Kind { ListenStart, ListenStop, AskText, ReportActionResult };
    Kind kind;
    std::string source;
    std::string text;
};

struct QueuedVoiceStep {
    std::string token;
    bool retried_after_box = false;
};

struct PendingActionBatch {
    std::string command_id;
    float brake_bias_ratio = 0.0f;
    float diff_on_throttle_ratio = 0.0f;
    float diff_off_throttle_ratio = 0.0f;
    std::string fuel_mix;
    std::array<float, 4> pit_tyre_pressure_psi{0.0f, 0.0f, 0.0f, 0.0f}; // [rl, rr, fl, fr]
    std::deque<QueuedVoiceStep> voice_steps;
    bool immediate_done = false;
    bool all_ok = true;
    std::vector<std::string> results;
};

struct PendingRadioMessage {
    std::string id;
    std::string text;
    std::string rel_audio;
    uint8_t vehicle = 0;
    float audio_gain = 1.0f;
    int64_t enqueued_ms = 0;
    int64_t ready_at_ms = 0;
    uint8_t retry_count = 0;
};

std::mutex g_mu;
std::condition_variable g_cv;
std::deque<WorkerTask> g_tasks;

std::mutex g_action_mu;
std::deque<PendingActionBatch> g_action_batches;
std::atomic<bool> g_has_pending_actions{false};

std::mutex g_radio_mu;
std::deque<PendingRadioMessage> g_radio_queue;
std::optional<PendingRadioMessage> g_inflight_radio;
uint32_t g_inflight_radio_id = 0;
int64_t g_inflight_posted_ms = 0;

std::atomic<bool> g_running{false};
std::atomic<bool> g_voice_armed{false};
std::atomic<uint16_t> g_api_port{DEFAULT_API_PORT};
std::atomic<int32_t> g_last_player_car_idx{-1};
std::atomic<bool> g_ui_mute_stock_engineer{false};
std::atomic<bool> g_stock_engineer_muted{false};
std::atomic<bool> g_mute_unavailable_logged{false};

// Speech playback tracking so AI radio replies and multi-command voice sequences wait for stock engineer VO to finish.
std::atomic<bool> g_speech_active{false};
std::atomic<uint32_t> g_speech_line_id{0};
std::atomic<int64_t> g_speech_started_ms{0};
std::atomic<int64_t> g_speech_expected_end_ms{0};
std::atomic<int64_t> g_last_speech_end_ms{0};
std::atomic<int64_t> g_last_voice_run_ms{0};

std::filesystem::path g_addon_dir;
uint32_t g_cmd_setup_id = 0;
uint32_t g_cmd_pit_id = 0;
uint32_t g_cmd_pace_id = 0;
uint32_t g_cmd_audio_ack_id = 0;
uint32_t g_frame_token = 0;

int64_t now_ms()
{
    return std::chrono::duration_cast<std::chrono::milliseconds>(
               std::chrono::steady_clock::now().time_since_epoch())
        .count();
}

std::string to_lower_ascii(std::string_view in)
{
    std::string out;
    out.reserve(in.size());
    for (unsigned char c : in) {
        out.push_back(static_cast<char>(std::tolower(c)));
    }
    return out;
}

std::filesystem::path detect_addon_dir()
{
    HMODULE mod = nullptr;
    if (!GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            reinterpret_cast<LPCWSTR>(&detect_addon_dir), &mod)) {
        return {};
    }
    wchar_t buf[MAX_PATH * 4]{};
    DWORD n = GetModuleFileNameW(mod, buf, static_cast<DWORD>(std::size(buf)));
    if (n == 0 || n >= std::size(buf)) {
        return {};
    }
    // DLL sits at `<addon_dir>/native/ai_engineer_radio.dll`
    std::filesystem::path dll_path(buf);
    return dll_path.parent_path().parent_path();
}

uint16_t resolve_api_port()
{
    char env_buf[16]{};
    DWORD n = GetEnvironmentVariableA("F1_AI_ENGINEER_PORT", env_buf, static_cast<DWORD>(sizeof(env_buf)));
    if (n > 0 && n < sizeof(env_buf)) {
        int p = std::atoi(env_buf);
        if (p >= 1024 && p <= 65535) {
            return static_cast<uint16_t>(p);
        }
    }
    if (!g_addon_dir.empty()) {
        std::ifstream f(g_addon_dir / "radio" / "api_port.txt");
        int p = 0;
        if (f >> p && p >= 1024 && p <= 65535) {
            return static_cast<uint16_t>(p);
        }
    }
    return DEFAULT_API_PORT;
}

std::string json_escape(std::string_view in)
{
    std::string out;
    out.reserve(in.size() + 8);
    for (unsigned char c : in) {
        switch (c) {
        case '"': out += "\\\""; break;
        case '\\': out += "\\\\"; break;
        case '\n': out += "\\n"; break;
        case '\r': out += "\\r"; break;
        case '\t': out += "\\t"; break;
        default:
            if (c < 0x20) {
                char hex[8];
                std::snprintf(hex, sizeof(hex), "\\u%04x", static_cast<unsigned>(c));
                out += hex;
            } else {
                out.push_back(static_cast<char>(c));
            }
        }
    }
    return out;
}

// Sanitize radio subtitle text to satisfy Swofty radio rules: valid UTF-8, no control chars, <= 240 bytes.
std::string sanitize_radio_text(std::string_view raw)
{
    std::string clean;
    clean.reserve(raw.size());
    for (unsigned char c : raw) {
        if (c == '\r' || c == '\n' || c == '\t') {
            if (!clean.empty() && clean.back() != ' ')
                clean.push_back(' ');
        } else if (c >= 0x20) {
            clean.push_back(static_cast<char>(c));
        }
    }
    while (!clean.empty() && clean.back() == ' ')
        clean.pop_back();

    constexpr size_t kMaxBytes = rd::TEXT_BYTES;
    if (clean.size() > kMaxBytes) {
        size_t cut = kMaxBytes;
        while (cut > 0 && (static_cast<unsigned char>(clean[cut]) & 0xC0) == 0x80) {
            --cut;
        }
        clean.resize(cut);
    }
    return clean;
}

struct HttpResponse {
    DWORD status = 0;
    std::string body;
};

HttpResponse localhost_http(const wchar_t *method, const std::wstring &path, std::string_view body,
                            DWORD timeout_ms = 4000)
{
    HttpResponse res;
    HINTERNET hSession = WinHttpOpen(L"F1-AI-Engineer-Radio/0.5.4", WINHTTP_ACCESS_TYPE_NO_PROXY,
                                     WINHTTP_NO_PROXY_NAME, WINHTTP_NO_PROXY_BYPASS, 0);
    if (!hSession)
        return res;
    WinHttpSetTimeouts(hSession, 1500, 1500, static_cast<int>(timeout_ms), static_cast<int>(timeout_ms));

    HINTERNET hConnect = WinHttpConnect(hSession, L"127.0.0.1", g_api_port.load(), 0);
    if (!hConnect) {
        WinHttpCloseHandle(hSession);
        return res;
    }

    HINTERNET hRequest = WinHttpOpenRequest(hConnect, method, path.c_str(), nullptr, WINHTTP_NO_REFERER,
                                            WINHTTP_DEFAULT_ACCEPT_TYPES, 0);
    if (!hRequest) {
        WinHttpCloseHandle(hConnect);
        WinHttpCloseHandle(hSession);
        return res;
    }

    const wchar_t *headers = L"Content-Type: application/json\r\n";
    BOOL sent = WinHttpSendRequest(
        hRequest, body.empty() ? WINHTTP_NO_ADDITIONAL_HEADERS : headers,
        body.empty() ? 0 : static_cast<DWORD>(-1L),
        body.empty() ? WINHTTP_NO_REQUEST_DATA : const_cast<char *>(body.data()),
        static_cast<DWORD>(body.size()), static_cast<DWORD>(body.size()), 0);

    if (sent && WinHttpReceiveResponse(hRequest, nullptr)) {
        DWORD status_code = 0;
        DWORD status_size = sizeof(status_code);
        if (WinHttpQueryHeaders(hRequest, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                                WINHTTP_HEADER_NAME_BY_INDEX, &status_code, &status_size, WINHTTP_NO_HEADER_INDEX)) {
            res.status = status_code;
        }
        DWORD avail = 0;
        while (WinHttpQueryDataAvailable(hRequest, &avail) && avail > 0) {
            size_t old_size = res.body.size();
            res.body.resize(old_size + avail);
            DWORD read = 0;
            if (!WinHttpReadData(hRequest, res.body.data() + old_size, avail, &read)) {
                res.body.resize(old_size);
                break;
            }
            res.body.resize(old_size + read);
        }
    }

    WinHttpCloseHandle(hRequest);
    WinHttpCloseHandle(hConnect);
    WinHttpCloseHandle(hSession);
    return res;
}

std::string sanitize_clip_id(std::string_view raw)
{
    std::string out;
    out.reserve(raw.size());
    for (unsigned char c : raw) {
        if (std::isalnum(c) || c == '_' || c == '-') {
            out.push_back(static_cast<char>(c));
        }
    }
    return out;
}

bool is_game_radio_speech_busy(int64_t now)
{
    if (!g_speech_active.load(std::memory_order_acquire))
        return false;
    int64_t started = g_speech_started_ms.load(std::memory_order_relaxed);
    int64_t expected_end = g_speech_expected_end_ms.load(std::memory_order_relaxed);
    return now < expected_end && (now - started) < 20000;
}

void sync_stock_engineer_mute()
{
    bool want_mute = mute_stock_engineer_radio.get() ||
                     g_ui_mute_stock_engineer.load(std::memory_order_acquire);
    bool currently_muted = g_stock_engineer_muted.load(std::memory_order_acquire);
    if (want_mute == currently_muted)
        return;

    if (!sp::control_available()) {
        if (want_mute && !g_mute_unavailable_logged.exchange(true, std::memory_order_relaxed)) {
            swofty::log("[ai-engineer] mute_stock_engineer_radio requested, but SwoftyCoreSpeech is unavailable");
        }
        return;
    }

    if (want_mute) {
        sp::Result r = sp::mute("engineer", sp::CATEGORY_RADIO);
        if (r == sp::Result::ok) {
            g_stock_engineer_muted.store(true, std::memory_order_release);
            g_mute_unavailable_logged.store(false, std::memory_order_relaxed);
            swofty::log("[ai-engineer] muted stock F1 25 race engineer radio");
        } else if (!g_mute_unavailable_logged.exchange(true, std::memory_order_relaxed)) {
            swofty::log("[ai-engineer] speech::mute(engineer) -> %s", sp::name(r));
        }
    } else {
        sp::Result r = sp::unmute("engineer", sp::CATEGORY_RADIO);
        if (r == sp::Result::ok || r == sp::Result::unknown) {
            g_stock_engineer_muted.store(false, std::memory_order_release);
            g_mute_unavailable_logged.store(false, std::memory_order_relaxed);
            swofty::log("[ai-engineer] unmuted stock F1 25 race engineer radio");
        } else {
            swofty::log("[ai-engineer] speech::unmute(engineer) -> %s", sp::name(r));
        }
    }
}

void enqueue_radio_message(PendingRadioMessage item)
{
    std::lock_guard<std::mutex> lock(g_radio_mu);
    while (g_radio_queue.size() >= 6) {
        g_radio_queue.pop_front();
    }
    g_radio_queue.push_back(std::move(item));
}

void on_radio_line_ended(const rd::events::Ended &e)
{
    std::lock_guard<std::mutex> lock(g_radio_mu);
    if (!g_inflight_radio.has_value() || e.id != g_inflight_radio_id)
        return;

    PendingRadioMessage item = std::move(*g_inflight_radio);
    g_inflight_radio.reset();
    g_inflight_radio_id = 0;

    bool interrupted = (e.reason == rd::End::preempted || e.reason == rd::End::expired ||
                        e.reason == rd::End::dropped || e.reason == rd::End::lost);
    bool mostly_played = (e.duration_ms > 0 && e.played_ms + 1200 >= e.duration_ms);

    if (interrupted && !mostly_played && item.retry_count < 2 && enable_radio_playback.get()) {
        item.retry_count += 1;
        item.ready_at_ms = now_ms() + 650;
        swofty::log("[ai-engineer] radio line %u ended with '%s' (played %u/%ums) — requeued retry %u/2",
                    static_cast<unsigned>(e.id), rd::name(e.reason), static_cast<unsigned>(e.played_ms),
                    static_cast<unsigned>(e.duration_ms), static_cast<unsigned>(item.retry_count));
        g_radio_queue.push_front(std::move(item));
    }
}

void pump_pending_radio_queue()
{
    if (!enable_radio_playback.get() || !rd::available()) {
        std::lock_guard<std::mutex> lock(g_radio_mu);
        g_radio_queue.clear();
        return;
    }

    PendingRadioMessage next_item;
    bool have_item = false;
    int64_t now = now_ms();
    uint32_t core_pending = rd::pending();

    {
        std::lock_guard<std::mutex> lock(g_radio_mu);
        if (g_inflight_radio.has_value()) {
            bool stale_without_end = (core_pending == 0 && (now - g_inflight_posted_ms) > 2000);
            bool hard_timeout = (now - g_inflight_posted_ms) > 45000;
            if (stale_without_end || hard_timeout) {
                g_inflight_radio.reset();
                g_inflight_radio_id = 0;
            }
        }

        if (g_inflight_radio.has_value() || core_pending > 0)
            return;

        while (!g_radio_queue.empty() && (now - g_radio_queue.front().enqueued_ms) > 60000) {
            swofty::log("[ai-engineer] dropping expired queued radio message '%s'",
                        g_radio_queue.front().id.c_str());
            g_radio_queue.pop_front();
        }
        if (g_radio_queue.empty())
            return;

        const PendingRadioMessage &front = g_radio_queue.front();
        if (now < front.ready_at_ms)
            return;

        bool speech_busy = is_game_radio_speech_busy(now);
        bool speech_cooling = (now - g_last_speech_end_ms.load(std::memory_order_relaxed)) < 450;
        if (speech_busy || speech_cooling)
            return;

        next_item = std::move(g_radio_queue.front());
        g_radio_queue.pop_front();
        have_item = true;
    }

    if (!have_item)
        return;

    rd::Message msg;
    msg.text = next_item.text;
    msg.vehicle = next_item.vehicle;
    msg.role = rd::Role::engineer;
    msg.category = rd::Category::strategy;
    msg.audio = next_item.rel_audio;
    msg.gain = rd::clips_supported() ? std::clamp(next_item.audio_gain, 0.2f, rd::GAIN_MAX) : 1.0f;
    rd::Posted posted = rd::post(msg);

    std::lock_guard<std::mutex> lock(g_radio_mu);
    if (posted.ok()) {
        if (next_item.retry_count > 0) {
            swofty::log("[ai-engineer] radio re-posted successfully (retry %u) id=%u",
                        static_cast<unsigned>(next_item.retry_count), static_cast<unsigned>(posted.id));
        }
        g_inflight_radio = std::move(next_item);
        g_inflight_radio_id = posted.id;
        g_inflight_posted_ms = now_ms();
    } else if ((posted.result == rd::Result::rate_limited || posted.result == rd::Result::full) &&
               next_item.retry_count < 3) {
        next_item.retry_count += 1;
        next_item.ready_at_ms = now_ms() + 900;
        swofty::log("[ai-engineer] radio post busy (%s), retrying (%u/3)", rd::name(posted.result),
                    static_cast<unsigned>(next_item.retry_count));
        g_radio_queue.push_front(std::move(next_item));
    } else {
        swofty::log("[ai-engineer] radio post failed: %s", rd::name(posted.result));
    }
}

// Fallback soft-limited 16-bit PCM WAV gain used only on older Swofty Core v1 builds without native Message::gain.
void apply_pcm16_wav_gain_in_place(std::string &wav, float gain)
{
    if (wav.size() < 44 || std::memcmp(wav.data(), "RIFF", 4) != 0 ||
        std::memcmp(wav.data() + 8, "WAVE", 4) != 0) {
        return;
    }

    auto read_u16 = [&](size_t off) -> uint16_t {
        return static_cast<uint16_t>(static_cast<unsigned char>(wav[off])) |
               (static_cast<uint16_t>(static_cast<unsigned char>(wav[off + 1])) << 8);
    };
    auto read_u32 = [&](size_t off) -> uint32_t {
        return static_cast<uint32_t>(static_cast<unsigned char>(wav[off])) |
               (static_cast<uint32_t>(static_cast<unsigned char>(wav[off + 1])) << 8) |
               (static_cast<uint32_t>(static_cast<unsigned char>(wav[off + 2])) << 16) |
               (static_cast<uint32_t>(static_cast<unsigned char>(wav[off + 3])) << 24);
    };

    bool is_pcm16 = false;
    size_t pos = 12;
    while (pos + 8 <= wav.size()) {
        uint32_t chunk_sz = read_u32(pos + 4);
        size_t payload = pos + 8;
        size_t avail = (payload <= wav.size()) ? std::min<size_t>(chunk_sz, wav.size() - payload) : 0;

        if (std::memcmp(wav.data() + pos, "fmt ", 4) == 0 && avail >= 16) {
            uint16_t fmt_tag = read_u16(payload);
            uint16_t bits = read_u16(payload + 14);
            is_pcm16 = (fmt_tag == 1 && bits == 16);
        } else if (std::memcmp(wav.data() + pos, "data", 4) == 0 && is_pcm16) {
            size_t end = payload + (avail & ~size_t{1});
            for (size_t i = payload; i < end; i += 2) {
                int16_t raw = static_cast<int16_t>(read_u16(i));
                float x = (static_cast<float>(raw) / 32768.0f) * gain;
                float ax = std::abs(x);
                if (ax > 0.85f) {
                    float sign = (x >= 0.0f) ? 1.0f : -1.0f;
                    x = sign * (0.85f + 0.15f * std::tanh((ax - 0.85f) / 0.15f));
                }
                long scaled = std::clamp<long>(std::lround(x * 32767.0f), -32768L, 32767L);
                uint16_t out = static_cast<uint16_t>(static_cast<int16_t>(scaled));
                wav[i] = static_cast<char>(out & 0xFFu);
                wav[i + 1] = static_cast<char>((out >> 8) & 0xFFu);
            }
            return;
        }

        size_t step = 8 + static_cast<size_t>(chunk_sz) + (chunk_sz & 1u);
        if (step == 0 || pos > wav.size() - step)
            break;
        pos += step;
    }
}

void prune_old_radio_clips(const std::filesystem::path &radio_dir)
{
    if (rd::available() && rd::pending() > 0)
        return;
    {
        std::lock_guard<std::mutex> lock(g_radio_mu);
        if (!g_radio_queue.empty() || g_inflight_radio.has_value())
            return;
    }
    std::error_code ec;
    std::vector<std::filesystem::directory_entry> wavs;
    for (const auto &entry : std::filesystem::directory_iterator(radio_dir, ec)) {
        if (entry.is_regular_file(ec) && entry.path().extension() == ".wav") {
            wavs.push_back(entry);
        }
    }
    if (wavs.size() <= 16)
        return;
    std::sort(wavs.begin(), wavs.end(), [&](const auto &a, const auto &b) {
        return a.last_write_time(ec) < b.last_write_time(ec);
    });
    for (size_t i = 0; i + 16 < wavs.size(); ++i) {
        std::filesystem::remove(wavs[i].path(), ec);
    }
}

void enqueue_task(WorkerTask task)
{
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (g_tasks.size() < 48) {
            g_tasks.push_back(std::move(task));
        }
    }
    g_cv.notify_one();
}

void enqueue_action_batch(PendingActionBatch batch)
{
    bool has_work = batch.brake_bias_ratio > 0.0f || batch.diff_on_throttle_ratio > 0.0f ||
                    batch.diff_off_throttle_ratio > 0.0f || !batch.fuel_mix.empty() || !batch.voice_steps.empty();
    for (float p : batch.pit_tyre_pressure_psi) {
        if (p > 0.0f) {
            has_work = true;
            break;
        }
    }
    if (!has_work)
        return;

    {
        std::lock_guard<std::mutex> lock(g_action_mu);
        if (g_action_batches.size() < 16) {
            g_action_batches.push_back(std::move(batch));
            g_has_pending_actions.store(true, std::memory_order_release);
        }
    }
}

const char *car_result_name(swofty::Result r)
{
    switch (r) {
    case swofty::Result::ok: return "ok";
    case swofty::Result::late: return "late";
    case swofty::Result::unavailable: return "unavailable";
    case swofty::Result::invalid: return "invalid";
    default: return "error";
    }
}

std::optional<cars::live::Car> find_player_car()
{
    if (!cars::live::available())
        return std::nullopt;
    auto all = cars::live::cars();
    for (const auto &car : all) {
        if (auto ctrl = car.control(); ctrl && ctrl->mode == swofty::sessions::Control::human) {
            g_last_player_car_idx.store(static_cast<int32_t>(car.index()), std::memory_order_relaxed);
            return car;
        }
    }
    for (const auto &car : all) {
        if (!car.is_ai()) {
            g_last_player_car_idx.store(static_cast<int32_t>(car.index()), std::memory_order_relaxed);
            return car;
        }
    }
    int32_t cached = g_last_player_car_idx.load(std::memory_order_relaxed);
    if (cached >= 0) {
        for (const auto &car : all) {
            if (static_cast<int32_t>(car.index()) == cached) {
                return car;
            }
        }
    }
    return std::nullopt;
}

bool setup_queue_available()
{
    auto t = swofty::detail::live_car_ops();
    return t && t->version >= 5 && t->setup_slider && t->queue_setup_step;
}

std::string find_matching_voice_phrase(const std::vector<std::string> &cmds,
                                       const std::vector<std::string_view> &must_contain_any,
                                       const std::vector<std::string_view> &must_not_contain = {})
{
    for (const auto &cmd : cmds) {
        std::string low = to_lower_ascii(cmd);
        bool banned = false;
        for (auto ex : must_not_contain) {
            if (low.find(ex) != std::string::npos || cmd.find(ex) != std::string::npos) {
                banned = true;
                break;
            }
        }
        if (banned)
            continue;
        for (auto needle : must_contain_any) {
            if (low.find(needle) != std::string::npos || cmd.find(needle) != std::string::npos) {
                return cmd;
            }
        }
    }
    return {};
}

// Resolve canonical intent token (e.g. "tyre:wet", "wing:up", "Box") against active F1 25 voice commands.
std::vector<std::string> resolve_voice_candidates(const std::string &token, const std::vector<std::string> &live_cmds)
{
    std::vector<std::string> out;
    auto push_unique = [&](std::string s) {
        if (s.empty())
            return;
        for (const auto &existing : out) {
            if (to_lower_ascii(existing) == to_lower_ascii(s))
                return;
        }
        out.push_back(std::move(s));
    };

    std::string low = to_lower_ascii(token);
    if (low == "box" || low == "box this lap") {
        // "Box" is the language-independent XML keyword name in F1 25.
        push_unique("Box");
        push_unique(find_matching_voice_phrase(live_cmds, {"box", "进站"}));
        push_unique("box this lap");
    } else if (low == "tyre:wet") {
        push_unique(find_matching_voice_phrase(live_cmds, {"full wet", "full wets", "全雨", "大雨"}, {"inter"}));
        push_unique(find_matching_voice_phrase(live_cmds, {"wet"}, {"inter"}));
        push_unique("set full wets");
        push_unique("FullWet");
    } else if (low == "tyre:inter") {
        push_unique(find_matching_voice_phrase(live_cmds, {"inter", "半雨", "中性雨"}));
        push_unique("set intermediates");
        push_unique("Intermediate");
    } else if (low == "tyre:soft") {
        push_unique(find_matching_voice_phrase(live_cmds, {"soft", "软胎"}, {"super", "ultra", "hyper"}));
        push_unique("set soft tyres");
        push_unique("Soft");
    } else if (low == "tyre:medium") {
        push_unique(find_matching_voice_phrase(live_cmds, {"medium", "中性胎", "黄胎"}));
        push_unique("set medium tyres");
        push_unique("Medium");
    } else if (low == "tyre:hard") {
        push_unique(find_matching_voice_phrase(live_cmds, {"hard", "硬胎", "白胎"}));
        push_unique("set hard tyres");
        push_unique("Hard");
    } else if (low == "wing:up") {
        push_unique(find_matching_voice_phrase(live_cmds, {"wing up", "more wing", "increase front wing", "前翼调高", "增加前翼"}));
        push_unique("adjust wing up");
    } else if (low == "wing:down") {
        push_unique(find_matching_voice_phrase(live_cmds, {"wing down", "less wing", "decrease front wing", "前翼调低", "减少前翼"}));
        push_unique("change wing down");
    } else if (low == "wing:balance") {
        push_unique(find_matching_voice_phrase(live_cmds, {"wing balance", "reset wing", "平衡前翼", "重置前翼"}));
        push_unique("set wing balance");
    } else if (low == "strategy:confirm") {
        push_unique(find_matching_voice_phrase(live_cmds, {"confirm", "确认"}));
        push_unique("confirm change");
    } else if (low == "strategy:keep") {
        push_unique(find_matching_voice_phrase(live_cmds, {"keep", "保持"}));
        push_unique("keep current");
    } else {
        push_unique(token);
        push_unique(find_matching_voice_phrase(live_cmds, {low}));
    }
    return out;
}

void execute_immediate_mfd_actions(PendingActionBatch &batch)
{
    bool needs_car = batch.brake_bias_ratio > 0.0f || batch.diff_on_throttle_ratio > 0.0f ||
                     batch.diff_off_throttle_ratio > 0.0f || !batch.fuel_mix.empty();
    bool has_pit_psi = false;
    for (float p : batch.pit_tyre_pressure_psi) {
        if (p > 0.0f) {
            has_pit_psi = true;
            needs_car = true;
        }
    }
    if (!needs_car) {
        batch.immediate_done = true;
        return;
    }

    auto car_opt = find_player_car();
    if (!car_opt) {
        batch.all_ok = false;
        batch.results.push_back("cars.live: player car not on track or swofty_core cars::live unavailable");
        batch.immediate_done = true;
        return;
    }
    const cars::live::Car &car = *car_opt;

    if (batch.brake_bias_ratio > 0.0f) {
        auto r = car.set(cars::live::Field::brakes_bias, batch.brake_bias_ratio);
        char buf[96];
        std::snprintf(buf, sizeof(buf), "mfd.brake_bias=%.0f%% -> %s", batch.brake_bias_ratio * 100.0f,
                      car_result_name(r));
        batch.results.emplace_back(buf);
        if (r != swofty::Result::ok)
            batch.all_ok = false;
    }

    if (batch.diff_on_throttle_ratio > 0.0f) {
        auto r = car.set(cars::live::Field::diff_on_throttle, batch.diff_on_throttle_ratio);
        char buf[96];
        std::snprintf(buf, sizeof(buf), "mfd.diff_on_throttle=%.0f%% -> %s", batch.diff_on_throttle_ratio * 100.0f,
                      car_result_name(r));
        batch.results.emplace_back(buf);
        if (r != swofty::Result::ok)
            batch.all_ok = false;
    }

    if (batch.diff_off_throttle_ratio > 0.0f) {
        auto r = car.set(cars::live::Field::diff_off_throttle, batch.diff_off_throttle_ratio);
        char buf[96];
        std::snprintf(buf, sizeof(buf), "mfd.diff_off_throttle=%.0f%% -> %s", batch.diff_off_throttle_ratio * 100.0f,
                      car_result_name(r));
        batch.results.emplace_back(buf);
        if (r != swofty::Result::ok)
            batch.all_ok = false;
    }

    if (!batch.fuel_mix.empty()) {
        std::optional<cars::live::FuelMix> mix;
        if (batch.fuel_mix == "lean")
            mix = cars::live::FuelMix::lean;
        else if (batch.fuel_mix == "standard")
            mix = cars::live::FuelMix::standard;
        else if (batch.fuel_mix == "rich")
            mix = cars::live::FuelMix::rich;
        else if (batch.fuel_mix == "max")
            mix = cars::live::FuelMix::max;

        if (mix) {
            auto r = cars::live::set_fuel_mix(car.index(), *mix);
            batch.results.push_back("mfd.fuel_mix=" + batch.fuel_mix + " -> " + car_result_name(r));
            if (r != swofty::Result::ok)
                batch.all_ok = false;
        }
    }

    if (has_pit_psi) {
        // Swofty slider mapping (swofty_api.h): 0=FR, 1=FL, 2=RR, 3=RL.
        // Incoming pit_tyre_pressure_psi uses UDP order: [0]=RL, [1]=RR, [2]=FL, [3]=FR.
        struct CornerMap {
            const char *name;
            size_t udp_idx;
            cars::events::SetupSlider slider;
        };
        constexpr CornerMap kCorners[4] = {
            {"fr", 3, cars::events::SetupSlider::tyre_pressure_0},
            {"fl", 2, cars::events::SetupSlider::tyre_pressure_1},
            {"rr", 1, cars::events::SetupSlider::tyre_pressure_2},
            {"rl", 0, cars::events::SetupSlider::tyre_pressure_3},
        };
        for (const auto &c : kCorners) {
            float target_psi = batch.pit_tyre_pressure_psi[c.udp_idx];
            if (target_psi <= 0.0f)
                continue;
            auto st = cars::live::setup_slider(car.index(), c.slider);
            if (!st || st->steps <= 0 || st->max <= st->min) {
                batch.results.push_back(std::string("pit.psi_") + c.name + " -> unavailable");
                batch.all_ok = false;
                continue;
            }
            double norm = (static_cast<double>(target_psi) - st->min) / (st->max - st->min);
            norm = std::clamp(norm, 0.0, 1.0);
            int32_t step = std::clamp<int32_t>(static_cast<int32_t>(std::lround(norm * st->steps)), 0, st->steps);
            auto r = cars::live::queue_setup_step(car.index(), c.slider, step);
            char buf[128];
            std::snprintf(buf, sizeof(buf), "pit.psi_%s=%.1fpsi (step %d/%d) -> %s", c.name, target_psi, step,
                          st->steps, car_result_name(r));
            batch.results.emplace_back(buf);
            if (r != swofty::Result::ok)
                batch.all_ok = false;
        }
    }

    batch.immediate_done = true;
}

void report_batch_finished(const PendingActionBatch &batch)
{
    if (batch.results.empty() && batch.command_id.empty())
        return;

    std::string json = std::string(R"({"command_id":")") + json_escape(batch.command_id) +
                       R"(","all_ok":)" + (batch.all_ok ? "true" : "false") + R"(,"results":[)";
    for (size_t i = 0; i < batch.results.size(); ++i) {
        if (i > 0)
            json.push_back(',');
        json.push_back('"');
        json += json_escape(batch.results[i]);
        json.push_back('"');
    }
    json += "]}";
    enqueue_task({WorkerTask::Kind::ReportActionResult, "mfd", std::move(json)});
}

// Per-frame flow-thread callback: executes immediate cars::live writes and speech-paced voice commands.
void on_game_frame(double, void *)
{
    if (!g_has_pending_actions.load(std::memory_order_acquire))
        return;
    if (!enable_live_mfd_control.get()) {
        std::lock_guard<std::mutex> lock(g_action_mu);
        g_action_batches.clear();
        g_has_pending_actions.store(false, std::memory_order_release);
        return;
    }

    PendingActionBatch finished_batch;
    bool has_finished = false;

    {
        std::lock_guard<std::mutex> lock(g_action_mu);
        if (g_action_batches.empty()) {
            g_has_pending_actions.store(false, std::memory_order_release);
            return;
        }

        PendingActionBatch &batch = g_action_batches.front();
        if (!batch.immediate_done) {
            execute_immediate_mfd_actions(batch);
        }

        if (!batch.voice_steps.empty()) {
            int64_t t = now_ms();
            bool speech_busy = is_game_radio_speech_busy(t);
            bool cooling_down = (t - g_last_speech_end_ms.load(std::memory_order_relaxed) < 450) ||
                                (t - g_last_voice_run_ms.load(std::memory_order_relaxed) < 750);

            if (!speech_busy && !cooling_down) {
                QueuedVoiceStep step = std::move(batch.voice_steps.front());
                batch.voice_steps.pop_front();

                if (!vc::available()) {
                    batch.all_ok = false;
                    batch.results.push_back("voice:'" + step.token + "' -> unavailable");
                } else {
                    auto live_cmds = vc::commands();
                    auto candidates = resolve_voice_candidates(step.token, live_cmds);
                    vc::Result last_res = vc::Result::not_active;
                    std::string executed_phrase;
                    for (const auto &cand : candidates) {
                        last_res = vc::run(cand);
                        if (last_res == vc::Result::ok) {
                            executed_phrase = cand;
                            break;
                        }
                    }

                    if (last_res == vc::Result::ok) {
                        g_last_voice_run_ms.store(t, std::memory_order_relaxed);
                        batch.results.push_back("voice:'" + step.token + "' ('" + executed_phrase + "') -> ok");
                        swofty::log("[ai-engineer] vc::run('%s' via '%s') -> ok", step.token.c_str(),
                                    executed_phrase.c_str());
                    } else {
                        // In some F1 lists, tyre/wing commands appear after calling "Box".
                        // If "Box" is queued ahead in this batch, defer once and retry right after "Box".
                        bool box_ahead = false;
                        for (const auto &rem : batch.voice_steps) {
                            if (to_lower_ascii(rem.token) == "box") {
                                box_ahead = true;
                                break;
                            }
                        }
                        if (box_ahead && !step.retried_after_box &&
                            (step.token.starts_with("tyre:") || step.token.starts_with("wing:"))) {
                            step.retried_after_box = true;
                            batch.voice_steps.push_back(std::move(step));
                        } else {
                            batch.all_ok = false;
                            batch.results.push_back("voice:'" + step.token + "' -> " + vc::name(last_res));
                            swofty::log("[ai-engineer] vc::run('%s') -> %s", step.token.c_str(), vc::name(last_res));
                        }
                    }
                }
            }
        }

        if (batch.immediate_done && batch.voice_steps.empty()) {
            finished_batch = std::move(batch);
            g_action_batches.pop_front();
            has_finished = true;
            if (g_action_batches.empty()) {
                g_has_pending_actions.store(false, std::memory_order_release);
            }
        }
    }

    if (has_finished) {
        report_batch_finished(finished_batch);
    }
}

void on_voice_listen(void *, int on)
{
    // Must return immediately on the game's thread.
    enqueue_task(WorkerTask{on ? WorkerTask::Kind::ListenStart : WorkerTask::Kind::ListenStop, "voice", {}});
}

void process_task(const WorkerTask &task)
{
    switch (task.kind) {
    case WorkerTask::Kind::ListenStart: {
        localhost_http(L"POST", L"/api/v1/radio/listen", R"({"listening":true})", 2000);
        break;
    }
    case WorkerTask::Kind::ListenStop: {
        HttpResponse resp = localhost_http(L"POST", L"/api/v1/radio/listen", R"({"listening":false})", 25000);
        if (resp.status == 200 && !resp.body.empty()) {
            swofty::json::Error err;
            auto val = swofty::json::parse(resp.body, &err);
            if (err.ok() && val.is_object()) {
                bool handled_directly = val["handled_directly"].as_bool(false);
                std::string_view heard = val["heard_text"].as_string("");
                if (handled_directly) {
                    vc::Result hr = vc::heard("AI Radio Audio", 1.0f);
                    if (hr != vc::Result::ok) {
                        swofty::log("[ai-engineer] voice::heard(audio ack) failed (%s)", vc::name(hr));
                    }
                    return;
                }
                vc::Result hr = vc::heard(heard, heard.empty() ? 0.0f : 1.0f);
                if (hr != vc::Result::ok) {
                    swofty::log("[ai-engineer] voice::heard failed (%s): %.*s", vc::name(hr),
                                static_cast<int>(heard.size()), heard.data());
                }
                if (!heard.empty() && !vc::live()) {
                    enqueue_task({WorkerTask::Kind::AskText, "voice", std::string(heard)});
                }
                return;
            }
        }
        vc::heard("", 0.0f);
        break;
    }
    case WorkerTask::Kind::AskText: {
        std::string payload = std::string(R"({"source":")") + json_escape(task.source) + R"(","text":")" +
                              json_escape(task.text) + R"("})";
        localhost_http(L"POST", L"/api/v1/radio/ask", payload, 5000);
        break;
    }
    case WorkerTask::Kind::ReportActionResult: {
        localhost_http(L"POST", L"/api/v1/radio/action_result", task.text, 3000);
        break;
    }
    }
}

void poll_outbound_radio()
{
    HttpResponse resp = localhost_http(L"GET", L"/api/v1/radio/outbound", "", 1500);
    if (resp.status != 200 || resp.body.empty())
        return;

    swofty::json::Error err;
    auto val = swofty::json::parse(resp.body, &err);
    if (!err.ok() || !val.is_object())
        return;

    if (!val["has_item"].as_bool(false))
        return;

    std::string id_str(val["id"].as_string(""));
    std::string text = sanitize_radio_text(val["text"].as_string(""));
    int vehicle_idx = static_cast<int>(val["vehicle"].as_int(0));
    bool has_audio = val["has_audio"].as_bool(false);
    float audio_gain = std::clamp(static_cast<float>(val["audio_gain"].as_double(1.0)), 0.2f, rd::GAIN_MAX);
    std::string legacy_cmd(val["run_game_command"].as_string(""));

    if (enable_radio_playback.get() && !text.empty()) {
        std::string safe_id = sanitize_clip_id(id_str);
        std::string rel_audio;
        if (has_audio && !safe_id.empty() && !g_addon_dir.empty()) {
            std::wstring clip_path =
                L"/api/v1/radio/clip/" + std::wstring(safe_id.begin(), safe_id.end());
            HttpResponse wav = localhost_http(L"GET", clip_path, "", 4000);
            if (wav.status == 200 && wav.body.size() > 44) {
                if (!rd::clips_supported() && std::abs(audio_gain - 1.0f) > 0.01f) {
                    apply_pcm16_wav_gain_in_place(wav.body, audio_gain);
                }
                std::error_code ec;
                auto radio_dir = g_addon_dir / "radio";
                std::filesystem::create_directories(radio_dir, ec);
                std::string fname = "reply_" + safe_id + ".wav";
                auto full_path = radio_dir / fname;
                std::ofstream out(full_path, std::ios::binary | std::ios::trunc);
                if (out) {
                    out.write(wav.body.data(), static_cast<std::streamsize>(wav.body.size()));
                    out.close();
                    rel_audio = "radio/" + fname;
                    prune_old_radio_clips(radio_dir);
                }
            }
        }

        if (rd::available()) {
            uint8_t resolved_vehicle = 0;
            if (vehicle_idx >= 0 && vehicle_idx <= 21) {
                resolved_vehicle = static_cast<uint8_t>(vehicle_idx);
            } else if (auto car_opt = find_player_car(); car_opt && car_opt->index() <= 21) {
                resolved_vehicle = static_cast<uint8_t>(car_opt->index());
            }
            int64_t now = now_ms();
            PendingRadioMessage item;
            item.id = id_str;
            item.text = text;
            item.rel_audio = rel_audio;
            item.vehicle = resolved_vehicle;
            item.audio_gain = audio_gain;
            item.enqueued_ms = now;
            item.ready_at_ms = now;
            item.retry_count = 0;
            enqueue_radio_message(std::move(item));
            pump_pending_radio_queue();
        }
    }

    PendingActionBatch batch;
    const auto &actions = val["live_actions"];
    if (actions.is_object()) {
        batch.command_id = std::string(actions["command_id"].as_string(""));
        batch.brake_bias_ratio = static_cast<float>(actions["brake_bias_ratio"].as_double(0.0));
        batch.diff_on_throttle_ratio = static_cast<float>(actions["diff_on_throttle_ratio"].as_double(0.0));
        batch.diff_off_throttle_ratio = static_cast<float>(actions["diff_off_throttle_ratio"].as_double(0.0));
        batch.fuel_mix = std::string(actions["fuel_mix"].as_string(""));

        const auto &psi = actions["pit_tyre_pressure_psi"];
        if (psi.is_array()) {
            for (size_t i = 0; i < 4 && i < psi.size(); ++i) {
                batch.pit_tyre_pressure_psi[i] = static_cast<float>(psi[i].as_double(0.0));
            }
        }

        const auto &vcmds = actions["voice_commands"];
        if (vcmds.is_array()) {
            for (size_t i = 0; i < vcmds.size(); ++i) {
                std::string_view c = vcmds[i].as_string("");
                if (!c.empty()) {
                    batch.voice_steps.push_back(QueuedVoiceStep{std::string(c), false});
                }
            }
        }
    }
    if (batch.voice_steps.empty() && !legacy_cmd.empty()) {
        batch.voice_steps.push_back(QueuedVoiceStep{legacy_cmd, false});
    }

    enqueue_action_batch(std::move(batch));
}

void send_heartbeat()
{
    g_api_port.store(resolve_api_port());
    auto cmds = vc::available() ? vc::commands() : std::vector<std::string>{};

    std::string hb = std::string(R"({"dll_version":")") + DLL_VERSION + R"(","voice_armed":)" +
                     (g_voice_armed.load() ? "true" : "false") + R"(,"radio_available":)" +
                     (rd::available() ? "true" : "false") + R"(,"mfd_available":)" +
                     (mfd::available() ? "true" : "false") + R"(,"cars_live_available":)" +
                     (cars::live::available() ? "true" : "false") + R"(,"fuel_mix_available":)" +
                     (cars::live::set_fuel_mix_available() ? "true" : "false") + R"(,"setup_queue_available":)" +
                     (setup_queue_available() ? "true" : "false") + R"(,"available_voice_commands":[)";

    size_t limit = std::min<size_t>(cmds.size(), 64);
    for (size_t i = 0; i < limit; ++i) {
        if (i > 0)
            hb.push_back(',');
        hb.push_back('"');
        hb += json_escape(cmds[i]);
        hb.push_back('"');
    }
    hb += "]}";
    HttpResponse resp = localhost_http(L"POST", L"/api/v1/radio/heartbeat", hb, 1000);
    if (resp.status == 200 && !resp.body.empty()) {
        swofty::json::Error err;
        auto val = swofty::json::parse(resp.body, &err);
        if (err.ok() && val.is_object()) {
            g_ui_mute_stock_engineer.store(val["mute_stock_engineer_radio"].as_bool(false),
                                           std::memory_order_release);
        }
    }
    sync_stock_engineer_mute();
}

// Dedicated task worker so long-running STT (up to 15s) never stalls heartbeats or outbound radio polling.
void task_worker_loop()
{
    while (g_running.load(std::memory_order_acquire)) {
        WorkerTask next;
        bool has_task = false;
        {
            std::unique_lock<std::mutex> lock(g_mu);
            g_cv.wait_for(lock, std::chrono::milliseconds(200), [] {
                return !g_tasks.empty() || !g_running.load(std::memory_order_acquire);
            });
            if (!g_running.load(std::memory_order_acquire))
                break;
            if (!g_tasks.empty()) {
                next = std::move(g_tasks.front());
                g_tasks.pop_front();
                has_task = true;
            }
        }

        if (has_task) {
            process_task(next);
        }
    }
}

void poll_worker_loop()
{
    auto last_hb = std::chrono::steady_clock::now() - std::chrono::seconds(10);
    auto last_poll = std::chrono::steady_clock::now();
    auto last_radio_pump = std::chrono::steady_clock::now();

    while (g_running.load(std::memory_order_acquire)) {
        auto now = std::chrono::steady_clock::now();
        if (now - last_hb >= std::chrono::seconds(4)) {
            last_hb = now;
            send_heartbeat();
        }
        if (now - last_poll >= std::chrono::milliseconds(300)) {
            last_poll = now;
            poll_outbound_radio();
        }
        if (now - last_radio_pump >= std::chrono::milliseconds(100)) {
            last_radio_pump = now;
            pump_pending_radio_queue();
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(50));
    }
}

} // namespace

BOOL APIENTRY DllMain(HMODULE, DWORD ul_reason_for_call, LPVOID lpReserved)
{
    if (ul_reason_for_call == DLL_PROCESS_DETACH) {
        g_running.store(false, std::memory_order_release);
        if (lpReserved == nullptr) {
            g_cv.notify_all();
            if (g_stock_engineer_muted.exchange(false, std::memory_order_acq_rel) &&
                sp::control_available()) {
                sp::unmute("engineer", sp::CATEGORY_RADIO);
            }
            if (g_frame_token != 0 && ev::available()) {
                ev::unsubscribe(g_frame_token);
                g_frame_token = 0;
            }
        }
    }
    return TRUE;
}

SWOFTY_ON_LOAD
{
    g_addon_dir = detect_addon_dir();
    g_api_port.store(resolve_api_port());

    swofty::log("[ai-engineer] native radio & live MFD bridge v%s loading (port=%u)", DLL_VERSION,
                static_cast<unsigned>(g_api_port.load()));

    sync_stock_engineer_mute();

    if (enable_voice_takeover.get() && vc::available()) {
        vc::Result r = vc::recognise(&on_voice_listen, nullptr);
        if (r == vc::Result::ok) {
            g_voice_armed.store(true);
            g_cmd_setup_id = vc::add("Ask AI setup").id;
            g_cmd_pit_id = vc::add("Ask AI pit strategy").id;
            g_cmd_pace_id = vc::add("Ask AI pace check").id;
            g_cmd_audio_ack_id = vc::add("AI Radio Audio").id;
            swofty::log("[ai-engineer] registered as F1 25 voice recogniser");
        } else {
            swofty::log("[ai-engineer] voice::recognise skipped: %s", vc::name(r));
        }
    }

    if (vc::live()) {
        ev::on<vc::events::Command>().replace([](vc::events::Command &c, const ev::Context &) -> bool {
            std::string_view spoken = vc::text(c);
            if (spoken.empty())
                return false;

            if (g_cmd_audio_ack_id != 0 && c.id == g_cmd_audio_ack_id) {
                // Native multimodal audio was already dispatched by /api/v1/radio/listen.
                return true;
            }
            if (c.id == g_cmd_setup_id) {
                enqueue_task({WorkerTask::Kind::AskText, "voice",
                              "Analyze my current setup and latest hotlap telemetry. Diagnose understeer/oversteer, tyre temps, and bottoming out."});
                return true;
            }
            if (c.id == g_cmd_pit_id) {
                enqueue_task({WorkerTask::Kind::AskText, "voice",
                              "Analyze my tyre wear, fuel, weather forecast, and pit window. Recommend the optimal pit strategy."});
                return true;
            }
            if (c.id == g_cmd_pace_id) {
                enqueue_task({WorkerTask::Kind::AskText, "voice",
                              "Summarize my recent lap pace, sectors, ERS, and fuel management."});
                return true;
            }

            // Free-form spoken question (id == 0): intercept and send verbatim to AI Engineer!
            if (c.id == 0) {
                enqueue_task({WorkerTask::Kind::AskText, "voice", std::string(spoken)});
                return true;
            }
            return false;
        });
    }

    if (sp::live()) {
        ev::on<sp::events::Line>().after([](const sp::events::Line &e, const ev::Context &) {
            if (!sp::radio(e) && !sp::engineer(e))
                return;
            int64_t t = now_ms();
            g_speech_line_id.store(e.id, std::memory_order_relaxed);
            g_speech_started_ms.store(t, std::memory_order_relaxed);
            g_speech_expected_end_ms.store(t + 12000, std::memory_order_relaxed);
            g_speech_active.store(true, std::memory_order_release);
        });
        ev::on<sp::events::Timed>().after([](const sp::events::Timed &e, const ev::Context &) {
            uint32_t cur_id = g_speech_line_id.load(std::memory_order_relaxed);
            if (cur_id != 0 && e.id != cur_id)
                return;
            if (cur_id == 0 && !sp::radio(e) && !sp::engineer(e))
                return;
            if (e.duration_ms > 0) {
                int64_t started = g_speech_started_ms.load(std::memory_order_relaxed);
                int64_t dur = std::clamp<int64_t>(static_cast<int64_t>(e.duration_ms), 500, 20000);
                g_speech_expected_end_ms.store(started + dur + 250, std::memory_order_relaxed);
            }
        });
        ev::on<sp::events::Ended>().after([](const sp::events::Ended &e, const ev::Context &) {
            uint32_t cur_id = g_speech_line_id.load(std::memory_order_relaxed);
            if (cur_id != 0 && e.id != cur_id)
                return;
            if (cur_id == 0 && !sp::radio(e) && !sp::engineer(e))
                return;
            g_speech_active.store(false, std::memory_order_release);
            g_last_speech_end_ms.store(now_ms(), std::memory_order_relaxed);
        });
    }

    if (rd::live()) {
        ev::on<rd::events::Ended>().after([](const rd::events::Ended &e, const ev::Context &) {
            on_radio_line_ended(e);
        });
    }

    if (mfd::available()) {
        ev::on<mfd::events::Row>().after([](const mfd::events::Row &e, const ev::Context &) {
            if (mfd::addon(e) != ADDON_ID || !e.pressed)
                return;
            std::string_view r = mfd::row(e);
            if (r == "ask_setup") {
                enqueue_task({WorkerTask::Kind::AskText, "mfd",
                              "Analyze my current car setup and latest hotlap telemetry. Diagnose balance, tyre temps, slip, and ride height."});
            } else if (r == "ask_pit") {
                enqueue_task({WorkerTask::Kind::AskText, "mfd",
                              "Analyze tyre wear, fuel, safety car status, and weather forecast. Recommend pit window and compound."});
            } else if (r == "ask_pace") {
                enqueue_task({WorkerTask::Kind::AskText, "mfd",
                              "Give me a concise race engineer update on pace, tyre temps, fuel delta, and ERS deployment."});
            }
        });
    }

    if (ev::available()) {
        ev::Result fr = ev::on_frame(&on_game_frame, nullptr, &g_frame_token);
        swofty::log("[ai-engineer] flow-thread MFD executor on_frame -> %s", ev::name(fr));
    }

    if (!g_running.exchange(true)) {
        std::thread(task_worker_loop).detach();
        std::thread(poll_worker_loop).detach();
    }
}

SWOFTY_ADDON()
