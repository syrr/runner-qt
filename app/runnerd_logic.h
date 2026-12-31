#pragma once
// Pure decisions for runnerd management (boss 2026-12-31):
// probe the IPC pipe first and keep the existing connect
// logic when it answers; only when it does not, look for a
// runnerd.exe beside our exe, copy one from an official
// Runner install, or (explicit settings action) download the
// official upstream installer. Upstream publishes no
// standalone runnerd.exe asset (verified 2026-12-31 against
// yicheng47/runner v0.23.1 + nightly asset lists): the
// Windows payload is Runner-Setup-<ver>-x64.exe (Inno), whose
// runner-agent-cli.exe is the same binary the official app
// copies to app-data bin\runnerd.exe (daemon mode is chosen
// by exe stem "runnerd", runner-cli/src/main.rs).
#include <string>
#include <vector>

namespace runnerd_logic {

inline const char *kPipePath = "\\\\.\\pipe\\com.wycstudios.runnerd";
inline const char *kMcpPipePath = "\\\\.\\pipe\\com.wycstudios.runner";
inline const char *kAppDataSubdir = "com.wycstudios.runner";
inline const char *kLatestReleaseApi =
    "https://api.github.com/repos/yicheng47/runner/releases/latest";

enum class Source {
    Running,      // IPC answered; touch nothing
    ProcessSilent,// runnerd process exists, IPC silent: wait,
                  // never spawn a duplicate or copy over it
    ExeDir,       // runnerd.exe beside runner-qt.exe
    OfficialCopy, // copy from an official install / app-data bin
    Download,     // no local source; upstream installer needed
};

inline Source decide(bool ipcAnswers, bool exeDirHasRunnerd,
                     bool officialSourceExists,
                     bool processRunning = false) {
    if (ipcAnswers) return Source::Running;
    if (processRunning) return Source::ProcessSilent;
    if (exeDirHasRunnerd) return Source::ExeDir;
    if (officialSourceExists) return Source::OfficialCopy;
    return Source::Download;
}

// Official locations that hold a usable daemon binary, in
// preference order. `appData` = %APPDATA%, `localAppData` =
// %LOCALAPPDATA%, `programFiles` = %ProgramFiles%. The
// app-data bin copy is already named runnerd.exe; install
// dirs hold runner-agent-cli.exe (renamed on copy).
struct Candidate {
    std::string path;
    bool alreadyNamedRunnerd;
};

inline std::vector<Candidate> officialCandidates(
    const std::string &appData, const std::string &localAppData,
    const std::string &programFiles) {
    std::vector<Candidate> out;
    if (!appData.empty())
        out.push_back({appData + "\\" + kAppDataSubdir +
                           "\\bin\\runnerd.exe",
                       true});
    if (!localAppData.empty())
        out.push_back({localAppData +
                           "\\Programs\\Runner\\runner-agent-cli.exe",
                       false});
    if (!programFiles.empty())
        out.push_back(
            {programFiles + "\\Runner\\runner-agent-cli.exe", false});
    return out;
}

// Companions the daemon expects beside itself (sideloaded
// ConPTY; absent = inbox conhost fallback upstream).
inline std::vector<std::string> companionNames() {
    return {"conpty.dll", "OpenConsole.exe"};
}

// Upstream Windows installer asset: Runner-Setup-<ver>-x64.exe
// (never the .sig, never nightly/arm64/dmg/linux assets).
inline bool isWindowsInstallerAsset(const std::string &name) {
    const std::string prefix = "Runner-Setup-";
    const std::string suffix = "-x64.exe";
    if (name.size() <= prefix.size() + suffix.size()) return false;
    if (name.compare(0, prefix.size(), prefix) != 0) return false;
    if (name.compare(name.size() - suffix.size(), suffix.size(),
                     suffix) != 0)
        return false;
    std::string mid = name.substr(
        prefix.size(), name.size() - prefix.size() - suffix.size());
    return mid.find("nightly") == std::string::npos;
}

// Only canonical upstream release URLs may be downloaded /
// executed, even if the API response is tampered with.
inline bool isCanonicalInstallerUrl(const std::string &url) {
    const std::string prefix =
        "https://github.com/yicheng47/runner/releases/download/";
    if (url.compare(0, prefix.size(), prefix) != 0) return false;
    std::string rest = url.substr(prefix.size());
    size_t slash = rest.find('/');
    if (slash == std::string::npos || slash == 0) return false;
    return isWindowsInstallerAsset(rest.substr(slash + 1));
}

// GitHub asset digest "sha256:<hex>" -> bare lowercase hex,
// empty when absent/malformed (then download must not run).
inline std::string parseDigest(const std::string &digest) {
    const std::string prefix = "sha256:";
    if (digest.compare(0, prefix.size(), prefix) != 0) return {};
    std::string hex = digest.substr(prefix.size());
    if (hex.size() != 64) return {};
    for (char c : hex) {
        bool ok = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
        if (!ok) return {};
    }
    return hex;
}

// Official daemon launch arguments (daemon_process::Launch):
// explicit roots + endpoints so a copy beside our exe serves
// the same app-data / pipe as the official app would.
inline std::vector<std::string> daemonArgs(
    const std::string &appDataDir, const std::string &homeDir) {
    return {"--app-data-dir", appDataDir,
            "--log-dir",      appDataDir + "\\logs",
            "--endpoint",     kPipePath,
            "--mcp-endpoint", kMcpPipePath,
            "--home-dir",     homeDir};
}

// Boss 2026-12-31: running from a 7z Temp extract dir --
// exe dir is ephemeral (cleaned on close, locked while
// running), so never copy/spawn runnerd there; use the
// official app-data bin location instead. Case-insensitive,
// slash-normalised, path-boundary aware.
inline bool isUnderTempDir(const std::string &exeDir,
                           const std::string &tempDir) {
    auto norm = [](std::string v) {
        for (char &c : v) {
            if (c == '/') c = '\\';
            if (c >= 'A' && c <= 'Z') c = char(c - 'A' + 'a');
        }
        while (v.size() > 3 && v.back() == '\\') v.pop_back();
        return v;
    };
    std::string dir = norm(exeDir), temp = norm(tempDir);
    if (dir.empty() || temp.empty()) return false;
    if (dir == temp) return true;
    return dir.size() > temp.size() &&
           dir.compare(0, temp.size(), temp) == 0 &&
           dir[temp.size()] == '\\';
}

inline std::string statusText(bool ipcAnswers, long long pid,
                              bool processRunning,
                              bool exeDirHasRunnerd) {
    if (ipcAnswers)
        return "运行中（IPC 已连接，PID " + std::to_string(pid) + "）";
    if (processRunning)
        return "进程存在但 IPC 未应答（可能正在启动或已卡住）";
    if (exeDirHasRunnerd) return "未运行（exe 目录已有 runnerd.exe）";
    return "未运行（exe 目录无 runnerd.exe）";
}

} // namespace runnerd_logic
