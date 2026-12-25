#pragma once

// Pure logic for session actions (fork / restart / stop / resume /
// rename / archive / restore-archived) and host terminal-palette
// parsing, kept free of Qt so it can be unit-tested
// (tests/session_actions_logic_test.cpp). The widget side lives in
// app/main.cpp; the wire side in core/src/lib.rs (companion) and
// core/src/local.rs (local runnerd).
//
// Protocol facts behind the rules:
// - Companion ActionRequest has fork/restart/stop/resume/rename/
//   archive (target kind tab|session|mission) but NO unarchive and
//   no archived-session listing: archived restore is local-only
//   (session_list_archived + session_unarchive on the daemon).
// - Fork/restart are agent-conversation operations; shells have no
//   conversation to fork, so they never offer them.
// - Archiving a mission member is not a session operation (that is
//   crew editing: removeMissionRole), so members don't offer it.
#include <array>
#include <cstdint>
#include <string>

namespace session_actions_logic {

struct SessionFacts {
    std::string kind;   // chat | agent | shell
    std::string status; // working|starting|needsYou|idle|stopped|error
    bool archived = false;
    bool missionMember = false;
    bool hasTab = false;  // direct tab session (archive/rename target)
    bool localHost = false;
    // Host-reported forkability when known (local entry `forkable`);
    // companion sessions don't carry it, so default to offering
    // fork and let the host error surface if it cannot.
    bool forkable = true;
};

struct Actions {
    bool resume = false;   // stopped -> resume
    bool fork = false;
    bool restart = false;
    bool stop = false;
    bool rename = false;
    bool archive = false;  // delete （归档） direct tab chat
    bool restoreArchived = false;
    bool deleteArchived = false; // permanent, local only
    // Destructive confirmations: stop always (kills the running
    // process); restart only while something is in flight.
    bool confirmStop = false;
    bool confirmRestart = false;
};

inline bool isShell(const SessionFacts &f) { return f.kind == "shell"; }
inline bool isLive(const SessionFacts &f) {
    return f.status == "working" || f.status == "starting" ||
           f.status == "needsYou" || f.status == "idle" ||
           f.status == "error";
}

inline Actions availableActions(const SessionFacts &f) {
    Actions a;
    if (f.archived) {
        // Only the local daemon can list + unarchive; companion
        // hosts never surface archived sessions at all.
        a.restoreArchived = f.localHost;
        // Daemon session_delete only deletes archived direct
        // rows; companion/delegate remote has no delete action.
        a.deleteArchived = f.localHost;
        return a;
    }
    a.resume = f.status == "stopped";
    a.fork = !isShell(f) && f.forkable;
    a.restart = !isShell(f);
    a.stop = isLive(f);
    a.confirmStop = a.stop;
    a.confirmRestart = a.restart && f.status != "stopped" &&
                       f.status != "idle";
    a.rename = true; // tab target, else session target
    a.archive = f.hasTab && !f.missionMember;
    return a;
}

// ---- host terminal palette (Overview.terminalPalette) ----
// Wire shape: {background:[r,g,b], foreground, cursor,
// cursorAccent, selection, ansi:[[r,g,b] x16]}. Tolerant: any
// missing/malformed component rejects the whole palette so the
// caller falls back to the built-in Rosé Pine Dawn instead of
// mixing half a host palette with defaults.
struct Rgb {
    uint8_t r = 0, g = 0, b = 0;
    bool operator==(const Rgb &o) const {
        return r == o.r && g == o.g && b == o.b;
    }
    bool operator!=(const Rgb &o) const { return !(*this == o); }
};

struct Palette {
    bool valid = false;
    Rgb background, foreground, cursor, cursorAccent, selection;
    std::array<Rgb, 16> ansi{};
    bool operator==(const Palette &o) const {
        return valid == o.valid && background == o.background &&
               foreground == o.foreground && cursor == o.cursor &&
               cursorAccent == o.cursorAccent &&
               selection == o.selection && ansi == o.ansi;
    }
    bool operator!=(const Palette &o) const { return !(*this == o); }
    // Relative luminance of the background: drives the terminal
    // color-scheme report (OSC 997 / DSR) so programs pick a
    // matching light/dark variant.
    bool isDark() const {
        auto lin = [](uint8_t v) {
            double s = v / 255.0;
            return s <= 0.03928 ? s / 12.92
                                : ((s + 0.055) / 1.055) *
                                      ((s + 0.055) / 1.055);
        };
        double lum = 0.2126 * lin(background.r) +
                     0.7152 * lin(background.g) +
                     0.0722 * lin(background.b);
        return lum < 0.18;
    }
};

// Brand cursor colours (boss: cursor default = brand colour,
// light/dark variants). Logo gradient ends: light #d97706 on
// the pale Dawn background, dark #f59e0b (brightest logo stop)
// on One Half Dark #40434B. This overrides the dark palette's
// former cursor #C678DD from boss's Windows Terminal config;
// ANSI magenta stays #C678DD, only the cursor changes.
inline Rgb brandCursor(bool dark) {
    return dark ? Rgb{0xf5, 0x9e, 0x0b} : Rgb{0xd9, 0x77, 0x06};
}

// Rosé Pine Dawn (upstream Runner Light terminal palette):
// written to the local daemon when the theme flips to light
// (boss ruling: theme switch syncs daemon palette), and the
// built-in fallback when a host sends no palette.
inline Palette lightPalette() {
    Palette p;
    p.valid = true;
    p.background = {0xf5, 0xf1, 0xeb};
    p.foreground = {0x57, 0x52, 0x79};
    p.cursor = brandCursor(false);
    p.cursorAccent = {0xf5, 0xf1, 0xeb};
    p.selection = {0xdf, 0xda, 0xd9};
    p.ansi = {Rgb{0xf2,0xe9,0xe1}, Rgb{0xb4,0x63,0x7a},
              Rgb{0x28,0x69,0x83}, Rgb{0xea,0x9d,0x34},
              Rgb{0x56,0x94,0x9f}, Rgb{0x90,0x7a,0xa9},
              Rgb{0xd7,0x82,0x7e}, Rgb{0x57,0x52,0x79},
              Rgb{0x98,0x93,0xa5}, Rgb{0xb4,0x63,0x7a},
              Rgb{0x28,0x69,0x83}, Rgb{0xea,0x9d,0x34},
              Rgb{0x56,0x94,0x9f}, Rgb{0x90,0x7a,0xa9},
              Rgb{0xd7,0x82,0x7e}, Rgb{0x57,0x52,0x79}};
    return p;
}

// One Half Dark with boss's Windows Terminal background/
// tabColor #40434B (v0.23.14); cursor is brand amber
// #f59e0b, overriding WT's #C678DD (boss ruling).
// Black/bright-black lifted from stock One Half (#282c34 /
// #5a6374): on boss's lighter #40434B they sank below readable
// contrast -- PSReadLine paints parameters/prediction in
// bright black, so a typed `git remote -v` lost "remote".
inline Palette oneHalfDarkPalette() {
    Palette p;
    p.valid = true;
    p.background = {0x40, 0x43, 0x4b};
    p.foreground = {0xdc, 0xdf, 0xe4};
    p.cursor = brandCursor(true);
    p.cursorAccent = {0x40, 0x43, 0x4b};
    p.selection = {0x47, 0x4e, 0x5d};
    p.ansi = {Rgb{0x3a,0x3f,0x4b}, Rgb{0xe0,0x6c,0x75},
              Rgb{0x98,0xc3,0x79}, Rgb{0xe5,0xc0,0x7b},
              Rgb{0x61,0xaf,0xef}, Rgb{0xc6,0x78,0xdd},
              Rgb{0x56,0xb6,0xc2}, Rgb{0xdc,0xdf,0xe4},
              Rgb{0x8a,0x93,0xa5}, Rgb{0xe0,0x6c,0x75},
              Rgb{0x98,0xc3,0x79}, Rgb{0xe5,0xc0,0x7b},
              Rgb{0x61,0xaf,0xef}, Rgb{0xc6,0x78,0xdd},
              Rgb{0x56,0xb6,0xc2}, Rgb{0xdc,0xdf,0xe4}};
    return p;
}

// Validate one [r,g,b] triple given as three ints; -1 = malformed.
inline bool parseRgb(const int (&v)[3], Rgb *out) {
    for (int c : v)
        if (c < 0 || c > 255) return false;
    *out = Rgb{uint8_t(v[0]), uint8_t(v[1]), uint8_t(v[2])};
    return true;
}

}  // namespace session_actions_logic
