// SPDX-License-Identifier: MIT
// In-game Swofty Engine Plugin for F1 25 AI Engineer Telemetry.
// Bridges F1 25's native voice recogniser, MFD quick actions, and team radio channel
// with the companion Rust Launcher Helper (127.0.0.1:20779).

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <winhttp.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <swofty/events.hpp>
#include <swofty/json.hpp>
#include <swofty/mfd.hpp>
#include <swofty/mixin.hpp>
#include <swofty/systems/radio.hpp>
#include <swofty/systems/voice.hpp>

namespace ev = swofty::events;
namespace mfd = swofty::hud::mfd;
namespace rd = swofty::radio;
namespace vc = swofty::voice;

SWOFTY_SETTING(bool, enable_voice_takeover, true);
SWOFTY_SETTING(bool, enable_radio_playback, true);

namespace {

constexpr const char *ADDON_ID = "tasteroid.ai-engineer-telemetry";
constexpr uint16_t DEFAULT_API_PORT = 20779;

struct WorkerTask {
    enum class Kind { ListenStart, ListenStop, AskText };
    Kind kind;
    std::string source;
    std::string text;
};

std::mutex g_mu;
std::condition_variable g_cv;
std::deque<WorkerTask> g_tasks;
std::atomic<bool> g_running{false};
std::atomic<bool> g_voice_armed{false};
std::atomic<uint16_t> g_api_port{DEFAULT_API_PORT};
std::filesystem::path g_addon_dir;
uint32_t g_cmd_setup_id = 0;
uint32_t g_cmd_pit_id = 0;
uint32_t g_cmd_pace_id = 0;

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

    // Truncate cleanly on UTF-8 character boundary within SWOFTY_RADIO_TEXT_BYTES (240).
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
    HINTERNET hSession = WinHttpOpen(L"F1-AI-Engineer-Radio/0.2", WINHTTP_ACCESS_TYPE_NO_PROXY,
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

void prune_old_radio_clips(const std::filesystem::path &radio_dir)
{
    std::error_code ec;
    std::vector<std::filesystem::directory_entry> wavs;
    for (const auto &entry : std::filesystem::directory_iterator(radio_dir, ec)) {
        if (entry.is_regular_file(ec) && entry.path().extension() == ".wav") {
            wavs.push_back(entry);
        }
    }
    if (wavs.size() <= 8)
        return;
    std::sort(wavs.begin(), wavs.end(), [&](const auto &a, const auto &b) {
        return a.last_write_time(ec) < b.last_write_time(ec);
    });
    for (size_t i = 0; i + 8 < wavs.size(); ++i) {
        std::filesystem::remove(wavs[i].path(), ec);
    }
}

void enqueue_task(WorkerTask task)
{
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (g_tasks.size() < 32) {
            g_tasks.push_back(std::move(task));
        }
    }
    g_cv.notify_one();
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
        // Stopping mic and transcribing via STT can take a few seconds.
        HttpResponse resp = localhost_http(L"POST", L"/api/v1/radio/listen", R"({"listening":false})", 15000);
        if (resp.status == 200 && !resp.body.empty()) {
            swofty::json::Error err;
            auto val = swofty::json::parse(resp.body, &err);
            if (err.ok() && val.is_object()) {
                std::string_view heard = val["heard_text"].as_string("");
                vc::heard(heard, heard.empty() ? 0.0f : 1.0f);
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
    }
}

void poll_outbound_radio()
{
    if (!enable_radio_playback.get())
        return;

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
    std::string run_cmd(val["run_game_command"].as_string(""));

    std::string rel_audio;
    if (has_audio && !id_str.empty() && !g_addon_dir.empty()) {
        std::wstring clip_path = L"/api/v1/radio/clip/" + std::wstring(id_str.begin(), id_str.end());
        HttpResponse wav = localhost_http(L"GET", clip_path, "", 4000);
        if (wav.status == 200 && wav.body.size() > 44) {
            std::error_code ec;
            auto radio_dir = g_addon_dir / "radio";
            std::filesystem::create_directories(radio_dir, ec);
            std::string fname = "reply_" + id_str + ".wav";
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

    if (!text.empty() && rd::available()) {
        rd::Message msg;
        msg.text = text;
        msg.vehicle = static_cast<uint8_t>(vehicle_idx >= 0 && vehicle_idx <= 21 ? vehicle_idx : 0);
        msg.role = rd::Role::engineer;
        msg.category = rd::Category::strategy;
        msg.audio = rel_audio;
        rd::Posted posted = rd::post(msg);
        if (!posted.ok()) {
            swofty::log("[ai-engineer] radio post failed: %s", rd::name(posted.result));
        }
    }

    if (!run_cmd.empty() && vc::available()) {
        vc::Result r = vc::run(run_cmd);
        swofty::log("[ai-engineer] vc::run('%s') -> %s", run_cmd.c_str(), vc::name(r));
    }
}

void worker_loop()
{
    auto last_hb = std::chrono::steady_clock::now() - std::chrono::seconds(10);
    auto last_poll = std::chrono::steady_clock::now();

    while (g_running.load()) {
        WorkerTask next;
        bool has_task = false;
        {
            std::unique_lock<std::mutex> lock(g_mu);
            g_cv.wait_for(lock, std::chrono::milliseconds(250), [] {
                return !g_tasks.empty() || !g_running.load();
            });
            if (!g_running.load())
                break;
            if (!g_tasks.empty()) {
                next = std::move(g_tasks.front());
                g_tasks.pop_front();
                has_task = true;
            }
        }

        if (has_task) {
            process_task(next);
            continue;
        }

        auto now = std::chrono::steady_clock::now();
        if (now - last_hb >= std::chrono::seconds(4)) {
            last_hb = now;
            g_api_port.store(resolve_api_port());
            std::string hb = std::string(R"({"dll_version":"0.2.0","voice_armed":)") +
                             (g_voice_armed.load() ? "true" : "false") + R"(,"radio_available":)" +
                             (rd::available() ? "true" : "false") + R"(,"mfd_available":)" +
                             (mfd::available() ? "true" : "false") + "}";
            localhost_http(L"POST", L"/api/v1/radio/heartbeat", hb, 1000);
        }

        if (now - last_poll >= std::chrono::milliseconds(400)) {
            last_poll = now;
            poll_outbound_radio();
        }
    }
}

} // namespace

SWOFTY_ON_LOAD
{
    g_addon_dir = detect_addon_dir();
    g_api_port.store(resolve_api_port());

    swofty::log("[ai-engineer] native radio bridge v0.2.0 loading (port=%u)",
                static_cast<unsigned>(g_api_port.load()));

    if (enable_voice_takeover.get() && vc::available()) {
        vc::Result r = vc::recognise(&on_voice_listen, nullptr);
        if (r == vc::Result::ok) {
            g_voice_armed.store(true);
            g_cmd_setup_id = vc::add("Ask AI setup").id;
            g_cmd_pit_id = vc::add("Ask AI pit strategy").id;
            g_cmd_pace_id = vc::add("Ask AI pace check").id;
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

    if (!g_running.exchange(true)) {
        std::thread(worker_loop).detach();
    }
}

SWOFTY_ADDON()
