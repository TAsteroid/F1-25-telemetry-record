// SPDX-License-Identifier: MIT
#pragma once
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <vector>
#include <swofty/events.hpp>
#include <swofty/live.hpp>

// Radio lines: an addon posts a line of team radio for a driver (text, an optional clip of its own), the core queues
// it and plays the clip, and receivers such as a broadcast overlay show it. The core fires three notify events per
// line on the flow thread: radio.line when the core takes it, radio.line.start when it begins (the clip starts, or at
// once for a line with no clip) and radio.line.end when it stops. The three payloads share one layout. Posting needs
// the core export SwoftyCoreRadio and the events feature; receiving needs radio::live(). On a core without the module
// post() answers Result::off and no event fires, so an addon built against this header also loads there.
//
// Version 2 of the core's table adds three things to a message: clips (up to CLIPS .wavs played back to back as one
// line, with a short crossfade), gain (0 to 4 times the clips' level) and transcript (a driver's words shown in
// subtitles and overlays without taking the radio channel). clips_supported() and transcripts_supported() say whether
// the core has them.

namespace swofty::radio {

inline constexpr size_t TEXT_BYTES = SWOFTY_RADIO_TEXT_BYTES;
inline constexpr size_t AUDIO_BYTES = SWOFTY_RADIO_AUDIO_BYTES;
inline constexpr size_t DRIVER_CHARS = SWOFTY_RADIO_DRIVER_BYTES;
inline constexpr size_t ADDON_CHARS = SWOFTY_RADIO_ADDON_BYTES;
inline constexpr uint8_t NO_CAR = SWOFTY_RADIO_NO_CAR;
inline constexpr uint32_t MIN_MS = SWOFTY_RADIO_MIN_MS;
inline constexpr uint32_t MAX_MS = SWOFTY_RADIO_MAX_MS;
inline constexpr uint32_t ID_BIT = 0x80000000u;
inline constexpr size_t CLIPS = SWOFTY_RADIO_CLIPS;
inline constexpr uint32_t CROSSFADE_MS = SWOFTY_RADIO_CROSSFADE_MS;
inline constexpr float GAIN_MAX = float(SWOFTY_RADIO_GAIN_MAX);
inline constexpr uint8_t FLAG_TRANSCRIPT = 1;

enum class Role : uint8_t { engineer = SWOFTY_RADIO_ENGINEER, driver = SWOFTY_RADIO_DRIVER };

enum class Category : uint8_t { other = SWOFTY_RADIO_OTHER, strategy = SWOFTY_RADIO_STRATEGY, incident = SWOFTY_RADIO_INCIDENT };

enum class Result : uint8_t {
    ok = SWOFTY_RADIO_OK,
    off = SWOFTY_RADIO_OFF,
    no_addon = SWOFTY_RADIO_NO_ADDON,
    bad_text = SWOFTY_RADIO_BAD_TEXT,
    too_long = SWOFTY_RADIO_TOO_LONG,
    bad_audio = SWOFTY_RADIO_BAD_AUDIO,
    bad_speaker = SWOFTY_RADIO_BAD_SPEAKER,
    rate_limited = SWOFTY_RADIO_RATE_LIMITED,
    full = SWOFTY_RADIO_FULL,
    unknown = SWOFTY_RADIO_UNKNOWN,
};

enum class End : uint8_t { finished = 0, cancelled = 1, preempted = 2, expired = 3, lost = 4, dropped = 5 };

inline const char *name(Result r)
{
    switch (r) {
    case Result::ok:
        return "ok";
    case Result::off:
        return "off";
    case Result::no_addon:
        return "no addon";
    case Result::bad_text:
        return "bad text";
    case Result::too_long:
        return "too long";
    case Result::bad_audio:
        return "bad audio";
    case Result::bad_speaker:
        return "bad speaker";
    case Result::rate_limited:
        return "rate limited";
    case Result::full:
        return "full";
    default:
        return "unknown";
    }
}

inline const char *name(End e)
{
    switch (e) {
    case End::finished:
        return "finished";
    case End::cancelled:
        return "cancelled";
    case End::preempted:
        return "preempted";
    case End::expired:
        return "expired";
    case End::dropped:
        return "dropped";
    default:
        return "lost";
    }
}

inline const char *name(Role r) { return r == Role::driver ? "driver" : "engineer"; }

inline const char *name(Category c)
{
    return c == Category::incident ? "incident" : c == Category::strategy ? "strategy" : "other";
}

namespace events {

// id has bit 31 set (ID_BIT), so it never equals the id of a game voice line (speech.line). vehicle is the speaker's
// vehicle id or NO_CAR when the addon named the driver only; driver is the driver reference it gave ("" when none).
// duration_ms is the line's length as the core planned it (the clip's, the addon's, or from the text) in all three
// events. played_ms is the time since radio.line.start on the core's clock (0 in radio.line and radio.line.start).
// reason is set in radio.line.end only. has_audio is 1 when the line has a clip or clips the core is playing (or
// tried to). flags has FLAG_TRANSCRIPT for a transcript line (a driver's words, never audio; 0 from a version 1 core).
struct Line {
    static constexpr const char *point = "radio.line";
    static constexpr uint32_t version = 1;
    uint32_t size, payload_version;
    uint32_t id;
    uint32_t duration_ms;
    uint32_t played_ms;
    uint8_t vehicle;
    Role role;
    Category category;
    uint8_t has_audio;
    End reason;
    uint8_t flags;
    uint8_t reserved[2];
    char addon[ADDON_CHARS];
    char driver[DRIVER_CHARS];
    char text[TEXT_BYTES + 16];
};

struct Started : Line {
    static constexpr const char *point = "radio.line.start";
};

struct Ended : Line {
    static constexpr const char *point = "radio.line.end";
};

}

inline std::string_view text(const events::Line &l)
{
    size_t n = 0;
    while (n < sizeof l.text && l.text[n])
        n++;
    return std::string_view(l.text, n);
}

inline std::string_view driver(const events::Line &l)
{
    size_t n = 0;
    while (n < DRIVER_CHARS && l.driver[n])
        n++;
    return std::string_view(l.driver, n);
}

inline std::string_view addon(const events::Line &l)
{
    size_t n = 0;
    while (n < ADDON_CHARS && l.addon[n])
        n++;
    return std::string_view(l.addon, n);
}

inline bool incident(const events::Line &l) { return l.category == Category::incident; }

// True for a transcript line: a driver's words, shown off the radio channel.
inline bool transcript(const events::Line &l) { return (l.flags & FLAG_TRANSCRIPT) != 0; }

// The vehicle id the line speaks for: its vehicle, else the car whose driver's label the driver reference names
// ("game/<label>" or the bare label, matched on the live state's driver identity). Empty when neither resolves.
inline std::optional<uint32_t> vehicle(const events::Line &l)
{
    if (l.vehicle != NO_CAR)
        return l.vehicle;
    std::string_view ref = driver(l);
    if (ref.empty())
        return std::nullopt;
    std::string_view label = ref;
    if (size_t slash = ref.rfind('/'); slash != std::string_view::npos)
        label = ref.substr(slash + 1);
    for (uint32_t v = 0; v < live::max_cars; v++) {
        auto d = live::car_detail(v);
        if (!d)
            continue;
        auto who = live::driver_identity(*d);
        if (who && !who->label.empty() && who->label == label)
            return v;
    }
    return std::nullopt;
}

namespace detail {

inline std::atomic<const SwoftyRadio *> &override_table()
{
    static std::atomic<const SwoftyRadio *> t{nullptr};
    return t;
}

inline void set_table(const SwoftyRadio *t) { override_table() = t; }

inline const SwoftyRadio *table()
{
    if (auto t = override_table().load())
        return t->version >= 1 ? t : nullptr;
#if defined(_WIN32)
    static std::atomic<const SwoftyRadio *> found{nullptr};
    if (auto t = found.load())
        return t;
    HMODULE core = GetModuleHandleW(L"swofty_core.dll");
    auto get = core ? reinterpret_cast<SwoftyCoreRadioFn>(GetProcAddress(core, "SwoftyCoreRadio")) : nullptr;
    const SwoftyRadio *t = get ? get() : nullptr;
    if (t && t->version < 1)
        t = nullptr;
    found = t;
    return t;
#else
    return nullptr;
#endif
}

}

// What an addon posts. text is required, and one of vehicle and driver should name who speaks. audio is a path of a
// PCM .wav inside the addon's own folder (swofty/addons/<id>/), empty for a text-only line. duration_ms 0 takes the
// clip's length, else a length from the text.
// clips (version 2) are up to CLIPS paths of 16-bit PCM .wavs of one rate and channel count in the addon's folder,
// played back to back as the line's one clip; audio stays empty then. A version 1 core ignores them and shows the
// text only. gain (version 2) multiplies the clips, or audio (16-bit PCM then), from just above 0 to GAIN_MAX before
// the line enters the radio, soft-limited rather than clipped at full scale; 0 plays them as recorded, so mute by
// posting without audio. transcript (version 2) marks what a driver said: no audio and
// no clips, shown for its duration without waiting for or holding up the radio channel; post() answers off for it on
// a version 1 core, where it would queue as a normal line.
struct Message {
    std::string text;
    uint8_t vehicle = NO_CAR;
    std::string driver;
    Role role = Role::engineer;
    Category category = Category::other;
    uint32_t duration_ms = 0;
    std::string audio;
    std::vector<std::string> clips;
    float gain = 1.0f;
    bool transcript = false;
};

struct Posted {
    Result result = Result::off;
    uint32_t id = 0;
    bool ok() const { return result == Result::ok; }
};

// True when this core has the module: the radio table is exported. Posting still answers off while the events feature
// is off for the addon.
inline bool available() { return detail::table() != nullptr; }

// The core's radio table version, 0 without the module.
inline uint32_t version()
{
    auto t = detail::table();
    return t ? t->version : 0;
}

// True when the core plays Message::clips and applies Message::gain.
inline bool clips_supported() { return version() >= 2; }

// True when the core shows Message::transcript lines off the radio channel.
inline bool transcripts_supported() { return version() >= 2; }

// Posts a line (any thread). The line is queued, never played from this call.
inline Posted post(const Message &m)
{
    auto t = detail::table();
    if (!t || !t->post || (m.transcript && t->version < 2))
        return {};
    std::vector<const char *> clips;
    clips.reserve(m.clips.size());
    for (const std::string &c : m.clips)
        clips.push_back(c.c_str());
    SwoftyRadioLine l{};
    l.size = sizeof l;
    l.vehicle = m.vehicle;
    l.role = uint8_t(m.role);
    l.category = uint8_t(m.category);
    l.duration_ms = m.duration_ms;
    l.driver = m.driver.empty() ? nullptr : m.driver.c_str();
    l.text = m.text.c_str();
    l.audio = m.audio.empty() ? nullptr : m.audio.c_str();
    l.clips = clips.empty() ? nullptr : clips.data();
    l.clip_count = uint32_t(clips.size());
    l.gain = m.gain;
    l.flags = m.transcript ? uint32_t(SWOFTY_RADIO_TRANSCRIPT) : 0u;
    Posted out;
    int r = t->post(&l, &out.id);
    out.result = r >= SWOFTY_RADIO_OK && r <= SWOFTY_RADIO_UNKNOWN ? Result(r) : Result::off;
    if (out.result != Result::ok)
        out.id = 0;
    return out;
}

// Cancels a line this addon posted: a queued one never starts, the playing one stops.
inline Result cancel(uint32_t id)
{
    auto t = detail::table();
    if (!t || !t->cancel)
        return Result::off;
    int r = t->cancel(id);
    return r >= SWOFTY_RADIO_OK && r <= SWOFTY_RADIO_UNKNOWN ? Result(r) : Result::off;
}

// How many of this addon's lines are queued or playing.
inline uint32_t pending()
{
    auto t = detail::table();
    return t && t->pending ? t->pending() : 0;
}

// True when the core fires the radio events: a core with the module and the events feature on. A receiver subscribes
// only when this is true.
inline bool live()
{
    auto t = swofty::detail::hooks_table();
    uint32_t v = 0;
    return t && t->live && t->live(events::Line::point, &v) == SWOFTY_ASSET_OK && v >= events::Line::version;
}

}
