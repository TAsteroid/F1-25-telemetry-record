// SPDX-License-Identifier: MIT
#pragma once
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <initializer_list>
#include <string>
#include <string_view>
#include <swofty/events.hpp>
#include <vector>

// Voice lines: the core wraps Game_SpeechSystem_PostLine, the function the game's speech system posts every voice line
// through (the race engineer's radio, the driver's replies, ...), and fires three notify events per line on the flow
// thread: speech.line when the game posts it, speech.line.timed once the audio engine reports its real length, and
// speech.line.end when it stops. The three payloads share one layout. A line's text is the lng_* key
// "lng_subtitle_" + stem (swofty::lang::subtitle in swofty/lang.hpp). Everything needs the feature events on a build
// where the speech line layout is proven (the KB build and Steam 1.0.145); elsewhere live() is false and nothing fires.
//
// An addon can also mute the game's lines by speaker and category (the game retires a muted line as if it had played
// and the core fires speech.line.dropped instead of speech.line), and make the game's speech system say its own lines:
// a speech event with values the game composes as its engineer does, or a list of stems. Both go through the core
// export SwoftyCoreSpeech; on a core without it every call answers Result::off, so an addon built against this header
// also loads there.

namespace swofty::speech {

inline constexpr size_t SPEAKER_CHARS = 32;
inline constexpr size_t STEM_CHARS = 96;

// The line's category byte (the game's play_speech_<speaker>_<type> event picks its type by it). 2 is team radio.
inline constexpr uint8_t CATEGORY_RADIO = 2;

// Why a line ended: finished (the audio engine ended it), recycled (the game reused the line for another one before
// it was seen ending) or lost (the line could no longer be read, the session changed, or it ran past its time).
enum class End : uint8_t { finished = 0, recycled = 1, lost = 2 };

inline const char *name(End e)
{
    switch (e) {
    case End::finished:
        return "finished";
    case End::recycled:
        return "recycled";
    default:
        return "lost";
    }
}

namespace events {

// id is the game's line id, unique while the line lives. speaker is the speech system's speaker name: "engineer1"
// for the race engineer, "drivers" for a driver's reply; speaker_index its index in the speaker table. stem is the
// subtitle key stem ("eng_radiocheck_02"), empty when the line has none. duration_ms is 0 in speech.line, the real
// length in speech.line.timed, and in speech.line.end the length if the audio engine reported one, else 0. played_ms
// is the time since speech.line on the core's clock (0 in speech.line). reason is set in speech.line.end only.
struct Line {
    static constexpr const char *point = "speech.line";
    static constexpr uint32_t version = 1;
    uint32_t size, payload_version;
    uint32_t id;
    uint32_t duration_ms;
    uint32_t played_ms;
    uint32_t speaker_index;
    uint8_t category;
    uint8_t retrigger;
    End reason;
    uint8_t reserved;
    char speaker[SPEAKER_CHARS];
    char stem[STEM_CHARS];
};

struct Timed : Line {
    static constexpr const char *point = "speech.line.timed";
};

struct Ended : Line {
    static constexpr const char *point = "speech.line.end";
};

// A line an addon's mute held back: the game did not play it, showed no subtitle and retired it as if it had played.
// duration_ms and played_ms are 0; reason is finished. No speech.line, speech.line.timed or speech.line.end fires for
// it.
struct Dropped : Line {
    static constexpr const char *point = "speech.line.dropped";
};

}

inline bool radio(const events::Line &l) { return l.category == CATEGORY_RADIO; }

inline std::string_view speaker(const events::Line &l)
{
    size_t n = 0;
    while (n < SPEAKER_CHARS && l.speaker[n])
        n++;
    return std::string_view(l.speaker, n);
}

inline std::string_view stem(const events::Line &l)
{
    size_t n = 0;
    while (n < STEM_CHARS && l.stem[n])
        n++;
    return std::string_view(l.stem, n);
}

// The race engineer speaks as "engineer1" (and any other "engineer..." speaker).
inline bool engineer(const events::Line &l) { return speaker(l).starts_with("engineer"); }

// A driver's radio reply.
inline bool driver(const events::Line &l) { return speaker(l) == "drivers"; }

// "lng_subtitle_" + stem, or empty when the line has no stem.
inline std::string subtitle_key(const events::Line &l)
{
    std::string_view s = stem(l);
    return s.empty() ? std::string() : std::string("lng_subtitle_").append(s);
}

// True when the core fires the speech events in this game: the events feature is on, and the build's speech line
// layout is proven.
inline bool live()
{
    auto t = swofty::detail::hooks_table();
    uint32_t v = 0;
    return t && t->live && t->live(events::Line::point, &v) == SWOFTY_ASSET_OK && v >= events::Line::version;
}

inline constexpr size_t NAME_BYTES = SWOFTY_SPEECH_NAME_BYTES;
inline constexpr size_t PARTS = SWOFTY_SPEECH_PARTS;
inline constexpr size_t VALUES = SWOFTY_SPEECH_VALUES;
inline constexpr size_t MUTES = SWOFTY_SPEECH_MUTES;
inline constexpr uint8_t ANY_CATEGORY = SWOFTY_SPEECH_ANY_CATEGORY;

enum class Result : uint8_t {
    ok = SWOFTY_SPEECH_OK,
    off = SWOFTY_SPEECH_OFF,
    no_addon = SWOFTY_SPEECH_NO_ADDON,
    unknown = SWOFTY_SPEECH_UNKNOWN,
    bad = SWOFTY_SPEECH_BAD,
    full = SWOFTY_SPEECH_FULL,
};

inline const char *name(Result r)
{
    switch (r) {
    case Result::ok:
        return "ok";
    case Result::off:
        return "off";
    case Result::no_addon:
        return "no addon";
    case Result::unknown:
        return "unknown";
    case Result::bad:
        return "bad";
    default:
        return "full";
    }
}

// A value the game's engineer says after an event, in his own fragments: seconds (a gap or a time, 0 to 239.9, to a
// tenth), a lap time (1:00.0 to 3:59.9, in seconds) or a whole number (0 to 59).
struct Value {
    enum class Kind : uint32_t { seconds = SWOFTY_SPEECH_SECONDS, laptime = SWOFTY_SPEECH_LAPTIME, number = SWOFTY_SPEECH_NUMBER };
    Kind kind = Kind::seconds;
    double value = 0;
};

inline Value seconds(double s) { return {Value::Kind::seconds, s}; }
inline Value laptime(double s) { return {Value::Kind::laptime, s}; }
inline Value number(int n) { return {Value::Kind::number, double(n)}; }

// A speech event of the game ("eng_gap_ahd") and the values it takes, said in order after it.
struct Event {
    std::string name;
    std::vector<Value> values;
};

// Stems said back to back as one utterance: a subtitle stem ("eng_time_s_12") or "event#index" ("eng_gap_ahd#2").
struct Stems {
    std::vector<std::string> stems;
};

// id is the game's line id of the first part (speech.line carries it), or 0 while the utterance waits behind another
// line the core says.
struct Said {
    Result result = Result::off;
    uint32_t id = 0;
};

namespace detail {

inline std::atomic<const SwoftySpeech *> &override_table()
{
    static std::atomic<const SwoftySpeech *> t{nullptr};
    return t;
}

inline void set_table(const SwoftySpeech *t) { override_table() = t; }

inline const SwoftySpeech *table()
{
    if (auto t = override_table().load())
        return t->version >= 1 && t->size >= sizeof(SwoftySpeech) ? t : nullptr;
#if defined(_WIN32)
    static std::atomic<const SwoftySpeech *> found{nullptr};
    if (auto t = found.load())
        return t;
    HMODULE core = GetModuleHandleW(L"swofty_core.dll");
    auto get = core ? reinterpret_cast<SwoftyCoreSpeechFn>(GetProcAddress(core, "SwoftyCoreSpeech")) : nullptr;
    const SwoftySpeech *t = get ? get() : nullptr;
    if (t && (t->version < 1 || t->size < sizeof(SwoftySpeech)))
        t = nullptr;
    found = t;
    return t;
#else
    return nullptr;
#endif
}

}

// True when the core has the SwoftyCoreSpeech table. Whether a call works on this build, its result says.
inline bool control_available() { return detail::table() != nullptr; }

// Mutes the game's lines whose speaker starts with `speaker` and whose category is `category` (ANY_CATEGORY: all),
// until unmute() or the game exits. A line this addon or another says through say() is never muted.
inline Result mute(std::string_view speaker, uint8_t category = ANY_CATEGORY)
{
    auto t = detail::table();
    if (!t || !t->mute)
        return Result::off;
    std::string s(speaker);
    return Result(t->mute(s.c_str(), category));
}

inline Result unmute(std::string_view speaker, uint8_t category = ANY_CATEGORY)
{
    auto t = detail::table();
    if (!t || !t->unmute)
        return Result::off;
    std::string s(speaker);
    return Result(t->unmute(s.c_str(), category));
}

// Mutes the lines of one speech event of the game ("eng_radiocheck"), whatever their speaker, until unmute_event() or
// the game exits.
inline Result mute_event(std::string_view event)
{
    auto t = detail::table();
    if (!t || !t->mute_event)
        return Result::off;
    std::string s(event);
    return Result(t->mute_event(s.c_str()));
}

inline Result unmute_event(std::string_view event)
{
    auto t = detail::table();
    if (!t || !t->unmute_event)
        return Result::off;
    std::string s(event);
    return Result(t->unmute_event(s.c_str()));
}

// The game says its event, then the values in its engineer's fragments, as one utterance on the event's speaker, one
// line after another.
inline Said say(const Event &e)
{
    auto t = detail::table();
    if (!t || !t->say_event)
        return {};
    if (e.values.size() > VALUES)
        return {Result::bad, 0};
    SwoftySpeechValue v[VALUES] = {};
    for (size_t i = 0; i < e.values.size(); i++) {
        v[i].kind = uint32_t(e.values[i].kind);
        v[i].value = e.values[i].value;
    }
    Said out;
    out.result = Result(t->say_event(e.name.c_str(), v, uint32_t(e.values.size()), &out.id));
    return out;
}

inline Said say(std::string_view event, std::initializer_list<Value> values = {})
{
    return say(Event{std::string(event), std::vector<Value>(values)});
}

// The game says these stems back to back as one utterance.
inline Said say(const Stems &s)
{
    auto t = detail::table();
    if (!t || !t->say_stems)
        return {};
    if (s.stems.empty() || s.stems.size() > PARTS)
        return {Result::bad, 0};
    const char *p[PARTS] = {};
    for (size_t i = 0; i < s.stems.size(); i++)
        p[i] = s.stems[i].c_str();
    Said out;
    out.result = Result(t->say_stems(p, uint32_t(s.stems.size()), &out.id));
    return out;
}

// The game's loaded speech events hold this event / a variant with this stem (or this event#index).
inline bool has_event(std::string_view name)
{
    auto t = detail::table();
    std::string s(name);
    return t && t->has_event && t->has_event(s.c_str()) == 1;
}

inline bool has_stem(std::string_view stem)
{
    auto t = detail::table();
    std::string s(stem);
    return t && t->has_stem && t->has_stem(s.c_str()) == 1;
}

}
