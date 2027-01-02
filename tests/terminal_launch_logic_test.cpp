#include "terminal_launch_logic.h"
#include <cassert>
#include <iostream>
int main() {
    using namespace terminal_launch_logic;
    // Own daemon, 本机, custom terminal (init.bat): native
    // structured fields, nothing typed into the shell.
    Plan p = plan("local", "own", "cmd", "/k init.bat", "init");
    assert(p.native);
    assert(p.program == "cmd");
    assert(p.args == "/k init.bat");
    assert(p.label == "init");
    assert(p.pendingCommand.empty());
    // Own daemon, 本机, built-in cmd row: native program
    // only (no args/label to send).
    p = plan("local", "own", "cmd", "", "");
    assert(p.native && p.program == "cmd");
    assert(p.args.empty() && p.label.empty());
    assert(p.pendingCommand.empty());
    // Own daemon, 本机, default shell: no program field,
    // nothing injected (daemon picks its default).
    p = plan("local", "own", "", "", "");
    assert(!p.native && p.pendingCommand.empty());
    // Official daemon, 本机, custom terminal: historical
    // injection, command+args joined with one space.
    p = plan("local", "official", "cmd", "/k init.bat", "init");
    assert(!p.native);
    assert(p.pendingCommand == "cmd /k init.bat");
    assert(p.program.empty() && p.args.empty() &&
           p.label.empty());
    // Official daemon, 本机, built-in cmd / default shell.
    p = plan("local", "official", "cmd", "", "");
    assert(!p.native && p.pendingCommand == "cmd");
    p = plan("local", "official", "", "", "");
    assert(!p.native && p.pendingCommand.empty());
    // Remote host: injection even while 本机 backend is own
    // (backend_ describes 本机 only).
    p = plan("hp", "own", "cmd", "/k init.bat", "init");
    assert(!p.native);
    assert(p.pendingCommand == "cmd /k init.bat");
    p = plan("hp", "own", "cmd", "", "");
    assert(!p.native && p.pendingCommand == "cmd");
    // Custom program with empty args keeps its label native.
    p = plan("local", "own", "pwsh", "", "work");
    assert(p.native && p.program == "pwsh" && p.args.empty() &&
           p.label == "work");
    // Whitespace-only command is no program: never sent as
    // a native program the daemon would reject.
    p = plan("local", "own", "  ", "", "");
    assert(!p.native);
    std::cout << "terminal_launch_logic ok\n";
}
