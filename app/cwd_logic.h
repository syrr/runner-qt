#pragma once
// Current-directory resolution for "复制当前目录" (tab/session
// right-click). Sources, best first:
//  1. Terminal pwd reported by the program itself (OSC 7
//     file:// URI, OSC 9;9 / OSC 1337 CurrentDir plain path)
//     via libghostty-vt GHOSTTY_TERMINAL_DATA_PWD -- follows
//     `cd` in shells that emit it and agent TUIs that report it.
//  2. Overview cwd (session's starting/project directory) --
//     always present for agent sessions, but does not follow cd.
// Pure std::string so it is unit-testable without Qt.
#include <string>

namespace cwd_logic {

inline int hexVal(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

inline std::string percentDecode(const std::string &in) {
    std::string out;
    out.reserve(in.size());
    for (size_t i = 0; i < in.size(); ++i) {
        if (in[i] == '%' && i + 2 < in.size() &&
            hexVal(in[i + 1]) >= 0 && hexVal(in[i + 2]) >= 0) {
            out += char(hexVal(in[i + 1]) * 16 + hexVal(in[i + 2]));
            i += 2;
        } else {
            out += in[i];
        }
    }
    return out;
}

// Decode a terminal-reported pwd into a plain path. OSC 7
// arrives as file://host/path (host may be empty/localhost or
// the remote node's name -- dropped either way, the path is
// what the user copies); Windows paths arrive /C:/... and are
// returned C:\... Plain paths (OSC 9;9, 1337) pass through.
inline std::string decodeReportedPwd(const std::string &raw) {
    std::string s = raw;
    const std::string scheme = "file://";
    if (s.rfind(scheme, 0) == 0) {
        std::string rest = s.substr(scheme.size());
        size_t slash = rest.find('/');
        s = slash == std::string::npos ? std::string()
                                       : rest.substr(slash);
        s = percentDecode(s);
    }
    // /C:/Users/... -> C:\Users\...
    if (s.size() >= 3 && s[0] == '/' &&
        ((s[1] >= 'A' && s[1] <= 'Z') ||
         (s[1] >= 'a' && s[1] <= 'z')) &&
        s[2] == ':') {
        s = s.substr(1);
        for (char &c : s)
            if (c == '/') c = '\\';
    }
    return s;
}

inline std::string choose(const std::string &reportedPwd,
                          const std::string &overviewCwd) {
    std::string decoded = decodeReportedPwd(reportedPwd);
    return decoded.empty() ? overviewCwd : decoded;
}

} // namespace cwd_logic
