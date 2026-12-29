#pragma once
#include <QtGlobal>

// Cursor render latch (boss 2026-12-25 bar<->block flicker;
// recurrence 2026-12-29: cursor still flickered at the agent
// streaming update rate).
//
// Merged audit root shape: pi hides the hardware cursor and
// paints its own inverse cell at the input position, but a
// redraw split across feed chunks leaves the HIDDEN cursor
// parked wherever the last write ended -- inside the streamed
// text, not at the input box (same mid-frame parked sample
// that poisoned the IME anchor, 2026-12-28). The previous
// latch followed that parked position on every paint, so the
// style overlay jumped to transient cells and exposed pi's
// inverse block at the real input cell; a parked cell that
// happened to be inverse/bg-coloured even re-latched there.
// Flicker frequency therefore tracked the update rate, not
// the 530ms blink timer (blink phase is time-derived and
// timer-aligned; it was not the moving part).
//
// Rules now, mirroring the IME anchor gating:
// - A latched fake-cursor cell is STABLE. A hidden parked
//   sample never moves it.
// - Only a freshly paint-detected inverse/bg cell moves the
//   latch: immediately when near the latched cell (typing,
//   small scroll/layout shifts), or after the same far cell
//   is detected sustained for kCandidateMs (input box really
//   moved vs a transient coloured cell in streamed text).
//   The first latch is immediate: it comes from a coherent
//   snapshot/final frame whose parked cell is the input.
// - Release needs sustained contrary evidence, tiered by
//   strength: plain cell AT the latched position (pager took
//   over the cell) kHoldMs; visible hardware cursor (back at
//   a shell prompt) kVisibleHoldMs; mere absence of detection
//   while parked elsewhere (mid-redraw) kAbsentHoldMs, so a
//   slow chunk gap cannot release/re-latch cycle.
// - DECSCUSR never enters: style/blink are the user's
//   settings alone.
namespace cursorstate {

inline constexpr qint64 kHoldMs = 260;
inline constexpr qint64 kVisibleHoldMs = 400;
inline constexpr qint64 kAbsentHoldMs = 1200;
inline constexpr qint64 kCandidateMs = 80;
inline constexpr int kMissLimit = 4;

enum class Render { None, Hardware, Fake };

// Is this cell the app-drawn fake cursor? Inverse always
// counts. A bg-coloured cell counts only when isolated:
// streaming text rows with a full-width background (agent
// message/status rows) park the hidden cursor on a bg cell
// at the right edge, and counting that re-latched the fake
// cursor (and IME anchor) there mid-frame (boss 2026-12-29
// candidate flicker). A real input-cursor block stands out
// from both neighbours.
inline bool isFakeCursorCell(bool inverse, bool bgColoured,
                             bool leftSameBg, bool rightSameBg) {
    if (inverse) return true;
    return bgColoured && !leftSameBg && !rightSameBg;
}
enum class Event {
    None, Latched, MovedFar, Candidate,
    HeldMiss, HeldVisible, Released
};

struct Decision {
    Render render = Render::None;
    int x = 0, y = 0, cols = 1;
    Event event = Event::None;
    // True when this paint's detected fake cell was accepted
    // as the input position (only then may the IME anchor
    // trust it; a far candidate is not trusted yet).
    bool acceptedDetection = false;
    // Release diagnostics: why, and how long since the fake
    // cursor was last actually detected.
    const char *releaseReason = "";
    int releasedX = 0, releasedY = 0;
    qint64 sinceSeenMs = 0;
    int recheckMs = 0;
};

struct CursorLatch {
    bool latched = false;
    int x = 0, y = 0, cols = 1;
    qint64 lastSeenMs = 0;
    int misses = 0;
    qint64 visibleSinceMs = -1;
    // Far/initial detection candidate awaiting confirmation.
    bool candidateValid = false;
    int candX = 0, candY = 0, candCols = 1;
    qint64 candSinceMs = 0;
    int candSeen = 0;

    void reset() { *this = CursorLatch(); }

    static bool nearCell(int ax, int ay, int bx, int by) {
        return qAbs(ay - by) <= 2 && qAbs(ax - bx) <= 16;
    }

    Decision observe(qint64 nowMs, bool visible, bool inViewport,
                     int curX, int curY, bool detectedKnown,
                     bool detectedFake, int detectedCols) {
        Decision d;
        const bool detected =
            !visible && inViewport && detectedKnown && detectedFake;
        if (detected) {
            if (!latched) {
                latched = true;
                x = curX; y = curY;
                cols = qMax(1, detectedCols);
                lastSeenMs = nowMs;
                d.event = Event::Latched;
                d.render = Render::Fake;
                d.x = x; d.y = y; d.cols = cols;
                d.acceptedDetection = true;
                return d;
            }
            const bool isNear = nearCell(x, y, curX, curY);
            if (isNear) {
                candidateValid = false;
                x = curX; y = curY;
                cols = qMax(1, detectedCols);
                lastSeenMs = nowMs;
                misses = 0;
                visibleSinceMs = -1;
                d.render = Render::Fake;
                d.x = x; d.y = y; d.cols = cols;
                d.acceptedDetection = true;
                return d;
            }
            // Far move or first latch: confirm the same cell
            // sustained before trusting it.
            if (!candidateValid || candX != curX || candY != curY) {
                candidateValid = true;
                candX = curX; candY = curY;
                candCols = qMax(1, detectedCols);
                candSinceMs = nowMs;
                candSeen = 1;
            } else {
                ++candSeen;
                candCols = qMax(1, detectedCols);
            }
            if (candSeen >= 2 && nowMs - candSinceMs >= kCandidateMs) {
                const bool wasLatched = latched;
                latched = true;
                x = candX; y = candY; cols = candCols;
                candidateValid = false;
                lastSeenMs = nowMs;
                misses = 0;
                visibleSinceMs = -1;
                d.event = wasLatched ? Event::MovedFar
                                     : Event::Latched;
                d.render = Render::Fake;
                d.x = x; d.y = y; d.cols = cols;
                d.acceptedDetection = true;
                return d;
            }
            d.event = Event::Candidate;
            d.recheckMs = int(kCandidateMs - (nowMs - candSinceMs)) + 10;
            if (latched) { // keep rendering the stable cell
                d.render = Render::Fake;
                d.x = x; d.y = y; d.cols = cols;
            }
            return d;
        }
        // No accepted detection this paint. A candidate that
        // stops being detected was transient: drop it.
        if (candidateValid && !visible) candidateValid = false;
        if (!latched) {
            if (visible && inViewport) {
                d.render = Render::Hardware;
                d.x = curX; d.y = curY;
            }
            return d;
        }
        if (!inViewport) return d; // scrolled away: keep latch
        d.sinceSeenMs = nowMs - lastSeenMs;
        if (visible) {
            if (visibleSinceMs < 0) visibleSinceMs = nowMs;
            const qint64 heldFor = nowMs - visibleSinceMs;
            if (heldFor >= kVisibleHoldMs) {
                d.event = Event::Released;
                d.releaseReason = "visible";
                d.releasedX = x; d.releasedY = y;
                reset();
                d.render = Render::Hardware;
                d.x = curX; d.y = curY;
                return d;
            }
            d.event = Event::HeldVisible;
            d.render = Render::Fake;
            d.x = x; d.y = y; d.cols = cols;
            d.recheckMs = int(kVisibleHoldMs - heldFor) + 10;
            return d;
        }
        visibleSinceMs = -1;
        // Hidden parked sample: NEVER moves the latched cell.
        const bool plainAtLatch =
            detectedKnown && !detectedFake &&
            curX == x && curY == y;
        if (plainAtLatch) {
            ++misses;
            if (misses >= kMissLimit && d.sinceSeenMs >= kHoldMs) {
                d.event = Event::Released;
                d.releaseReason = "plain-at-latch";
                d.releasedX = x; d.releasedY = y;
                d.x = x; d.y = y;
                reset();
                return d;
            }
            d.event = Event::HeldMiss;
            d.recheckMs =
                int(qMax<qint64>(10, kHoldMs - d.sinceSeenMs)) + 10;
        } else if (d.sinceSeenMs >= kAbsentHoldMs) {
            d.event = Event::Released;
            d.releaseReason = "absent";
            d.releasedX = x; d.releasedY = y;
            d.x = x; d.y = y;
            reset();
            return d;
        } else {
            d.event = Event::HeldMiss;
            d.recheckMs =
                int(qMax<qint64>(10, kAbsentHoldMs - d.sinceSeenMs)) + 10;
        }
        d.render = Render::Fake;
        d.x = x; d.y = y; d.cols = cols;
        return d;
    }
};

inline const char *eventName(Event e) {
    switch (e) {
    case Event::None: return "none";
    case Event::Latched: return "latched";
    case Event::MovedFar: return "moved-far";
    case Event::Candidate: return "candidate";
    case Event::HeldMiss: return "held-miss";
    case Event::HeldVisible: return "held-visible";
    case Event::Released: return "released";
    }
    return "?";
}

} // namespace cursorstate
