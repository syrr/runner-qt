// Custom shortcut bindings: defaults, validation, conflicts.
#include "shortcut_logic.h"

#include <cstdio>

static int failures = 0;
#define CHECK(cond)                                                        \
    do {                                                                   \
        if (!(cond)) {                                                     \
            std::printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #cond);     \
            ++failures;                                                    \
        }                                                                  \
    } while (0)

int main() {
    auto actions = shortcut_logic::actions();
    CHECK(actions.size() == 3);
    CHECK(std::string(actions[0].id) == "newCmdTerminal");
    CHECK(std::string(actions[0].defaultSeq) == "Alt+T");

    CHECK(shortcut_logic::validate("").empty());
    CHECK(shortcut_logic::validate("Alt+T").empty());
    CHECK(shortcut_logic::validate("Ctrl+Shift+T").empty());
    CHECK(!shortcut_logic::validate("T").empty());
    CHECK(!shortcut_logic::validate("Shift+T").empty());
    CHECK(!shortcut_logic::validate("Ctrl+Alt+T").empty());

    std::vector<std::pair<std::string, std::string>> custom = {
        {"newCmdTerminal", "Alt+T"},
        {"newShellTerminal", ""},
        {"newAgent", "Alt+A"},
    };
    // Own current binding is not a conflict with itself.
    CHECK(shortcut_logic::conflict("newCmdTerminal", "Alt+T",
                                   custom).empty());
    // Another action's binding conflicts.
    CHECK(!shortcut_logic::conflict("newShellTerminal", "Alt+A",
                                    custom).empty());
    // Built-ins conflict, including generated digit jumps.
    CHECK(!shortcut_logic::conflict("newAgent", "Alt+W",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Ctrl+Shift+P",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Ctrl+Shift+Z",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Ctrl+Shift+X",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Ctrl+Shift+R",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Alt+3",
                                    custom).empty());
    CHECK(!shortcut_logic::conflict("newAgent", "Ctrl+9",
                                    custom).empty());
    // Empty never conflicts.
    CHECK(shortcut_logic::conflict("newAgent", "", custom).empty());
    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
