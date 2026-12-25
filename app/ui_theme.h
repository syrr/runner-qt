#pragma once
// Runtime light/dark switch for custom-painted surfaces
// (titlebar tabs, picker/palette delegates). Stylesheet-driven
// widgets switch via kLightStyle/kDarkStyle (light_style.h);
// painters read these tokens so both channels stay in sync.
// Dark surfaces derive from boss's One Half Dark background
// #40434B; brand amber frame/underline retained in both.
#include <QColor>

namespace uitheme {
inline bool &darkRef() {
    static bool dark = false;
    return dark;
}
inline bool dark() { return darkRef(); }
inline void setDark(bool on) { darkRef() = on; }

inline QColor fg() { return dark() ? QColor(0xdc, 0xdf, 0xe4) : QColor(0x1c, 0x1d, 0x22); }
inline QColor fg2() { return dark() ? QColor(0xa7, 0xad, 0xb8) : QColor(0x3c, 0x3e, 0x47); }
inline QColor muted() { return dark() ? QColor(0x8b, 0x91, 0x9d) : QColor(0x8a, 0x8d, 0x99); }
inline QColor faint() { return dark() ? QColor(0x6e, 0x74, 0x80) : QColor(0xc3, 0xc6, 0xcf); }
inline QColor selBg() { return dark() ? QColor(0x4b, 0x4f, 0x59) : QColor(0xd6, 0xd9, 0xe0); }
inline QColor hoverBg() { return dark() ? QColor(0x45, 0x49, 0x54) : QColor(0xee, 0xf0, 0xf3); }
// Picker node-section header band: flat, one layer -- a
// slightly deeper tone + hairlines, no card/shadow (boss
// 2026-12-25 node 分区 clearer). Light warm to match titlebar.
inline QColor sectionBg() { return dark() ? QColor(0x38, 0x3b, 0x43) : QColor(0xf6, 0xec, 0xdd); }
inline QColor titleBg() { return dark() ? QColor(0x40, 0x43, 0x4b) : QColor(0xf3, 0xe7, 0xd7); }
inline QColor titleLine() { return dark() ? QColor(0x55, 0x58, 0x61) : QColor(0xe3, 0xc9, 0xa8); }
inline QColor activeTabBg() { return dark() ? QColor(0x4b, 0x4f, 0x59) : QColor(0xff, 0xfa, 0xf2); }
inline QColor tabHoverBg() { return dark() ? QColor(0x45, 0x49, 0x54) : QColor(0xef, 0xe0, 0xcb); }
inline QColor sep() { return dark() ? QColor(0x55, 0x58, 0x61) : QColor(0xb9, 0xbc, 0xc6); }
// Status green ONLY (working / direct route / detected /
// open hint). Brand/action surfaces use amber() below --
// the old accent() name let brand chrome drift green.
inline QColor statusGreen() { return dark() ? QColor(0x98, 0xc3, 0x79) : QColor(0x00, 0xa6, 0x6a); }
inline QColor amber() { return QColor(0xd9, 0x77, 0x06); }
inline QColor needsYou() { return dark() ? QColor(0xe5, 0xc0, 0x7b) : QColor(0xe0, 0x7b, 0x00); }
// Node-name host colours (design A): muted hues readable on
// both the warm light titlebar (#f3e7d7 / active #fffaf2) and
// One Half Dark (#40434b / active #4b4f59). Slot 0 = local
// (teal-green, as in the mockup boss approved); slots 1..11 are
// assigned sequentially in first-seen order, persisted
// (title_tabs_logic.h) -- hash slots collided in practice. Text
// only -- no bar/dot/underline, boss ruled those messy.
inline QColor hostColor(int index) {
    static const QColor kLight[12] = {
        QColor(0x0f, 0x76, 0x6e), // 0 local teal (fixed)
        QColor(0x6d, 0x4f, 0xc2), // purple
        QColor(0xb4, 0x53, 0x09), // burnt orange
        QColor(0x25, 0x63, 0xa8), // blue
        QColor(0xa0, 0x3d, 0x7a), // plum
        QColor(0x3f, 0x7d, 0x2c), // green
        QColor(0xb0, 0x3a, 0x2e), // rust red
        QColor(0x8a, 0x6d, 0x1a), // ochre
        QColor(0x0e, 0x7a, 0x9e), // cyan-blue
        QColor(0x9e, 0x2a, 0x5e), // magenta-red
        QColor(0x4a, 0x5d, 0xc2), // indigo
        QColor(0x5d, 0x7a, 0x1e), // olive
    };
    static const QColor kDark[12] = {
        QColor(0x5e, 0xc8, 0xb8),
        QColor(0xb4, 0x9a, 0xe8),
        QColor(0xe8, 0xa3, 0x5c),
        QColor(0x7a, 0xb3, 0xe8),
        QColor(0xe0, 0x8a, 0xc0),
        QColor(0x9c, 0xcc, 0x7a),
        QColor(0xe8, 0x8a, 0x7a),
        QColor(0xe3, 0xc5, 0x6b),
        QColor(0x6b, 0xc7, 0xe3),
        QColor(0xe8, 0x7a, 0xb0),
        QColor(0x93, 0xa5, 0xe8),
        QColor(0xb5, 0xc9, 0x6b),
    };
    int i = ((index % 12) + 12) % 12;
    return dark() ? kDark[i] : kLight[i];
}
}  // namespace uitheme
