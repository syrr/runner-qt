// Lazy attach: only current-tab panes attach; background panes
// stay placeholders (no detach needed if never attached, detach
// + placeholder when backgrounded); stopped never attaches.
#include <cstdio>
#include "lazy_attach_logic.h"

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %d: %s\n", __LINE__, #cond);              \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main() {
    using namespace lazy_attach;
    // Current tab (incl. both split halves): attach live panes.
    CHECK(shouldAttach(true, "idle"));
    CHECK(shouldAttach(true, "working"));
    CHECK(shouldAttach(true, "starting"));
    CHECK(shouldAttach(true, "needsYou"));
    CHECK(!shouldAttach(true, "stopped"));
    // Background/restored tabs: never attach, whatever status
    // overview/status reports (notifications still flow there).
    CHECK(!shouldAttach(false, "idle"));
    CHECK(!shouldAttach(false, "working"));
    CHECK(!shouldAttach(false, "starting"));
    CHECK(!shouldAttach(false, "stopped"));

    // Backgrounding an attached pane detaches it; closing a
    // never-attached background tab sends no closeSession.
    CHECK(shouldDetach(false, true));
    CHECK(!shouldDetach(false, false));
    CHECK(!shouldDetach(true, true));
    CHECK(!shouldDetach(true, false));

    // Placeholder kind: stopped wins anywhere, live background
    // is lazy, live current is attaching (no placeholder swap).
    CHECK(placeholderFor(false, "working") == Placeholder::Lazy);
    CHECK(placeholderFor(false, "stopped") == Placeholder::Stopped);
    CHECK(placeholderFor(true, "stopped") == Placeholder::Stopped);
    CHECK(placeholderFor(true, "working") == Placeholder::None);
    // Previously loaded background pane keeps its last frame:
    // no lazy placeholder reset, no loading note on re-attach
    // (tab-switch flash, v0.23.33 regression). Stopped still
    // shows its note; never-loaded panes still get both notes.
    CHECK(placeholderFor(false, "working", true) ==
          Placeholder::None);
    CHECK(placeholderFor(false, "stopped", true) ==
          Placeholder::Stopped);
    CHECK(placeholderFor(false, "working", false) ==
          Placeholder::Lazy);
    CHECK(stoppedNote(false, true, false) ==
          StoppedNote::Fresh);
    CHECK(stoppedNote(false, true, true) ==
          StoppedNote::Preserved);
    CHECK(stoppedNote(false, false, false) ==
          StoppedNote::Generic);
    CHECK(stoppedNote(true, true, false) ==
          StoppedNote::Generic);
    CHECK(!shouldShowLoadingPlaceholder(true));
    CHECK(shouldShowLoadingPlaceholder(false));

    // Focus activation: attach when detached; retry only when an
    // attach went unanswered past the throttle; never re-snapshot
    // an attached pane on split-focus/tab re-click.
    CHECK(shouldAttachOnFocus(false, false, 0));
    CHECK(shouldAttachOnFocus(false, true, 0));
    CHECK(!shouldAttachOnFocus(true, true, 60000));
    CHECK(!shouldAttachOnFocus(true, false, 1000));
    CHECK(shouldAttachOnFocus(true, false, 5001));

    // Startup restore model: 6 restored tabs, active one split
    // (2 panes), rest single: attach count is 2, not 7.
    int attach = 0, placeholders = 0;
    for (int tab = 0; tab < 6; ++tab) {
        const int panes = tab == 2 ? 2 : 1;
        for (int i = 0; i < panes; ++i) {
            if (shouldAttach(tab == 2, "working")) ++attach;
            else ++placeholders;
        }
    }
    CHECK(attach == 2);
    CHECK(placeholders == 5);

    // Benign host errors: fire-and-forget, cancelled attach,
    // resume already done / moved on -- suppressed. Genuine
    // in-front failures surface.
    CHECK(suppressHostError("", false, false));
    CHECK(suppressHostError("attach", false, false));
    CHECK(!suppressHostError("attach", true, false));
    CHECK(suppressHostError("resume", false, false));
    CHECK(!suppressHostError("resume", false, true));
    CHECK(!suppressHostError("fork", false, false));
    CHECK(!suppressHostError("restart", false, false));

    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
