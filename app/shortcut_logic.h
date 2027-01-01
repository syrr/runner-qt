#pragma once
// Customizable shortcut bindings (boss 2026-12-25: Alt+T
// quick-create a cmd terminal tab). Bindings are canonical
// QKeySequence portable strings ("Alt+T"); empty = unbound.
// Validation + conflict rules are pure and unit-tested; the
// Qt layer canonicalizes through QKeySequence before calling.
#include <string>
#include <utility>
#include <vector>

namespace shortcut_logic {

struct Action {
    const char *id;          // QSettings key suffix
    const char *label;       // settings row label
    const char *defaultSeq;  // canonical, "" = unbound
};

inline std::vector<Action> actions() {
    return {
        {"newCmdTerminal", "新建 cmd 终端标签", "Alt+T"},
        {"newShellTerminal", "新建主机默认 shell 标签", ""},
        {"newAgent", "新建 pi 智能体标签", ""},
    };
}

// Built-in reserved sequences a custom binding may not take
// (classifyShortcut + terminal copy/paste/select). Alt+1..9
// and Ctrl+1..9 are generated below.
inline std::vector<std::string> reserved() {
    std::vector<std::string> out = {
        "Ctrl+Shift+P", "Ctrl+Shift+K", "Ctrl+Shift+H", "Ctrl+N",
        "Ctrl+Shift+W", "Ctrl+Shift+Z", "Ctrl+Shift+X", "Ctrl+Shift+R",
        "Ctrl+Shift+F", "Ctrl+Shift+A",
        "Ctrl+Shift+C", "Ctrl+C", "Ctrl+Shift+V", "Ctrl+V", "Ctrl+,",
        "Ctrl+Tab", "Ctrl+Shift+Tab", "Alt+W",
        "Ctrl+Shift+\\", "Ctrl+Shift+-",
        "Ctrl+Shift+[", "Ctrl+Shift+]",
    };
    for (char d = '1'; d <= '9'; ++d) {
        out.push_back(std::string("Alt+") + d);
        out.push_back(std::string("Ctrl+") + d);
    }
    return out;
}

// "" = valid (including empty/unbound); otherwise a
// user-facing reason. A binding must carry Ctrl or Alt
// (a bare key would steal terminal typing), and Ctrl+Alt
// is AltGr on Windows and must reach the terminal/IME.
inline std::string validate(const std::string &seq) {
    if (seq.empty()) return "";
    bool ctrl = seq.rfind("Ctrl+", 0) == 0 ||
                seq.find("+Ctrl+") != std::string::npos;
    bool alt = seq.rfind("Alt+", 0) == 0 ||
               seq.find("+Alt+") != std::string::npos;
    if (ctrl && alt)
        return "Ctrl+Alt 是 AltGr，不能用作快捷键";
    if (!ctrl && !alt)
        return "快捷键必须带 Ctrl 或 Alt";
    return "";
}

// Conflict against reserved built-ins and the other custom
// bindings (id -> seq). Returns "" or a user-facing reason.
inline std::string conflict(
    const std::string &id, const std::string &seq,
    const std::vector<std::pair<std::string, std::string>> &custom) {
    if (seq.empty()) return "";
    for (const auto &r : reserved())
        if (seq == r) return "与内置快捷键冲突：" + seq;
    for (const auto &kv : custom)
        if (kv.first != id && kv.second == seq)
            return "与另一自定义快捷键冲突：" + seq;
    return "";
}

} // namespace shortcut_logic
