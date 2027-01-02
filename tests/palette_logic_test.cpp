// Logic test for app/palette_logic.h — fuzzy scoring for the
// command palette / host switcher, node ordering, Ctrl+1..9 tab
// jumps, and which session a host switch focuses.
#include <cstdio>

#include "palette_logic.h"

using namespace palette_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main() {
    // Empty / whitespace query matches everything with score 0.
    CHECK(fuzzyScore("", "anything") == 0);
    CHECK(fuzzyScore("  ", "anything") == 0);
    // Non-subsequence does not match; order matters.
    CHECK(fuzzyScore("xyz", "xay") == -1);
    CHECK(fuzzyScore("ba", "ab") == -1);
    CHECK(fuzzyScore("abcd", "abc") == -1);
    // Case-insensitive, and query whitespace is ignored.
    CHECK(fuzzyScore("PI", "pi agent") > 0);
    CHECK(fuzzyScore("new pi", "newpi") > 0);
    CHECK(fuzzyScore("newpi", "new pi agent") > 0);
    // Exact beats prefix beats scattered; contiguous beats gapped.
    CHECK(fuzzyScore("pi", "pi") > fuzzyScore("pi", "pi agent"));
    CHECK(fuzzyScore("pi", "pi agent") > fuzzyScore("pi", "p...i"));
    CHECK(fuzzyScore("ab", "aab") > fuzzyScore("ab", "axb"));
    // Word boundaries and camelCase humps score up.
    CHECK(fuzzyScore("cp", "command palette") >
          fuzzyScore("cp", "xcommandxpalette"));
    CHECK(fuzzyScore("cc", "ClaudeCode") > fuzzyScore("cc", "claudexcode"));
    // Chinese matches whole characters; a partial-character query
    // (invalid UTF-8 bytes) must not match inside a character.
    CHECK(fuzzyScore("设置", "打开设置") > 0);
    CHECK(fuzzyScore("设", "设置") > fuzzyScore("设", "x设"));
    CHECK(fuzzyScore("\xe8\xae", "设置") == -1);
    // Full-width query letters fold to ASCII.
    CHECK(fuzzyScore("ｐｉ", "pi") > 0);

    // Node order: local, online paired, online unpaired, offline.
    CHECK(nodeRank(true, false, false, false) == 0);
    CHECK(nodeRank(false, false, true, true) == 1);
    CHECK(nodeRank(false, false, true, false) == 2);
    CHECK(nodeRank(false, false, false, true) == 3);
    CHECK(nodeRank(false, false, false, false) == 3);
    CHECK(nodeRank(false, true, false, false) == 0); // self pinned
    // Collapsed picker sections （已归档 / 已停止）: hidden by
    // default, shown when expanded or while searching.
    CHECK(!picker_logic::collapsedRowsVisible(false, false));
    CHECK(picker_logic::collapsedRowsVisible(true, false));
    CHECK(picker_logic::collapsedRowsVisible(false, true)); // search shows rows
    // Only unopened stopped direct sessions fold into 已停止：
    // open ones stay listed, mission members stay grouped,
    // and no other status folds.
    CHECK(picker_logic::foldsIntoStoppedSection("stopped", false, false));
    CHECK(!picker_logic::foldsIntoStoppedSection("stopped", true, false));
    CHECK(!picker_logic::foldsIntoStoppedSection("stopped", false, true));
    CHECK(!picker_logic::foldsIntoStoppedSection("idle", false, false));
    CHECK(!picker_logic::foldsIntoStoppedSection("working", false, false));
    CHECK(!picker_logic::foldsIntoStoppedSection("error", false, false));
    CHECK(!picker_logic::foldsIntoStoppedSection("needsYou", false, false));

    // K filter: @node anywhere, other terms are session text.
    {
        auto f = picker_logic::parseFilter("@HP pi");
        CHECK(f.nodeTerms.size() == 1 && f.nodeTerms[0] == "HP");
        CHECK(f.textTerms.size() == 1 && f.textTerms[0] == "pi");
        auto g = picker_logic::parseFilter("pi @HP");
        CHECK(g.nodeTerms == f.nodeTerms && g.textTerms == f.textTerms);
        auto h = picker_logic::parseFilter("  @  ");
        CHECK(h.empty()); // bare @ ignored mid-typing
        auto i = picker_logic::parseFilter("@HP");
        CHECK(i.nodeTerms.size() == 1 && i.textTerms.empty());
        auto c = picker_logic::parseFilter("pi +HP");
        CHECK(c.createTerms.size() == 1 && c.createTerms[0] == "HP");
        CHECK(c.textTerms.size() == 1 && c.textTerms[0] == "pi");
        auto j = picker_logic::parseFilter("hello world");
        CHECK(j.nodeTerms.empty() && j.textTerms.size() == 2);
    }

    // Ctrl+1..9 is a 1-based tab index, not "last tab" for 9.
    CHECK(jumpTabIndex(1, 3) == 0);
    CHECK(jumpTabIndex(3, 3) == 2);
    CHECK(jumpTabIndex(4, 3) == -1);
    CHECK(jumpTabIndex(9, 20) == 8);
    CHECK(jumpTabIndex(9, 5) == -1);
    CHECK(jumpTabIndex(0, 5) == -1);
    CHECK(jumpTabIndex(1, 0) == -1);

    // Host switch focuses needsYou/unread first, then error,
    // working, starting, idle, stopped; earliest wins ties.
    CHECK(pickSessionIndex({}) == -1);
    CHECK(pickSessionIndex({{"idle", false}}) == 0);
    CHECK(pickSessionIndex({{"idle", false}, {"needsYou", false}}) == 1);
    CHECK(pickSessionIndex({{"error", false}, {"idle", true}}) == 1);
    CHECK(pickSessionIndex({{"stopped", false}, {"idle", false}}) == 1);
    CHECK(pickSessionIndex({{"working", false}, {"starting", false}}) == 0);
    CHECK(pickSessionIndex({{"idle", false}, {"idle", false}}) == 0);

    // Local duplicate identity: hub-self / same-session hub path
    // canonicalises to "local" only while local connect is on.
    CHECK(isLocalDuplicateHost(true, false, true, false, false));
    CHECK(isLocalDuplicateHost(true, false, false, true, false));
    CHECK(isLocalDuplicateHost(true, false, false, false, true));
    CHECK(!isLocalDuplicateHost(true, true, true, true, true));
    CHECK(!isLocalDuplicateHost(false, false, true, true, true));
    CHECK(!isLocalDuplicateHost(true, false, false, false, false));
    CHECK(canonicalHostId("hub-self-id", true) == "local");
    CHECK(canonicalHostId("remote-id", false) == "remote-id");
    CHECK(skipDuplicateNotification(true, true));
    CHECK(!skipDuplicateNotification(true, false));
    CHECK(!skipDuplicateNotification(false, true));

    // H/K/P share P geometry: 640 wide, centred, top 56;
    // narrow windows shrink with a 360 floor.
    CHECK(kPanelWidth == 640 && kPanelTop == 56);
    CHECK(panelWidthFor(1280) == 640);
    CHECK(panelXFor(1280) == 320);
    CHECK(panelWidthFor(600) == 552);
    CHECK(panelXFor(600) == 24);
    CHECK(panelWidthFor(320) == 360);
    CHECK(panelXFor(320) == 0);

    if (failures == 0) std::printf("palette_logic_test: all checks passed\n");
    return failures == 0 ? 0 : 1;
}
