#pragma once
// Viewport-size controller banner (iOS Runner15 parity): the
// host grid size is owned by one controller; when it is not us,
// show who holds it plus a take-over button instead of silently
// rendering at a foreign size. Pure logic, unit-tested.
#include <string>

namespace controller_logic {

// kind: you | desktop | browser | none | "" (unknown/absent).
// Companion "desktop" = host desktop; local/delegate core
// already normalizes our own control to "you".
inline bool showBanner(const std::string &kind) {
    // "none" auto-takes (below) instead of asking the user
    // to click 接管尺寸 for a size nobody holds.
    return kind == "desktop" || kind == "browser";
}

// Nobody holds the size: a visible pane takes it over
// automatically (all paths: local terminal_take_back,
// delegate re-attach take_control --
// the core routes the one takeControl command). Cooldown
// stops a resized{none} echo loop if the take is refused;
// a later none event after the cooldown retries.
inline bool shouldAutoTakeControl(const std::string &kind,
                                  bool visible,
                                  long long nowMs,
                                  long long lastAttemptMs) {
    return kind == "none" && visible &&
           nowMs - lastAttemptMs >= 3000;
}

// Input rejected because another controller holds the
// terminal: the banner (who + 接管尺寸) already says it, so
// the raw daemon message must not also toast -- automatic
// DA/focus replies during snapshot load would surface it
// before the user typed anything. Only suppress when the
// pane's known controller explains it; unknown state still
// surfaces (translated by the caller).
inline bool suppressControlledElsewhereError(
        const std::string &tag, const std::string &message,
        const std::string &kind) {
    return tag == "input" &&
           message == "terminal is controlled elsewhere" &&
           (showBanner(kind) || kind == "none");
}

// A stopped session has no live terminal to control: user
// typing on its placeholder resumes it (attach then takes
// control per path) instead of sending input that the daemon
// rejects as controlled elsewhere. Automatic replies
// (DA/focus/colour-scheme) must never resume a session.
inline bool shouldAutoResumeOnInput(const std::string &status,
                                    bool userInitiated) {
    return status == "stopped" && userInitiated;
}

inline std::string bannerText(const std::string &kind,
                              const std::string &name) {
    if (kind == "desktop")
        return "终端尺寸由主机桌面控制";
    if (kind == "browser")
        return "终端尺寸由 " +
               (name.empty() ? std::string("其他设备") : name) +
               " 控制";
    if (kind == "none")
        return "终端尺寸无人控制";
    return "";
}

} // namespace controller_logic
