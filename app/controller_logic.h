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
    return kind == "desktop" || kind == "browser" ||
           kind == "none";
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
