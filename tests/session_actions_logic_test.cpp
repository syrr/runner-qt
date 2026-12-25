// Session-action availability + host palette validation.
#include <cmath>
#include <cstdio>

#include "session_actions_logic.h"

using namespace session_actions_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #cond);  \
            ++failures;                                                 \
        }                                                               \
    } while (0)

static SessionFacts facts(const char *kind, const char *status) {
    SessionFacts f;
    f.kind = kind;
    f.status = status;
    f.hasTab = true;
    return f;
}

int main() {
    // Direct chat, working: fork/restart/stop, confirms on.
    Actions a = availableActions(facts("chat", "working"));
    CHECK(a.fork && a.restart && a.stop && a.rename && a.archive);
    CHECK(!a.resume && !a.restoreArchived);
    CHECK(a.confirmStop && a.confirmRestart);

    // Idle chat: restart needs no confirm, stop still does.
    a = availableActions(facts("chat", "idle"));
    CHECK(a.stop && a.confirmStop && !a.confirmRestart);

    // Stopped chat: resume instead of stop.
    a = availableActions(facts("chat", "stopped"));
    CHECK(a.resume && !a.stop && a.fork && a.restart);

    // Shell: no fork/restart ever; stop while live.
    a = availableActions(facts("shell", "working"));
    CHECK(!a.fork && !a.restart && a.stop);
    a = availableActions(facts("shell", "stopped"));
    CHECK(a.resume && !a.stop);

    // Host says not forkable (local entry): fork hidden only.
    SessionFacts f = facts("chat", "idle");
    f.forkable = false;
    a = availableActions(f);
    CHECK(!a.fork && a.restart);

    // Mission member: no archive (crew editing), rest available.
    f = facts("agent", "needsYou");
    f.missionMember = true;
    f.hasTab = false;
    a = availableActions(f);
    CHECK(!a.archive && a.fork && a.restart && a.stop && a.rename);
    CHECK(a.confirmRestart);

    // Archived: restore only, and only on the local host
    // (companion protocol has no unarchive/archived listing).
    f = facts("chat", "stopped");
    f.archived = true;
    f.localHost = true;
    a = availableActions(f);
    CHECK(a.restoreArchived && a.deleteArchived && !a.fork && !a.resume && !a.rename);
    f.localHost = false;
    a = availableActions(f);
    CHECK(!a.restoreArchived && !a.deleteArchived);

    // Palette validation: exact triples only.
    Rgb rgb;
    const int good[3] = {30, 30, 30};
    CHECK(parseRgb(good, &rgb) && rgb.r == 30);
    const int bad[3] = {256, 0, 0};
    CHECK(!parseRgb(bad, &rgb));
    const int neg[3] = {-1, 0, 0};
    CHECK(!parseRgb(neg, &rgb));

    // Dark/light detection from background luminance.
    Palette dark;
    dark.valid = true;
    dark.background = {30, 30, 30};
    CHECK(dark.isDark());
    Palette light;
    light.valid = true;
    light.background = {245, 241, 235}; // Rosé Pine Dawn bg
    CHECK(!light.isDark());
    CHECK(dark != light);
    Palette dark2 = dark;
    CHECK(dark == dark2);
    dark2.ansi[0] = {1, 2, 3};
    CHECK(dark != dark2);

    // One Half Dark (boss WT background #40434B; cursor is
    // brand amber #f59e0b, overriding WT #C678DD).
    Palette ohd = oneHalfDarkPalette();
    CHECK(ohd.valid && ohd.isDark());
    CHECK(ohd.background == (Rgb{0x40, 0x43, 0x4b}));
    CHECK(ohd.cursor == (Rgb{0xf5, 0x9e, 0x0b}));
    CHECK(ohd.ansi[5] == (Rgb{0xc6, 0x78, 0xdd})); // magenta kept
    CHECK(ohd.ansi[2] == (Rgb{0x98, 0xc3, 0x79}));
    // Bright black lifted for #40434B: PSReadLine parameter /
    // prediction colour must clear ~2.6:1 (boss: typed
    // `git remote -v`, "remote" unreadable at stock #5a6374).
    auto lum = [](Rgb c) {
        auto lin = [](uint8_t v) {
            double x = v / 255.0;
            return x <= 0.03928 ? x / 12.92
                                : std::pow((x + 0.055) / 1.055, 2.4);
        };
        return 0.2126 * lin(c.r) + 0.7152 * lin(c.g) +
               0.0722 * lin(c.b);
    };
    double ratio = (lum(ohd.ansi[8]) + 0.05) /
                   (lum(ohd.background) + 0.05);
    CHECK(ratio > 2.6);
    // Light palette written to daemon on flip to light.
    Palette lp = lightPalette();
    CHECK(lp.valid && !lp.isDark());
    CHECK(lp.background == (Rgb{0xf5, 0xf1, 0xeb}));
    CHECK(lp.cursor == (Rgb{0xd9, 0x77, 0x06})); // brand amber
    CHECK(brandCursor(false) != brandCursor(true));

    if (failures) {
        std::printf("%d failures\n", failures);
        return 1;
    }
    std::printf("session-actions-logic ok\n");
    return 0;
}
