#pragma once
// Background-tab lazy attach (v0.17.0): only the current tab's
// panes (both split halves) attach to their host session.
// Restored/background panes stay detached -- no openSession,
// no output feed -- and attach on activation, when the host
// snapshot repaints them. A pane that has shown content keeps
// its last frame (bounded by the background scrollback pool)
// so tab switches do not flash a placeholder/loading note; a
// never-loaded pane shows the lazy note instead. Status/unread/notifications keep
// flowing via overview/status events, which are independent of
// attach; markViewed still fires only on actual viewing
// (unread_logic). Pure logic, unit-tested.
#include <string>

namespace lazy_attach {

// May this pane send openSession right now? Only while its tab
// is current and the session is not stopped. Local and remote
// hosts follow the same rule; reconnect/overview/status retries
// all funnel through this.
inline bool shouldAttach(bool inCurrentTab, const std::string &status) {
    return inCurrentTab && status != "stopped";
}

// A pane that was attached and is no longer in the current tab
// must detach (closeSession) and drop to a placeholder. A
// never-attached background pane has nothing to detach: closing
// its tab sends no closeSession.
inline bool shouldDetach(bool inCurrentTab, bool attached) {
    return attached && !inCurrentTab;
}

enum class Placeholder { None, Lazy, Stopped };

// What a non-attached pane shows. Stopped wins in any tab; a
// live background pane shows the lazy note; a live current pane
// is attaching/attached, so no placeholder swap (the snapshot
// replaces whatever note is there).
inline Placeholder placeholderFor(bool inCurrentTab,
                                  const std::string &status,
                                  bool hadSnapshot = false) {
    if (status == "stopped") return Placeholder::Stopped;
    if (inCurrentTab || hadSnapshot) return Placeholder::None;
    return Placeholder::Lazy;
}

// Loading note on attach: only a pane with no content yet.
// Re-attaching a previously loaded pane (every tab switch
// under lazy attach) must keep showing its last frame until
// the fresh snapshot replaces it -- v0.23.33 keyed this off
// placeholderShown, which backgrounding always sets, so every
// switch flashed 正在加载.
// Stopped-session copy must track host-reported resumability:
// resumable=false means resume starts a fresh agent process and
// old content does not return; unknown (older host) stays
// neutral instead of claiming either outcome. Shells generic.
enum class StoppedNote { Generic, Preserved, Fresh };
inline StoppedNote stoppedNote(bool isShell, bool resumableKnown,
                               bool resumable) {
    if (isShell || !resumableKnown) return StoppedNote::Generic;
    return resumable ? StoppedNote::Preserved
                     : StoppedNote::Fresh;
}

inline bool shouldShowLoadingPlaceholder(bool hadSnapshot) {
    return !hadSnapshot;
}

// Focus-activation attach decision for a visible pane: attach
// when never attached, or retry when an attach went unanswered
// (no snapshot within the throttle window, e.g. sent before the
// local pipe / host channel came up). An attached pane with a
// snapshot is left alone -- switching focus inside a split or
// re-clicking the tab must not re-snapshot.
inline bool shouldAttachOnFocus(bool attached, bool snapshotSeen,
                                long long msSinceAttachSent) {
    if (!attached) return true;
    return !snapshotSeen && msSinceAttachSent > 5000;
}

// Benign host-error suppression (boss report: resume a stopped
// session, switch tab, generic "host could not complete the
// request" toast). Fire-and-forget requests (detach/viewport/
// markViewed, tag "") never toast. An attach error with no
// current-tab pane still awaiting its snapshot is a cancelled
// attach (tab switched / lazy detach raced it). A resume error
// with no stopped pane in the current tab means the session
// already resumed or the user moved on -- the tab state shows
// the truth either way. Genuine failures in front of the user
// (awaiting attach, stopped pane current) still surface.
inline bool suppressHostError(const std::string &tag,
                              bool awaitingCurrentAttach,
                              bool stoppedPaneCurrent) {
    if (tag.empty()) return true;
    if (tag == "attach") return !awaitingCurrentAttach;
    if (tag == "resume") return !stoppedPaneCurrent;
    return false;
}

} // namespace lazy_attach
