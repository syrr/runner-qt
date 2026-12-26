// Pure logic for titlebar chat tabs: width clamping and the
// drop-target index while drag-reordering. No Qt dependency.
#pragma once

#include <algorithm>
#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

namespace title_tabs_logic {

inline constexpr int kMinTabWidth = 132;
// Base cap 232, plus up to 24px (~4 chars) of auto-expansion
// earmarked for the node name: with a long title the node used
// to elide to "DE.."; the extra width goes to the node slot
// (see nodeSlotWidth), so the title keeps its old space.
inline constexpr int kBaseMaxTabWidth = 232;
inline constexpr int kNodeExpandExtra = 24;
inline constexpr int kMaxTabWidth = kBaseMaxTabWidth + kNodeExpandExtra;
// Node slot (gap + text) floor at base width, and with the
// expansion applied.
inline constexpr int kNodeBaseReserve = 28;
inline constexpr int kNodeExpandedReserve =
    kNodeBaseReserve + kNodeExpandExtra;

// Tab width from measured content (type icon + title + node name
// + close button + padding), clamped so long titles elide instead
// of pushing the fixed + / settings buttons off the titlebar.
inline int tabWidth(int contentWidth) {
    return std::clamp(contentWidth, kMinTabWidth, kMaxTabWidth);
}

// Truncation priority (design A): close button and type icon
// keep fixed slots, the node name elides first and hides
// entirely below 150px tab width, then the title elides; the
// tooltip always carries type/status/node/full title.
inline constexpr int kNodeHideBelowWidth = 150;
inline bool showNode(int tabWidthPx) {
    return tabWidthPx >= kNodeHideBelowWidth;
}

// Measured width for a tab that carries a node name: never
// below the node-hide threshold, so a freshly created session
// with a short/empty title still shows its host identifier
// instead of the hide rule swallowing it (boss report:
// new remote term tab had no host label).
inline int tabWidthWithNode(int contentWidth, bool hasNode) {
    int w = tabWidth(contentWidth);
    if (hasNode) w = std::max(w, kNodeHideBelowWidth);
    return w;
}

// Node slot width (6px gap + elided text) within `avail` px
// shared with the title. The node gets whatever the title does
// not need, at least kNodeBaseReserve; once the tab expanded
// past the base cap, at least kNodeExpandedReserve, so the
// expansion shows more of the node name instead of the title.
// Capped at 40% of avail; 0 when it would leave the title
// unreadable (<32px).
inline int nodeSlotWidth(int avail, int titleNatural,
                         int nodeNatural, int tabWidthPx) {
    if (nodeNatural <= 0 || !showNode(tabWidthPx)) return 0;
    int desired = std::max(kNodeBaseReserve, avail - titleNatural);
    if (tabWidthPx > kBaseMaxTabWidth)
        desired = std::max(desired, kNodeExpandedReserve);
    int nodeW = std::min({nodeNatural, desired, avail * 2 / 5});
    if (avail - nodeW < 32) return 0;
    return nodeW;
}

// Close x: only the current tab shows (and hit-tests) it.
// Inactive tabs keep the fixed slot so switching cannot shift
// layout, but have no invisible close target (boss,
// 2026-12-26); middle-click / context menu still close them.
inline bool showClose(bool active) { return active; }

// Separator between two adjacent tabs: shown only when both are
// non-active. The current tab has no separator on either side;
// the 1px slot stays reserved in the tab geometry either way, so
// switching tabs never shifts layout.
inline bool showSeparator(bool leftActive, bool rightActive) {
    return !leftActive && !rightActive;
}

// Index the dragged tab lands at when released at x (content
// coordinates), given each tab's [left, right) span in order.
// Dropping past the last tab's midpoint appends at the end.
inline int dropIndex(const std::vector<int> &lefts,
                     const std::vector<int> &rights, int x) {
    int n = int(lefts.size());
    for (int i = 0; i < n; ++i) {
        int mid = (lefts[i] + rights[i]) / 2;
        if (x < mid) return i;
    }
    return n > 0 ? n - 1 : -1;
}

// Host colour slot for the node-name text (design A, boss
// picked node-name colouring over bars/dots/underlines):
// slot 0 is reserved for the local host. Remote hosts get
// SEQUENTIAL slots in first-seen order (persisted by the
// caller), not a hash: hash slots collided for boss's handful
// of nodes and several read as the same colour (2026-12-25).
// Sequential assignment guarantees distinct colours for the
// first kHostColorSlots-1 remote hosts; beyond that it cycles.
inline constexpr int kHostColorSlots = 12;
// order = persisted remote host ids in first-seen order.
// Appends hostId when new (caller persists when size changed)
// and returns its slot. Local never enters the order.
inline int assignHostColorIndex(std::vector<std::string> &order,
                                std::string_view hostId) {
    if (hostId == "local") return 0;
    for (size_t i = 0; i < order.size(); ++i)
        if (order[i] == hostId)
            return 1 + int(i % (kHostColorSlots - 1));
    order.emplace_back(hostId);
    return 1 + int((order.size() - 1) % (kHostColorSlots - 1));
}

} // namespace title_tabs_logic
