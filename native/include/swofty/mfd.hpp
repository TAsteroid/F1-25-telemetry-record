// SPDX-License-Identifier: MIT
#pragma once
#if defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#endif
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>

#include <swofty/events.hpp>

// The addon's own rows on the race MFD (manifest hud.mfd_rows): read the value the player picked, hear every change,
// and drive a row's value, text and colour. Reaches the core through the SwoftyCoreMfd export, so an addon built
// against this header also loads on an older core (available() is false there and every call answers off).
//
//   swofty::events::on<swofty::hud::mfd::events::Row>().after([](auto &e) {
//       if (swofty::hud::mfd::addon(e) == "my.addon" && swofty::hud::mfd::row(e) == "engine_map") ...
//   });
//   swofty::hud::mfd::set_value("traffic", 2);
//   swofty::hud::mfd::set_tone("traffic", swofty::hud::mfd::Tone::red);
//   swofty::hud::mfd::set_pit_info("PITTING INTO TRAFFIC", "HIGH", swofty::hud::mfd::Tone::red);

namespace swofty::hud::mfd {

inline constexpr size_t ROW_CHARS = SWOFTY_MFD_ROW_BYTES;
inline constexpr size_t ADDON_CHARS = SWOFTY_MFD_ADDON_BYTES;
inline constexpr size_t TEXT_BYTES = SWOFTY_MFD_TEXT_BYTES - 1;
inline constexpr size_t LABEL_BYTES = SWOFTY_MFD_LABEL_BYTES - 1;

enum class Tone : uint32_t {
    white = SWOFTY_MFD_TONE_WHITE,
    green = SWOFTY_MFD_TONE_GREEN,
    amber = SWOFTY_MFD_TONE_AMBER,
    red = SWOFTY_MFD_TONE_RED,
};

enum class Result : int {
    ok = SWOFTY_MFD_OK,
    no_row = SWOFTY_MFD_NO_ROW,
    bad_value = SWOFTY_MFD_BAD_VALUE,
    off = SWOFTY_MFD_OFF,
};

inline const char *name(Result r)
{
    switch (r) {
    case Result::ok:
        return "ok";
    case Result::no_row:
        return "no row";
    case Result::bad_value:
        return "bad value";
    default:
        return "off";
    }
}

namespace events {

// The player changed one of an addon's rows with the MFD's left or right: old_index and new_index are the values
// before and after. pressed is 1 for an action row (one value), whose index stays 0. set_value fires nothing.
struct Row {
    static constexpr const char *point = "hud.mfd.row";
    static constexpr uint32_t version = 1;
    uint32_t size, payload_version;
    uint32_t old_index;
    uint32_t new_index;
    uint8_t pressed;
    uint8_t right;
    uint8_t reserved[2];
    char addon[ADDON_CHARS];
    char row[ROW_CHARS + 3];
};

}

inline std::string_view addon(const events::Row &e)
{
    size_t n = 0;
    while (n < ADDON_CHARS && e.addon[n])
        n++;
    return std::string_view(e.addon, n);
}

inline std::string_view row(const events::Row &e)
{
    size_t n = 0;
    while (n < sizeof e.row && e.row[n])
        n++;
    return std::string_view(e.row, n);
}

namespace detail {

inline std::atomic<const SwoftyMfd *> &override_table()
{
    static std::atomic<const SwoftyMfd *> t{nullptr};
    return t;
}

inline void set_table(const SwoftyMfd *t) { override_table().store(t, std::memory_order_release); }

inline bool fits(const SwoftyMfd *t) { return t && t->version >= 1 && t->size >= sizeof(SwoftyMfd); }

inline const SwoftyMfd *table()
{
    if (auto *t = override_table().load(std::memory_order_acquire))
        return fits(t) ? t : nullptr;
#if defined(_WIN32)
    static std::atomic<const SwoftyMfd *> found{nullptr};
    static std::atomic<bool> looked{false};
    if (looked.load(std::memory_order_acquire))
        return found.load(std::memory_order_acquire);
    HMODULE core = GetModuleHandleW(L"swofty_core.dll");
    if (!core)
        return nullptr;
    auto get = reinterpret_cast<SwoftyCoreMfdFn>(reinterpret_cast<void *>(GetProcAddress(core, "SwoftyCoreMfd")));
    const SwoftyMfd *t = get ? get() : nullptr;
    found.store(fits(t) ? t : nullptr, std::memory_order_release);
    looked.store(true, std::memory_order_release);
    return found.load(std::memory_order_acquire);
#else
    return nullptr;
#endif
}

inline Result result(int r) { return r >= SWOFTY_MFD_OK && r <= SWOFTY_MFD_OFF ? Result(r) : Result::off; }

}

// True when this core exports the MFD rows table.
inline bool available() { return detail::table() != nullptr; }

// The row's current value index; empty when the addon has no such row on the MFD this launch, or on an older core.
inline std::optional<uint32_t> value(std::string_view row_id)
{
    auto *t = detail::table();
    if (!t || !t->value)
        return std::nullopt;
    std::string id(row_id);
    uint32_t index = 0;
    if (t->value(id.c_str(), &index) != SWOFTY_MFD_OK)
        return std::nullopt;
    return index;
}

// Moves the row to that value; it fires no hud.mfd.row.
inline Result set_value(std::string_view row_id, uint32_t index)
{
    auto *t = detail::table();
    if (!t || !t->set_value)
        return Result::off;
    std::string id(row_id);
    return detail::result(t->set_value(id.c_str(), index));
}

// Shows text in place of the value's own until the value changes; empty goes back to the value's text.
inline Result set_text(std::string_view row_id, std::string_view text)
{
    auto *t = detail::table();
    if (!t || !t->set_text)
        return Result::off;
    std::string id(row_id), s(text);
    return detail::result(t->set_text(id.c_str(), s.c_str()));
}

inline Result set_tone(std::string_view row_id, Tone tone)
{
    auto *t = detail::table();
    if (!t || !t->set_tone)
        return Result::off;
    std::string id(row_id);
    return detail::result(t->set_tone(id.c_str(), uint32_t(tone)));
}

// The pit graphics' info line (manifest hud.pit_info): label over value, the value in tone, on the pit window graphic
// and the pit lane timer. An empty label hides it.
inline Result set_pit_info(std::string_view label, std::string_view value, Tone tone = Tone::white)
{
    auto *t = detail::table();
    if (!t || !t->set_pit_info)
        return Result::off;
    std::string l(label), v(value);
    return detail::result(t->set_pit_info(l.c_str(), v.c_str(), uint32_t(tone)));
}

inline Result clear_pit_info() { return set_pit_info({}, {}); }

}
