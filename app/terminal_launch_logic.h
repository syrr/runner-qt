#pragma once
// How a new terminal launches (init.bat native launch): the
// own daemon accepts structured createShell fields
// (program + raw args tail + label, e.g. program "cmd",
// args "/k init.bat"), so on 本机 with backend "own" a
// built-in cmd / custom terminal starts natively and no
// command is typed into a default shell afterwards. The
// official daemon's StartShell cannot pick a shell, and
// remote hosts are not ours to extend, so everywhere else
// the historical behaviour stands exactly: createShell
// with no program, then command+args joined with one space
// injected once the shell opens. An empty command is the
// host default shell in both worlds (no program field,
// nothing to inject). Pure std::string so it is
// unit-testable without Qt.
#include <string>

namespace terminal_launch_logic {

struct Plan {
    bool native = false; // send program/args/label fields
    std::string program; // native only, verbatim
    std::string args;    // native only, raw tail verbatim
    std::string label;   // native only (custom terminal name)
    // Injection only: the line typed into the new default
    // shell; empty means nothing is typed.
    std::string pendingCommand;
};

inline Plan plan(const std::string &host,
                 const std::string &backend,
                 const std::string &command,
                 const std::string &args,
                 const std::string &label) {
    Plan out;
    const bool hasProgram =
        command.find_first_not_of(" \t") != std::string::npos;
    if (host == "local" && backend == "own" && hasProgram) {
        out.native = true;
        out.program = command;
        out.args = args;
        out.label = label;
    } else {
        out.pendingCommand =
            command + (args.empty() ? "" : " " + args);
    }
    return out;
}

} // namespace terminal_launch_logic
