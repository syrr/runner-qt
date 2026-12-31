#include "runnerd_logic.h"
#include <cassert>
#include <cstdio>
using namespace runnerd_logic;
int main() {
    assert(decide(true, false, false) == Source::Running);
    assert(decide(true, true, true) == Source::Running);
    assert(decide(false, true, true) == Source::ExeDir);
    assert(decide(false, false, true) == Source::OfficialCopy);
    assert(decide(false, false, false) == Source::Download);
    // Process present but IPC silent: never spawn a duplicate.
    assert(decide(false, true, true, true) ==
           Source::ProcessSilent);
    assert(decide(true, false, false, true) == Source::Running);
    auto c = officialCandidates("C:\\A", "C:\\L", "C:\\P");
    assert(c.size() == 3 && c[0].alreadyNamedRunnerd &&
           !c[1].alreadyNamedRunnerd);
    assert(c[0].path ==
           "C:\\A\\com.wycstudios.runner\\bin\\runnerd.exe");
    assert(officialCandidates("", "", "").empty());
    assert(isWindowsInstallerAsset(
        "Runner-Setup-0.23.1.20261230.0550-x64.exe"));
    assert(!isWindowsInstallerAsset(
        "Runner-Setup-0.23.1.20261230.0550-x64.exe.sig"));
    assert(!isWindowsInstallerAsset(
        "Runner-Setup-nightly.0eb95c7-x64.exe"));
    assert(!isWindowsInstallerAsset("Runner-0.23.1-x64.dmg"));
    assert(isCanonicalInstallerUrl(
        "https://github.com/yicheng47/runner/releases/download/"
        "v0.23.1/Runner-Setup-0.23.1.20261230.0550-x64.exe"));
    assert(!isCanonicalInstallerUrl(
        "https://evil.example/yicheng47/runner/releases/download/"
        "v0.23.1/Runner-Setup-0.23.1-x64.exe"));
    assert(!isCanonicalInstallerUrl(
        "https://github.com/yicheng47/runner/releases/download/"
        "v0.23.1/Runner_0.23.1_linux-x64.tar.gz"));
    assert(parseDigest("sha256:" + std::string(64, 'a')) ==
           std::string(64, 'a'));
    assert(parseDigest("sha256:xyz").empty());
    assert(parseDigest("").empty());
    auto args = daemonArgs("C:\\A\\com.wycstudios.runner", "C:\\H");
    assert(args.size() == 10 && args[3] == "C:\\A\\com.wycstudios.runner\\logs");
    assert(statusText(true, 42, true, true).find("42") !=
           std::string::npos);
    // Temp extract dir detection (boss 2026-12-31).
    assert(isUnderTempDir(
        "C:\\Users\\b\\AppData\\Local\\Temp\\7zO123\\x",
        "C:\\Users\\b\\AppData\\Local\\Temp"));
    assert(isUnderTempDir("c:/users/b/appdata/local/temp/7z",
                           "C:\\Users\\B\\AppData\\Local\\Temp\\"));
    assert(!isUnderTempDir("C:\\Tools\\runner-qt",
                            "C:\\Users\\b\\AppData\\Local\\Temp"));
    assert(!isUnderTempDir(
        "C:\\Users\\b\\AppData\\Local\\Temp2\\x",
        "C:\\Users\\b\\AppData\\Local\\Temp"));
    assert(!isUnderTempDir("", "C:\\Temp"));
    std::printf("runnerd-logic ok\n");
    return 0;
}
