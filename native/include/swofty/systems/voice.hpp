// SPDX-License-Identifier: MIT
#pragma once
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <string>
#include <string_view>
#include <swofty/events.hpp>
#include <vector>

// Voice commands: the game keeps its own voice commands (the Talk binding, the voice panel on the MFD, the engineer's
// answers) and an addon takes the place of the game's speech recogniser. The recogniser hears when the game opens and
// closes its listening window and hands back the text it heard; the core runs the game's own path for a command of
// the game's active list and fires voice.command for any other text. Any addon may follow voice.listen, handle
// voice.command and run one of the game's commands with no speech (run). Needs the core export SwoftyCoreVoice and the
// events feature. On a core without the module every call answers Result::off and no event fires, so an addon built
// against this header also loads there.

namespace swofty::voice {

inline constexpr size_t TEXT_BYTES = SWOFTY_VOICE_TEXT_BYTES;
inline constexpr size_t PHRASE_BYTES = SWOFTY_VOICE_PHRASE_BYTES;
inline constexpr size_t ADDON_CHARS = SWOFTY_VOICE_ADDON_BYTES;
inline constexpr uint32_t COMMANDS = SWOFTY_VOICE_COMMANDS;
inline constexpr uint32_t ID_BIT = SWOFTY_VOICE_ID_BIT;

enum class Result : uint8_t {
    ok = SWOFTY_VOICE_OK,
    off = SWOFTY_VOICE_OFF,
    no_addon = SWOFTY_VOICE_NO_ADDON,
    taken = SWOFTY_VOICE_TAKEN,
    late = SWOFTY_VOICE_LATE,
    not_recogniser = SWOFTY_VOICE_NOT_RECOGNISER,
    bad_text = SWOFTY_VOICE_BAD_TEXT,
    full = SWOFTY_VOICE_FULL,
    too_small = SWOFTY_VOICE_TOO_SMALL,
    not_active = SWOFTY_VOICE_NOT_ACTIVE,
};

enum class State : uint8_t {
    off = SWOFTY_VOICE_STATE_OFF,
    game = SWOFTY_VOICE_STATE_GAME,
    waiting = SWOFTY_VOICE_STATE_WAITING,
    idle = SWOFTY_VOICE_STATE_IDLE,
    listening = SWOFTY_VOICE_STATE_LISTENING,
};

inline const char *name(Result r)
{
    switch (r) {
    case Result::ok:
        return "ok";
    case Result::no_addon:
        return "no addon";
    case Result::taken:
        return "taken";
    case Result::late:
        return "late";
    case Result::not_recogniser:
        return "not the recogniser";
    case Result::bad_text:
        return "bad text";
    case Result::full:
        return "full";
    case Result::too_small:
        return "too small";
    case Result::not_active:
        return "not active";
    default:
        return "off";
    }
}

inline const char *name(State s)
{
    switch (s) {
    case State::game:
        return "game";
    case State::waiting:
        return "waiting";
    case State::idle:
        return "idle";
    case State::listening:
        return "listening";
    default:
        return "off";
    }
}

namespace events {

// The game opened (on 1) or closed (on 0) its listening window. Fired on the flow thread, a frame after the
// recogniser's listen callback.
struct Listen {
    static constexpr const char *point = "voice.listen";
    static constexpr uint32_t version = 1;
    uint32_t size, payload_version;
    uint8_t on;
    uint8_t reserved[3];
};

// Text the recogniser heard that is no command of the game's active list. id is the addon command it matches (with
// addon its owner), or 0 for free text. A replace handler that acts on it returns true: the voice panel then shows it
// as recognised. When no handler does, the panel shows it as not recognised and the engineer asks to say it again.
struct Command {
    static constexpr const char *point = "voice.command";
    static constexpr uint32_t version = 1;
    uint32_t size, payload_version;
    uint32_t id;
    float confidence;
    char addon[ADDON_CHARS];
    char text[TEXT_BYTES + 16];
};

}

inline std::string_view text(const events::Command &c)
{
    size_t n = 0;
    while (n < sizeof c.text && c.text[n])
        n++;
    return std::string_view(c.text, n);
}

inline std::string_view addon(const events::Command &c)
{
    size_t n = 0;
    while (n < ADDON_CHARS && c.addon[n])
        n++;
    return std::string_view(c.addon, n);
}

namespace detail {

inline std::atomic<const SwoftyVoice *> &override_table()
{
    static std::atomic<const SwoftyVoice *> t{nullptr};
    return t;
}

inline void set_table(const SwoftyVoice *t) { override_table() = t; }

inline const SwoftyVoice *table()
{
    if (auto t = override_table().load())
        return t->version >= 1 ? t : nullptr;
#if defined(_WIN32)
    static std::atomic<const SwoftyVoice *> found{nullptr};
    if (auto t = found.load())
        return t;
    HMODULE core = GetModuleHandleW(L"swofty_core.dll");
    auto get = core ? reinterpret_cast<SwoftyCoreVoiceFn>(GetProcAddress(core, "SwoftyCoreVoice")) : nullptr;
    const SwoftyVoice *t = get ? get() : nullptr;
    if (t && t->version < 1)
        t = nullptr;
    found = t;
    return t;
#else
    return nullptr;
#endif
}

inline Result result(int r) { return r >= SWOFTY_VOICE_OK && r <= SWOFTY_VOICE_NOT_ACTIVE ? Result(r) : Result::off; }

}

// True when this core has the module: the voice table is exported.
inline bool available() { return detail::table() != nullptr; }

// Makes this addon the game's recogniser (call from SwoftyAddonInit or SWOFTY_ON_LOAD). listen(user, 1) runs when the
// game opens its listening window and listen(user, 0) when it closes it, on the game's thread: return at once.
inline Result recognise(SwoftyVoiceListenFn listen, void *user = nullptr)
{
    auto t = detail::table();
    if (!t || !t->recognise)
        return Result::off;
    SwoftyVoiceRecogniser r{};
    r.size = sizeof r;
    r.user = user;
    r.listen = listen;
    return detail::result(t->recognise(listen ? &r : nullptr));
}

inline Result withdraw()
{
    auto t = detail::table();
    return t && t->recognise ? detail::result(t->recognise(nullptr)) : Result::off;
}

// What was said in the window (any thread). Empty text means nothing was understood.
inline Result heard(std::string_view text, float confidence = 1.0f)
{
    auto t = detail::table();
    if (!t || !t->heard)
        return Result::off;
    std::string s(text);
    return detail::result(t->heard(s.c_str(), confidence));
}

// The commands a recogniser should expect: the game's active list, then every addon command.
inline std::vector<std::string> commands()
{
    std::vector<std::string> out;
    auto t = detail::table();
    if (!t || !t->commands)
        return out;
    size_t len = 0;
    std::string buf(1024, '\0');
    int r = t->commands(buf.data(), buf.size(), &len);
    if (r == SWOFTY_VOICE_TOO_SMALL) {
        buf.assign(len + 1, '\0');
        r = t->commands(buf.data(), buf.size(), &len);
    }
    if (r != SWOFTY_VOICE_OK)
        return out;
    std::string_view all(buf.data(), len < buf.size() ? len : buf.size());
    while (!all.empty()) {
        size_t nl = all.find('\n');
        std::string_view line = all.substr(0, nl);
        if (!line.empty())
            out.emplace_back(line);
        if (nl == std::string_view::npos)
            break;
        all.remove_prefix(nl + 1);
    }
    return out;
}

struct Added {
    Result result = Result::off;
    uint32_t id = 0;
    bool ok() const { return result == Result::ok; }
};

// A command of this addon; voice.command carries its id when the text matches the phrase.
inline Added add(std::string_view phrase)
{
    auto t = detail::table();
    if (!t || !t->add)
        return {};
    std::string s(phrase);
    Added out;
    out.result = detail::result(t->add(s.c_str(), &out.id));
    if (!out.ok())
        out.id = 0;
    return out;
}

inline State state()
{
    auto t = detail::table();
    int s = t && t->state ? t->state() : SWOFTY_VOICE_STATE_OFF;
    return s >= SWOFTY_VOICE_STATE_OFF && s <= SWOFTY_VOICE_STATE_LISTENING ? State(s) : State::off;
}

// Runs a command of the game's active list as if the player had said it (any thread): the keyword's name as the
// game's speech_recognition.xml spells it ("Box", the same in every language) or its phrase in the speech language.
// ok: the game takes it on its next speech update as a spoken one. not_active: no speech recognition, or no such
// enabled command in the active list right now.
inline Result run(std::string_view command)
{
    auto t = detail::table();
    if (!t || t->size < offsetof(SwoftyVoice, run) + sizeof t->run || !t->run)
        return Result::off;
    std::string s(command);
    return detail::result(t->run(s.c_str()));
}

// True when the core fires the voice events: a core with the module and the events feature on.
inline bool live()
{
    auto t = swofty::detail::hooks_table();
    uint32_t v = 0;
    return t && t->live && t->live(events::Command::point, &v) == SWOFTY_ASSET_OK && v >= events::Command::version;
}

}
