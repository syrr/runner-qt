// Tab pin ordering / drag clamping (v0.22.0).
#include <cstdio>
#include <vector>

#include "tab_prefs_logic.h"

using namespace tab_prefs_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);  \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main() {
    // Pin order: stable partition, pinned prefix on the left.
    CHECK(pinOrder({}) == std::vector<int>{});
    CHECK(pinOrder({false, true, false, true}) ==
          (std::vector<int>{1, 3, 0, 2}));
    CHECK(pinOrder({true, true, false}) ==
          (std::vector<int>{0, 1, 2}));
    CHECK(pinOrder({false, false}) == (std::vector<int>{0, 1}));
    CHECK(pinnedCount({true, false, true}) == 2);

    // New tabs: pinned joins the prefix end, unpinned appends.
    CHECK(insertIndex(true, {true, true, false}) == 2);
    CHECK(insertIndex(false, {true, true, false}) == 3);
    CHECK(insertIndex(true, {}) == 0);

    // Drag clamping: neither side crosses the boundary.
    std::vector<bool> strip = {true, true, false, false, false};
    CHECK(clampDropIndex(0, 4, strip) == 1);  // pinned stays left
    CHECK(clampDropIndex(1, 0, strip) == 0);  // reorder inside ok
    CHECK(clampDropIndex(4, 0, strip) == 2);  // unpinned stays right
    CHECK(clampDropIndex(2, 4, strip) == 4);
    CHECK(clampDropIndex(3, 3, strip) == 3);
    CHECK(clampDropIndex(0, 0, {false}) == 0);
    CHECK(clampDropIndex(0, 5, {true}) == 0);
    CHECK(clampDropIndex(-1, 2, strip) == -1);

    if (failures == 0)
        std::printf("tab_prefs_logic_test: all checks passed\n");
    return failures == 0 ? 0 : 1;
}
