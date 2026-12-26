#pragma once

// Pure session-state transition detection for Windows notifications,
// kept free of Qt so it can be unit-tested (tests/notify_logic_test.cpp)
// The UI feeds it every state it already receives
// via overview/status events; no extra hub requests are made.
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
#include <map>
#include <set>
#include <string>

namespace notify_logic {

enum class Kind { None, Completed, NeedsYou, Error };

struct SessionState {
    std::string status; // idle | starting | working | needsYou |
                        // error | stopped (unknown values pass through)
    bool unread = false;
    bool operator==(const SessionState &o) const {
        return status == o.status && unread == o.unread;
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

// Taskbar attention is for states that need the user to act,
// not ordinary completion. The caller supplies window state:
// flashing an already-active window is noise (the orange tab
// is visible), while minimized/background/hidden windows get
// the OS taskbar flash until brought to the foreground.
inline bool shouldFlashTaskbar(Kind kind, bool enabled,
                               bool windowVisible,
                               bool windowActive,
                               bool windowMinimized) {
    if (!enabled) return false;
    if (kind != Kind::NeedsYou && kind != Kind::Error)
        return false;
    return !windowVisible || windowMinimized || !windowActive;
}

class Tracker {
public:
    // Observe the latest state of one session. Returns the
    // notification to show, or None for baseline / duplicate /
    // suppressed / non-notifiable transitions. Always records the
    // state as the new baseline.
    // Cooldown per session+kind: status/unread can flap on
    // overview ticks (working<->idle, unread cleared then set
    // again), re-firing the same toast every few seconds while
    // unseen (boss 2026-12-26: same message flashing ~6s).
    // One toast per session+kind per cooldown window; a
    // different kind (error after completed) still fires.
    static constexpr long long kCooldownMs = 120000;

    Kind observe(const std::string &host, const std::string &session,
                 const SessionState &next, bool suppress = false,
                 long long nowMs = -1) {
        std::string key = host + '\x1f' + session;
        auto it = states_.find(key);
        if (it == states_.end()) {
            states_.emplace(key, next);
            return Kind::None; // baseline on first sight
        }
        Kind kind = classify(it->second, next);
        it->second = next;
        if (suppress || kind == Kind::None) return Kind::None;
        if (nowMs >= 0) {
            std::string ckey = key + '\x1f' +
                               std::to_string(int(kind));
            auto cit = lastNotified_.find(ckey);
            if (cit != lastNotified_.end() &&
                nowMs - cit->second < kCooldownMs)
                return Kind::None;
            lastNotified_[ckey] = nowMs;
        }
        return kind;
    }

    // Forget sessions of `host` that are no longer present (overview
    // replaced the host's list), so a reappearing session baselines
    // instead of replaying.
    void retainOnly(const std::string &host,
                    const std::set<std::string> &sessions) {
        const std::string prefix = host + '\x1f';
        for (auto it = lastNotified_.begin();
             it != lastNotified_.end();) {
            // key = host US session US kind
            bool mine = it->first.rfind(prefix, 0) == 0;
            std::string session;
            if (mine) {
                std::string rest =
                    it->first.substr(prefix.size());
                session = rest.substr(0, rest.rfind('\x1f'));
            }
            if (mine && sessions.count(session) == 0)
                it = lastNotified_.erase(it);
            else
                ++it;
        }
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
    std::map<std::string, long long> lastNotified_;
};

} // namespace notify_logic
