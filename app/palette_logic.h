#pragma once

// Pure logic for the command palette (Ctrl+Shift+P) and the host
// switcher (Ctrl+Shift+H), kept free of Qt so it can be unit-tested
// (tests/palette_logic_test.cpp). The widget side lives in
// app/main.cpp. Text is UTF-8; matching works on code points so a
// Chinese query matches whole characters, never partial bytes.
#include <algorithm>
#include <cstdint>
#include <string>
#include <utility>
#include <vector>

namespace palette_logic {

// H (host) / K (sessions) / P (palette) share one panel
// geometry: P's width and top offset, horizontally centred
// (boss 2026-12-29). The compact new-session and split
// pickers keep their anchored geometry.
inline constexpr int kPanelWidth = 640;
inline constexpr int kPanelTop = 56;
inline int panelWidthFor(int windowWidth) {
    return std::clamp(kPanelWidth, 360,
                      std::max(360, windowWidth - 48));
}
inline int panelXFor(int windowWidth) {
    return std::max(0, (windowWidth - panelWidthFor(windowWidth)) / 2);
}

inline std::vector<uint32_t> decodeUtf8(const std::string &s) {
    std::vector<uint32_t> out;
    for (size_t i = 0; i < s.size();) {
        unsigned char c = static_cast<unsigned char>(s[i]);
        uint32_t cp = 0;
        size_t len = 0;
        if (c < 0x80) { cp = c; len = 1; }
        else if ((c & 0xE0) == 0xC0) { cp = c & 0x1F; len = 2; }
        else if ((c & 0xF0) == 0xE0) { cp = c & 0x0F; len = 3; }
        else if ((c & 0xF8) == 0xF0) { cp = c & 0x07; len = 4; }
        if (len == 0 || i + len > s.size()) { // invalid byte: keep as-is
            out.push_back(c);
            ++i;
            continue;
        }
        bool ok = true;
        for (size_t k = 1; k < len; ++k) {
            unsigned char cc = static_cast<unsigned char>(s[i + k]);
            if ((cc & 0xC0) != 0x80) { ok = false; break; }
            cp = (cp << 6) | (cc & 0x3F);
        }
        if (!ok) {
            out.push_back(c);
            ++i;
            continue;
        }
        out.push_back(cp);
        i += len;
    }
    return out;
}

inline uint32_t lowerCp(uint32_t cp) {
    if (cp >= 'A' && cp <= 'Z') return cp - 'A' + 'a';
    // Full-width ASCII letters/digits fold to plain ASCII so a
    // query typed with an IME in full-width mode still matches.
    if (cp >= 0xFF21 && cp <= 0xFF3A) return cp - 0xFF21 + 'a';
    if (cp >= 0xFF41 && cp <= 0xFF5A) return cp - 0xFF41 + 'a';
    if (cp >= 0xFF10 && cp <= 0xFF19) return cp - 0xFF10 + '0';
    return cp;
}

inline bool isSeparator(uint32_t cp) {
    switch (cp) {
    case ' ': case '-': case '_': case '.': case '/': case '\\':
    case ':': case ';': case ',': case '(': case ')': case '[':
    case ']': case '|': case 0x00B7 /* · */: case 0x3001 /* 、 */:
    case 0xFF08: case 0xFF09: // full-width parentheses
        return true;
    default:
        return false;
    }
}

// Fuzzy subsequence score: -1 when `query` is not a subsequence of
// `text` (case-insensitive, query whitespace ignored), 0 for an
// empty query, otherwise higher is better. Contiguous runs, word
// boundaries, camelCase humps and exact/prefix matches score up;
// gaps and a late first match score down. Optimal alignment via DP
// (greedy earliest-match would miss the contiguous run in "aab"
// for query "ab"); inputs are palette-sized, so O(n*m) is fine.
inline int fuzzyScore(const std::string &query, const std::string &text) {
    std::vector<uint32_t> q;
    for (uint32_t cp : decodeUtf8(query))
        if (cp != ' ' && cp != '\t') q.push_back(lowerCp(cp));
    if (q.empty()) return 0;
    std::vector<uint32_t> orig = decodeUtf8(text);
    std::vector<uint32_t> t;
    t.reserve(orig.size());
    for (uint32_t cp : orig) t.push_back(lowerCp(cp));
    const int n = int(q.size()), m = int(t.size());
    if (n > m) return -1;

    auto charBonus = [&](int j) {
        int bonus = 10; // base per matched character
        if (j == 0) bonus += 25;
        else if (isSeparator(orig[j - 1])) bonus += 20;
        else if (orig[j - 1] >= 'a' && orig[j - 1] <= 'z' &&
                 orig[j] >= 'A' && orig[j] <= 'Z')
            bonus += 15; // camelCase hump
        return bonus;
    };

    const int kNeg = -1000000;
    // prev[j]: best score matching q[..i-1] with q[i-1] at t[j].
    std::vector<int> prev(m, kNeg), cur(m, kNeg);
    for (int j = 0; j < m; ++j)
        if (t[j] == q[0])
            prev[j] = charBonus(j) - std::min(j, 10); // late start
    for (int i = 1; i < n; ++i) {
        std::fill(cur.begin(), cur.end(), kNeg);
        // gapped: best prev[k] - (j-k-1) over k <= j-2 (one point
        // per skipped character); extending from k = j-1 instead
        // earns the contiguous bonus. Both fold into running maxima.
        int gapped = kNeg;
        for (int j = 0; j < m; ++j) {
            if (j >= 2) {
                int decayed = gapped == kNeg ? kNeg : gapped - 1;
                int fresh = prev[j - 2] > kNeg / 2 ? prev[j - 2] - 1 : kNeg;
                gapped = std::max(decayed, fresh);
            }
            int bestPrev = gapped;
            if (j > 0 && prev[j - 1] > kNeg / 2)
                bestPrev = std::max(bestPrev, prev[j - 1] + 30);
            if (t[j] == q[i] && bestPrev > kNeg / 2)
                cur[j] = bestPrev + charBonus(j);
        }
        prev.swap(cur);
    }
    int best = kNeg;
    for (int v : prev) best = std::max(best, v);
    if (best <= kNeg / 2) return -1;
    if (n == m) best += 100;       // exact match
    else if (std::equal(q.begin(), q.end(), t.begin())) best += 30;
    best -= std::min(m / 16, 8);   // prefer shorter haystacks, mildly
    return best;
}

// Node order shared by the picker and the host switcher:
// 本机 (pinned first even when the local daemon is not
// running yet, boss 2026-12-25) -> online paired ->
// online unpaired -> offline.
inline int nodeRank(bool isLocal, bool isSelf, bool online,
                    bool paired) {
    if (isLocal || isSelf) return 0;
    if (!online) return 3;
    return paired ? 1 : 2;
}

// One physical machine can appear under two host ids: the
// local runnerd pseudo-host ("local", shown as 本机) and the
// same daemon as the delegate self
// directory entry, shown under the machine name). While local
// connect is on, the self entry is a duplicate identity: its
// sessions are the local sessions, so notifications, tab
// dedup and the node label must canonicalise to "local"
// instead of opening a second tab under the machine name
// (boss 2026-12-29, Windows notification click).
inline bool isLocalDuplicateHost(bool localEnabled, bool hostIsLocal,
                                 bool hostIsSelf,
                                 bool sessionKnownLocally,
                                 bool hostSharesLocalSessions) {
    return localEnabled && !hostIsLocal &&
           (hostIsSelf || sessionKnownLocally ||
            hostSharesLocalSessions);
}

inline std::string canonicalHostId(const std::string &host,
                                   bool localDuplicate) {
    return localDuplicate ? std::string("local") : host;
}

// A duplicate-path report is dropped only when the local path
// already knows the session (its own report drives the
// notification); otherwise it is kept, canonicalised, so a
// stopped local daemon does not swallow the notification.
inline bool skipDuplicateNotification(bool localDuplicate,
                                      bool localPathKnowsSession) {
    return localDuplicate && localPathKnowsSession;
}

// Ctrl+1..9 jumps to the tab with that 1-based index (Ctrl+9 is
// the ninth tab, not the last). -1 when there is no such tab.
inline int jumpTabIndex(int digit, int tabCount) {
    if (digit < 1 || digit > 9) return -1;
    int index = digit - 1;
    return index < tabCount ? index : -1;
}

struct SessionState {
    std::string status; // working/starting/needsYou/idle/stopped/error
    bool unread = false;
};

// Which session of a node the host switcher focuses when none of
// its sessions is already open/active: the one most needing the
// user first (needsYou/unread, then error, working, starting,
// idle, stopped), earliest in list order on ties (callers pass
// agents before terminals, like the picker). -1 when empty.
inline int pickSessionIndex(const std::vector<SessionState> &sessions) {
    auto priority = [](const SessionState &s) {
        if (s.status == "needsYou" || s.unread) return 50;
        if (s.status == "error") return 40;
        if (s.status == "working") return 30;
        if (s.status == "starting") return 20;
        if (s.status == "stopped") return 0;
        return 10; // idle / unknown
    };
    int best = -1, bestPriority = -1;
    for (int i = 0; i < int(sessions.size()); ++i) {
        int p = priority(sessions[i]);
        if (p > bestPriority) {
            bestPriority = p;
            best = i;
        }
    }
    return best;
}

}  // namespace palette_logic

namespace picker_logic {
// Archived sessions are collapsed by default in the picker
// (boss 2026-12-25), and stopped sessions fold the same way
// (2027-01-02); a non-empty search always shows matching rows
// of a collapsed section so they stay findable without
// expanding first.
inline bool collapsedRowsVisible(bool expanded, bool searching) {
    return expanded || searching;
}

// Which sessions fold into a node's 已停止 section: stopped
// direct sessions that are not open. An open stopped session
// stays listed (it is in 已打开 and repeats under its node
// like any open session), and mission members stay under
// their mission, whose grouping is their context.
inline bool foldsIntoStoppedSection(const std::string &status,
                                    bool open,
                                    bool missionMember) {
    return status == "stopped" && !open && !missionMember;
}

// K-panel filter syntax (boss 2027-01-01): whitespace-separated
// terms; a term starting with '@' filters by node name, other
// terms filter session text. Order is free: "@HP pi" and
// "pi @HP" are the same. A bare "@" is ignored (mid-typing).
struct Filter {
    std::vector<std::string> nodeTerms;   // @node: filter node
    std::vector<std::string> createTerms; // +node: create there
    std::vector<std::string> textTerms;
    bool empty() const {
        return nodeTerms.empty() && createTerms.empty() &&
               textTerms.empty();
    }
};
inline Filter parseFilter(const std::string &query) {
    Filter out;
    std::string term;
    auto flush = [&] {
        if (term.empty()) return;
        if (term[0] == '@') {
            if (term.size() > 1)
                out.nodeTerms.push_back(term.substr(1));
        } else if (term[0] == '+') {
            if (term.size() > 1)
                out.createTerms.push_back(term.substr(1));
        } else {
            out.textTerms.push_back(term);
        }
        term.clear();
    };
    for (char c : query) {
        if (c == ' ' || c == '\t') flush();
        else term += c;
    }
    flush();
    return out;
}
}  // namespace picker_logic
