#pragma once
#include <QRect>
#include <QString>
#include <QtGlobal>

// Single IME state machine for a terminal pane (v0.23.3).
//
// History: candidate-window bugs arrived one at a time and were
// patched one at a time -- anchor clamped inside the widget
// (right-edge jump), anchor frozen during composition (streaming
// flash), palette moved from Qt::Popup to a child overlay +
// terminal IME suspended (composition committing into the
// session), anchor following pi's parked hidden cursor (drift
// to top-left). Each patch added a flag (preedit_, imeSuspended_,
// imeFrozenValid_/Rect, imeGoodCol_/Row) and its own update
// sites, and the flags could disagree: a pixel-frozen rect went
// stale on resize/font change, reset/snapshot cleared preedit
// without telling the IME, scroll/show/tab-switch never
// re-queried, and "visible cursor" gating left the anchor at
// (0,0) for pi, which hides the hardware cursor permanently.
//
// This struct is the one owner of IME state. States:
//   Idle       no composition; anchor tracks the cursor cell
//   Composing  preedit live; anchor frozen at the start cell
//   Suspended  palette/picker overlay owns text input;
//              composition dropped, events swallowed
// The anchor is a CELL, never pixels: the query rect is derived
// from the cell + current cell/widget size, so resize, font and
// DPI changes are correct by construction. Cursor visibility is
// irrelevant (pi parks its hidden cursor at the input line);
// only in-viewport + not-wrap-pending samples move the anchor,
// and never while Composing (streaming output must not drag the
// candidate window) or Suspended.
//
// Anchor samples are outlier-gated (boss 2026-12-25: candidate
// occasionally jumped to the main window's right side during a
// session; 2026-12-28: still jumped elsewhere during fast agent
// streaming): a streaming redraw split across feed chunks parks
// the hardware cursor transiently wherever the last write ended
// -- with the cursor HIDDEN (pi), that parked cell is not the
// input box mid-frame, however long the chunk gap lasts. The
// previous gate trusted every hidden parked sample while a fake
// cursor was latched, so one mid-frame feed sample moved the
// anchor instantly and composition froze it there; trusted-far
// accepts also produced no log event, hiding the path.
//
// Rules now: a far jump (row change or >4 cols from the anchor)
// is only a pending candidate. It confirms by time only from a
// VISIBLE hardware cursor re-sampled at the same cell after
// kConfirmMs (shell prompt moves); a hidden parked sample never
// time-confirms. The one immediate far accept is a trusted
// sample, and the caller may only mark trusted when paint has
// DETECTED the app-drawn (inverse) cursor at that exact cell --
// the app explicitly drew its input cursor there. Explicit
// confirmPending() (focus/scroll/resume) only confirms a
// visible-cursor pending; tab show may force it. Small moves
// (typing, backspace, commit echo) apply at once.
// compositionStart freezes the CONFIRMED
// anchor, never a pending candidate.
//
// TerminalWidget feeds events in (cursorSample from feed/paint,
// composition* from QInputMethodEvent, suspend/resume from the
// overlay, reset on snapshot/reset) and asks two questions:
// anchorRect() for Qt::ImCursorRectangle, and whether an event
// transitioned state (log + notify IME). Notifications happen
// only on transitions and on anchor movement while Idle --
// never from feed/paint during composition.
namespace imestate {

enum class State { Idle, Composing, Suspended };
enum class SampleEvent { None, Pending, Confirmed, Rejected, TrustedFar };
inline constexpr qint64 kConfirmMs = 70;

struct ImeState {
    State state = State::Idle;
    QString preedit;
    // Anchor cell (viewport coords) + validity. Invalid until
    // the first usable cursor sample; query then falls back to
    // the widget origin cell (0,0) -- logged, so a drift report
    // shows whether a sample ever arrived.
    int anchorCol = 0, anchorRow = 0;
    bool anchorValid = false;
    // Latest sampled cursor cell, tracked even while Composing
    // so the anchor can snap to it on commit/cancel.
    int latestCol = 0, latestRow = 0;
    bool latestValid = false;
    // Unconfirmed far-jump candidate (see header). latest*/
    // anchor* only ever hold confirmed cells.
    int pendingCol = 0, pendingRow = 0;
    bool pendingValid = false;
    bool pendingConfirmable = false; // sampled visible
    qint64 pendingSinceMs = 0;
    SampleEvent lastSampleEvent = SampleEvent::None;

    bool composing() const { return state == State::Composing; }
    bool suspended() const { return state == State::Suspended; }

    // Cursor sample from render state. Returns true when the
    // anchor moved (caller may notify the IME if Idle+focused).
    // trusted = paint detected the app-drawn cursor at this
    // cell (immediate far accept, logged as TrustedFar).
    // confirmable = visible hardware cursor: only those may
    // time-confirm a pending far jump; hidden parked samples
    // (confirmable=false) never do (see header).
    // lastSampleEvent tells the caller what to log/schedule.
    bool cursorSample(int col, int row, bool inViewport,
                      bool wrapPending, qint64 nowMs = 0,
                      bool trusted = false,
                      bool confirmable = true) {
        lastSampleEvent = SampleEvent::None;
        if (!inViewport || wrapPending) return false;
        const bool hadPending = pendingValid;
        const bool isFar = anchorValid &&
                         (row != anchorRow ||
                          qAbs(col - anchorCol) > 4);
        if (!trusted && isFar) {
            // Far jump: pending until a confirmable sample
            // re-samples the same cell kConfirmMs later.
            if (pendingValid && pendingCol == col &&
                pendingRow == row) {
                if (confirmable) pendingConfirmable = true;
                if (!confirmable ||
                    nowMs - pendingSinceMs < kConfirmMs)
                    return false;
                pendingValid = false;
                lastSampleEvent = SampleEvent::Confirmed;
                return acceptSample(col, row);
            }
            pendingCol = col;
            pendingRow = row;
            pendingValid = true;
            pendingConfirmable = confirmable;
            pendingSinceMs = nowMs;
            lastSampleEvent = SampleEvent::Pending;
            return false;
        }
        pendingValid = false;
        if (trusted && isFar)
            lastSampleEvent = SampleEvent::TrustedFar;
        else if (hadPending)
            lastSampleEvent = SampleEvent::Rejected;
        return acceptSample(col, row);
    }

    // Explicit user-context transition: confirm a pending
    // candidate sampled from a VISIBLE cursor (shell prompt
    // after scroll/focus/resume). A hidden parked pending is
    // never confirmed this way -- those transitions fire
    // mid-frame during streaming; only tab show, where the
    // snapshot state is authoritative, may force it.
    bool confirmPending(bool force = false) {
        lastSampleEvent = SampleEvent::None;
        if (!pendingValid) return false;
        if (!force && !pendingConfirmable) return false;
        pendingValid = false;
        lastSampleEvent = SampleEvent::Confirmed;
        return acceptSample(pendingCol, pendingRow);
    }

private:
    bool farFromAnchor(int col, int row) const {
        return anchorValid &&
               (row != anchorRow || qAbs(col - anchorCol) > 4);
    }
    bool acceptSample(int col, int row) {
        // While Composing/Suspended the anchor is frozen; a
        // far sample then is streaming noise (parked cursor /
        // transient coloured cell), and recording it as
        // latest would let compositionEnd()/resume() snap
        // the anchor there for the NEXT composition -- the
        // candidate window flashing at the parked cell
        // (boss 2026-12-29). Near moves still track latest
        // (commit echo / input box drift).
        if (state == State::Idle || !farFromAnchor(col, row)) {
            latestCol = col;
            latestRow = row;
            latestValid = true;
        }
        // A blank terminal's origin sample must not establish
        // the anchor: the first real cursor position (prompt
        // end, pi's parked input cell) is a far jump from
        // (0,0) and would be outlier-gated for no reason.
        if (!anchorValid && col == 0 && row == 0) return false;
        if (state != State::Idle) return false;
        if (anchorValid && anchorCol == col && anchorRow == row)
            return false;
        anchorCol = col;
        anchorRow = row;
        anchorValid = true;
        return true;
    }

public:

    // Composition lifecycle. start() freezes the anchor at the
    // latest sampled cell (caller re-samples immediately before,
    // so a tab switch / overlay close cannot freeze a stale
    // cell). Returns false when Suspended (event swallowed).
    bool compositionStart(const QString &text) {
        if (state == State::Suspended) return false;
        if (state == State::Idle && !anchorValid && latestValid) {
            // No confirmed anchor yet: fall back to latest.
            // Otherwise freeze the confirmed anchor -- a
            // pending outlier must not become the freeze cell.
            anchorCol = latestCol;
            anchorRow = latestRow;
            anchorValid = true;
        }
        state = State::Composing;
        preedit = text;
        return true;
    }
    bool compositionUpdate(const QString &text) {
        if (state == State::Suspended) return false;
        if (state == State::Idle) return compositionStart(text);
        preedit = text;
        return true;
    }
    // Commit or cancel: back to Idle, anchor snaps to latest
    // -- unless latest is far from the frozen anchor, which
    // means it was never confirmed as the input position.
    bool compositionEnd() {
        if (state == State::Suspended) return false;
        state = State::Idle;
        preedit.clear();
        snapToLatest();
        return true;
    }

    void suspend() {
        state = State::Suspended;
        preedit.clear();
    }
    void resume() {
        if (state == State::Suspended) state = State::Idle;
        preedit.clear();
        confirmPending(); // visible-cursor pending only
        snapToLatest();
    }
    void snapToLatest() {
        if (latestValid && !farFromAnchor(latestCol, latestRow)) {
            anchorCol = latestCol;
            anchorRow = latestRow;
            anchorValid = true;
        }
    }

    // Snapshot restore / terminal reset: composition cannot
    // survive it; anchor validity is kept (same pane/geometry)
    // but the caller must reset+notify the IME.
    void reset() {
        if (state == State::Composing) state = State::Idle;
        preedit.clear();
        pendingValid = false;
    }

    QRect anchorRect(int cols, int rows, qreal cellW, int cellH,
                     int widgetW, int widgetH, int padX = 0) const {
        int col = qBound(0, anchorCol, qMax(0, cols - 1));
        int row = qBound(0, anchorRow, qMax(0, rows - 1));
        cellW = qMax<qreal>(1, cellW);
        cellH = qMax(1, cellH);
        int w = qMax(1, int(qRound(cellW)));
        int x = qBound(0, padX + int(qRound(col * cellW)),
                       qMax(0, widgetW - w));
        int y = qBound(0, row * cellH, qMax(0, widgetH - cellH));
        return QRect(x, y, w, cellH);
    }
};

inline const char *stateName(State s) {
    switch (s) {
    case State::Idle: return "idle";
    case State::Composing: return "composing";
    case State::Suspended: return "suspended";
    }
    return "?";
}

} // namespace imestate
