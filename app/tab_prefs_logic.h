#pragma once

// Tab pin rules (v0.22.0; colour labels removed v0.23.38),
// pure and unit-tested (tests/tab_prefs_logic_test.cpp).
// Persistence is QSettings JSON keyed by "host|session";
// this header owns the ordering/clamping decisions so the
// titlebar strip, drag handling and context menus agree.
#include <algorithm>
#include <vector>

namespace tab_prefs_logic {

// Pinned tabs form a prefix of the strip: stable-partition the
// indices so pinned tabs keep their relative order on the left
// and unpinned tabs keep theirs on the right.
inline std::vector<int> pinOrder(const std::vector<bool> &pinned) {
    std::vector<int> out;
    for (int i = 0; i < int(pinned.size()); ++i)
        if (pinned[i]) out.push_back(i);
    for (int i = 0; i < int(pinned.size()); ++i)
        if (!pinned[i]) out.push_back(i);
    return out;
}

inline int pinnedCount(const std::vector<bool> &pinned) {
    int n = 0;
    for (bool p : pinned) n += p ? 1 : 0;
    return n;
}

// Where a newly opened tab lands: pinned tabs join the end of
// the pinned prefix, unpinned tabs append at the end.
inline int insertIndex(bool pinned, const std::vector<bool> &existing) {
    return pinned ? pinnedCount(existing) : int(existing.size());
}

// Clamp a drag-reorder target so a tab never crosses the
// pinned/unpinned boundary: a pinned tab stays inside the
// prefix, an unpinned tab stays outside it. `pinned` describes
// the strip before the move (the dragged tab included).
inline int clampDropIndex(int from, int to,
                          const std::vector<bool> &pinned) {
    const int count = int(pinned.size());
    if (count == 0 || from < 0 || from >= count) return from;
    to = std::max(0, std::min(to, count - 1));
    const int pins = pinnedCount(pinned);
    if (pinned[from])
        return std::max(0, std::min(to, pins - 1));
    return std::max(pins, std::min(to, count - 1));
}

} // namespace tab_prefs_logic
