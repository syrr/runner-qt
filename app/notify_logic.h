#pragma once

// Pure session-state transition detection for Windows notifications,
// kept free of Qt so it can be unit-tested (tests/notify_logic_test.cpp)
// The UI feeds it every state it already receives
// via overview/status events; no extra requests are made.
//
// Rules:
// - First sight of a session only sets the baseline (no replay of
//   states that already existed at startup / reconnect).
// - Repeated reports of the same state (overview + status events both
//   carry it) never re-notify: only a change from the last observed
//   state counts.
// - Completed: working/starting -> idle, or unread rising while idle
//   (new output the user has not seen).
// - NeedsYou / Error: entering that status from any other status.
// - A suppressed observation (session currently open in the active
//   window, matching iOS clearing unread on open) still updates the
//   baseline, so it does not fire later when the user switches away.
// - Sessions that vanish are forgotten; if they reappear they are a
//   fresh baseline, not a transition.
// - Episode latch: a delivered notification stays latched while
//   unhandled. Busy/idle flapping (or a lagging duplicate path)
//   must not clear it and re-fire/re-flash minutes later; only
//   handling (viewing, or unread clearing while idle) followed
//   by a new busy cycle / unread rise starts a new episode.
#include <map>
#include <set>
#include <string>

namespace notify_logic {

enum class Kind { None, Completed, NeedsYou, Error };

struct SessionState {
    std::string status; // idle | starting | working | needsYou |
                        // error | stopped (unknown values pass through)
    bool unread = false;
    // Daemon unread_since version (local path; 0 = unknown,
    // e.g. delegate remote overview carries only the bool).
    // Same version = same completion, however often overview
    // churn replays it.
    long long unreadSince = 0;
    bool operator==(const SessionState &o) const {
        return status == o.status && unread == o.unread &&
               unreadSince == o.unreadSince;
    }
};

// Classify one transition. Priority when several match at once:
// Error > NeedsYou > Completed (one notification per transition).
inline Kind classify(const SessionState &prev, const SessionState &next) {
    if (prev == next) return Kind::None;
    if (next.status == "error" && prev.status != "error")
        return Kind::Error;
    if (next.status == "needsYou" && prev.status != "needsYou")
        return Kind::NeedsYou;
    const bool wasBusy = prev.status == "working" || prev.status == "starting";
    if (wasBusy && next.status == "idle") return Kind::Completed;
    if (!prev.unread && next.unread && next.status == "idle")
        return Kind::Completed;
    return Kind::None;
}

// Taskbar attention follows enabled notifications. The caller supplies
// window state: flashing an already-active window is noise (the orange
// tab is visible), while minimized/background/hidden windows get a
// limited OS taskbar flash. Windows' own foreground-attention default
// (ForegroundFlashCount) is 7 flashes, then the button stays
// highlighted. The caller reads the user's actual setting via
// SPI_GETFOREGROUNDFLASHCOUNT; this constant is only the fallback
// when that query fails.
inline constexpr unsigned kTaskbarFlashCount = 7;
inline bool shouldFlashTaskbar(Kind kind, bool enabled,
                               bool windowVisible,
                               bool windowActive,
                               bool windowMinimized) {
    if (!enabled || kind == Kind::None) return false;
    return !windowVisible || windowMinimized || !windowActive;
}

class Tracker {
public:
    // Observe the latest state of one session. Returns the
    // notification to show, or None for baseline / duplicate /
    // suppressed / non-notifiable transitions. Always records the
    // state as the new baseline; it never touches the cooldown.
    // Cooldown per session+kind (allowNotification): status/unread
    // can flap on overview ticks (working<->idle, unread cleared
    // then set again), re-firing the same toast every few seconds
    // while unseen (boss 2026-12-26: same message flashing ~6s).
    // One toast per session+kind per cooldown window; a
    // different kind (error after completed) still fires.
    static constexpr long long kCooldownMs = 120000;

    Kind observe(const std::string &host, const std::string &session,
                 const SessionState &next, bool suppress = false,
                 Kind *suppressedKind = nullptr) {
        std::string key = host + '\x1f' + session;
        auto it = states_.find(key);
        const bool firstSight = it == states_.end();
        const SessionState prev = firstSight ? next : it->second;
        // Handled: unread actually clearing while idle/stopped.
        // Idle+unread=false alone is NOT handling: overview
        // churn (title/cwd/branch diff) re-observes that state
        // repeatedly, and arming handled there let a later
        // status flap re-fire the same completion after the
        // cooldown (boss 2026-12-29, viewed then re-notified
        // with no session update). Working->idle unread=false
        // is the completion itself, also not handling.
        const bool idleLike = next.status == "idle" ||
                              next.status == "stopped";
        const bool prevIdleLike = prev.status == "idle" ||
                                  prev.status == "stopped";
        if (!firstSight && idleLike && !next.unread &&
            ((prevIdleLike && prev.unread) ||
             prev.status == "needsYou" || prev.status == "error"))
            markHandled(session);
        // New output while idle after handling is a new
        // episode; the same unread rise while unhandled is
        // the flap that re-fired duplicates.
        if (prevIdleLike && !prev.unread && next.status == "idle" &&
            next.unread) {
            auto ep = notifiedEpisode_.find(
                session + '\x1f' +
                std::to_string(int(Kind::Completed)));
            if (ep != notifiedEpisode_.end() && ep->second.handled &&
                (ep->second.host.empty() || ep->second.host == host) &&
                !(next.unreadSince != 0 &&
                  next.unreadSince == ep->second.unreadSince))
                notifiedEpisode_.erase(ep);
        }
        // Busy ends an episode only if it was handled. An
        // unhandled busy flap (status oscillation, lagging
        // duplicate identity canonicalised to the same host,
        // periodic agent work while unread) keeps the latch,
        // so the next idle cannot re-notify or re-flash.
        if (next.status == "working" || next.status == "starting") {
            for (auto ep = notifiedEpisode_.begin();
                 ep != notifiedEpisode_.end();) {
                if (ep->second.handled &&
                    (ep->second.host.empty() ||
                     ep->second.host == host) &&
                    ep->first.rfind(session + '\x1f', 0) == 0)
                    ep = notifiedEpisode_.erase(ep);
                else
                    ++ep;
            }
        }
        if (firstSight) {
            states_.emplace(key, next);
            if (suppress) markHandled(session);
            return Kind::None; // baseline on first sight
        }
        Kind kind = classify(prev, next);
        it->second = next;
        if (suppress) {
            markHandled(session);
            return Kind::None;
        }
        if (kind == Kind::None) return Kind::None;
        if (notifiedEpisode_.count(
                session + '\x1f' + std::to_string(int(kind)))) {
            if (suppressedKind) *suppressedKind = kind;
            return Kind::None;
        }
        // Tombstone: same unread_since version already
        // delivered once. Viewing + overview/status flap
        // (unread false->true, working->idle) replays the
        // same completion; it must never re-notify/re-flash.
        // A genuine new completion carries a new version.
        if (kind == Kind::Completed && next.unreadSince != 0) {
            auto tomb = deliveredUnreadSince_.find(session);
            if (tomb != deliveredUnreadSince_.end() &&
                tomb->second == next.unreadSince) {
                if (suppressedKind) *suppressedKind = kind;
                return Kind::None;
            }
        }
        return kind;
    }

    // User viewed the session (markViewed path): episodes for
    // it are handled, so a later busy cycle can notify again.
    void markHandled(const std::string &session) {
        bool any = false;
        for (auto &ep : notifiedEpisode_) {
            if (ep.first.rfind(session + '\x1f', 0) == 0) {
                ep.second.handled = true;
                any = true;
            }
        }
        if (!any) {
            // Viewing a completion that never notified (it was
            // suppressed) still arms handled, so the next busy
            // cycle clears it and can notify normally.
            notifiedEpisode_[session + '\x1f' +
                             std::to_string(int(Kind::Completed))] =
                Episode{"", true, 0};
        }
    }

    // Notification category/global switch off: latch the
    // episode as unhandled so enabling the switch later does
    // not replay a stale completion on the next flap.
    void noteUndelivered(const std::string &host,
                         const std::string &session, Kind kind) {
        if (kind == Kind::None) return;
        notifiedEpisode_[session + '\x1f' +
                         std::to_string(int(kind))] =
            Episode{host, false, 0};
    }

    // Called only after global and per-kind notification settings
    // allow the event. Disabled or suppressed transitions still
    // update the state baseline without consuming cooldown.
    bool allowNotification(const std::string &host,
                           const std::string &session,
                           Kind kind, long long nowMs,
                           long long unreadSince = 0) {
        if (kind == Kind::None) return false;
        // Cooldown is keyed by session+kind only, not host:
        // session ids are globally unique, and the same
        // session reported under two identities (local vs
        // self-node name) must share one cooldown even
        // when canonicalisation has not recognised the
        // duplicate yet (nodes event still in flight).
        std::string key = session + '\x1f' +
                          std::to_string(int(kind));
        // Already delivered/undelivered this episode: the
        // cooldown expiring must not re-arm it while
        // unhandled (observe normally gates this; keep
        // allowNotification safe on its own too).
        if (notifiedEpisode_.count(key)) return false;
        if (kind == Kind::Completed && unreadSince != 0) {
            auto tomb = deliveredUnreadSince_.find(session);
            if (tomb != deliveredUnreadSince_.end() &&
                tomb->second == unreadSince)
                return false;
        }
        auto it = lastNotified_.find(key);
        if (it != lastNotified_.end() &&
            nowMs - it->second < kCooldownMs)
            return false;
        lastNotified_[key] = nowMs;
        notifiedEpisode_[key] = Episode{host, false, unreadSince};
        if (kind == Kind::Completed && unreadSince != 0)
            deliveredUnreadSince_[session] = unreadSince;
        // Prune stale cooldown entries so the map stays
        // bounded now that retainOnly no longer erases them.
        for (auto e = lastNotified_.begin();
             e != lastNotified_.end();) {
            if (e->first != key &&
                nowMs - e->second >= kCooldownMs)
                e = lastNotified_.erase(e);
            else
                ++e;
        }
        return true;
    }

    // Forget sessions of `host` that are no longer present (overview
    // replaced the host's list), so a reappearing session baselines
    // instead of replaying.
    void retainOnly(const std::string &host,
                    const std::set<std::string> &sessions) {
        const std::string prefix = host + '\x1f';
        // Cooldown and episode entries survive a session
        // vanishing from one overview: a momentary drop
        // (reconnect, archive race) followed by reappearance
        // must not reset them and re-fire the same toast.
        // Stale cooldown entries are pruned in
        // allowNotification; an episode ends only after
        // handling plus a new busy cycle, and session ids
        // are not reused.
        (void)host;
        for (auto it = states_.begin(); it != states_.end();) {
            if (it->first.rfind(prefix, 0) == 0 &&
                sessions.count(it->first.substr(prefix.size())) == 0)
                it = states_.erase(it);
            else
                ++it;
        }
    }

private:
    std::map<std::string, SessionState> states_;
    // session US kind -> last delivered toast time (cooldown,
    // identity-independent).
    std::map<std::string, long long> lastNotified_;
    struct Episode {
        std::string host; // delivering identity
        bool handled = false;
        long long unreadSince = 0;
    };
    // session -> unread_since version last delivered as
    // Completed; never cleared (versions are monotonic
    // timestamps, session ids are not reused).
    std::map<std::string, long long> deliveredUnreadSince_;
    // session US kind -> episode; busy clears it only when
    // handled (viewed / unread cleared while idle).
    std::map<std::string, Episode> notifiedEpisode_;
};

} // namespace notify_logic
