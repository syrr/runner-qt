// Logic test for app/update_logic.h — version comparison,
// once-a-day auto-check throttle, ghfast mirror URL, SHA-256
// extraction from release notes / .sha256 files / asset digests.
#include <cstdio>
#include <string>

#include "update_logic.h"

using namespace update_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main() {
    // Version comparison: numeric, not lexicographic (0.10 > 0.9).
    CHECK(isNewer("v0.10.0", "0.9.0"));
    CHECK(!isNewer("v0.9.0", "0.9.0"));
    CHECK(!isNewer("v0.8.9", "0.9.0"));
    CHECK(isNewer("1.0.0", "0.99.99"));
    CHECK(compareVersions("0.10", "0.10.0") == 0);
    CHECK(compareVersions("v2", "1.9.9") > 0);
    CHECK(compareVersions("  v0.10.1 ", "0.10.0") > 0);
    CHECK(compareVersions("0.10.0-beta.1", "0.9.0") > 0);
    // Garbage never looks newer (no prompt on a weird tag).
    CHECK(!isNewer("nightly", "0.9.0"));
    CHECK(!isNewer("", "0.9.0"));
    CHECK(!isNewer("v0.10.x", "0.9.0"));
    CHECK(!isNewer("v0.10.", "0.9.0"));
    CHECK(normalizeVersion("v0.10.0") == "0.10.0");
    CHECK(normalizeVersion("0.10") == "0.10.0");
    CHECK(normalizeVersion("nightly") == "nightly");

    // Auto-check throttle: once a day, toggle wins, first run due.
    const int64_t day = 24 * 3600;
    CHECK(autoCheckDue(true, 0, 100000));
    CHECK(!autoCheckDue(false, 0, 100000));
    CHECK(!autoCheckDue(true, 100000, 100000 + day - 1));
    CHECK(autoCheckDue(true, 100000, 100000 + day));
    CHECK(!autoCheckDue(true, 100000 + day, 100000)); // clock went back

    // Mirror URLs are plain prefixes; direct is the last attempt.
    const std::string asset =
        "https://github.com/syrr/runner-qt/releases/download/"
        "v0.10.0/runner-qt-windows.zip";
    CHECK(downloadAttemptCount() == 4);
    CHECK(mirrorUrl(asset, 0) == "https://gh-proxy.com/" + asset);
    CHECK(mirrorUrl(asset, 1) == "https://gh-proxy.org/" + asset);
    CHECK(mirrorUrl(asset, 2) == "https://ghfast.top/" + asset);
    CHECK(mirrorUrl(asset, 3) == asset);
    CHECK(!isDirectAttempt(0) && isDirectAttempt(3));
    CHECK(attemptLabel(0) == "gh-proxy.com 镜像");
    CHECK(attemptLabel(3) == "GitHub 直连");

    // Check sources: direct API first, mirrors prefix the API
    // URL after; rate limit / network / bad body fall through.
    CHECK(checkAttemptCount() == 4);
    CHECK(checkUrl(0) == latestReleaseApiUrl());
    CHECK(checkUrl(1) ==
          "https://gh-proxy.com/" + latestReleaseApiUrl());
    CHECK(checkUrl(2) ==
          "https://gh-proxy.org/" + latestReleaseApiUrl());
    CHECK(checkUrl(3) == "https://ghfast.top/" + latestReleaseApiUrl());
    CHECK(isDirectCheckAttempt(0) && !isDirectCheckAttempt(1));
    CHECK(checkAttemptLabel(0) == "GitHub 直连");
    CHECK(checkAttemptLabel(1) == "gh-proxy.com 镜像");
    CHECK(shouldFallbackCheck(403, true));  // rate limited
    CHECK(shouldFallbackCheck(429, true));
    CHECK(shouldFallbackCheck(0, false));   // network error
    CHECK(shouldFallbackCheck(502, false));
    CHECK(shouldFallbackCheck(200, false)); // unparseable body
    CHECK(!shouldFallbackCheck(200, true));
    // Mirror discovery cannot redirect the download elsewhere.
    CHECK(isCanonicalAssetUrl(asset, "v0.10.0",
                              "runner-qt-windows.zip"));
    CHECK(!isCanonicalAssetUrl(
        "https://evil.example/runner-qt-windows.zip", "v0.10.0",
        "runner-qt-windows.zip"));
    CHECK(!isCanonicalAssetUrl(asset, "v0.10.1",
                               "runner-qt-windows.zip"));
    CHECK(canonicalAssetUrl("v0.10.0",
                            "runner-qt-windows.zip.sha256") ==
          asset + ".sha256");

    // SHA-256 extraction: notes line, sha256sum file, API digest.
    const std::string hash =
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    CHECK(extractSha256("SHA-256: " + hash) == hash);
    CHECK(extractSha256(hash + "  runner-qt-windows.zip\n") == hash);
    CHECK(extractSha256("sha256:" + hash) == hash);
    std::string upper = hash;
    for (char &c : upper)
        if (c >= 'a' && c <= 'f') c = char(c - 'a' + 'A');
    CHECK(extractSha256(upper) == hash);
    // Not a hash: too short, or part of a longer hex run.
    CHECK(extractSha256("abc123").empty());
    CHECK(extractSha256(hash + "ab").empty());
    CHECK(extractSha256("no hash here").empty());
    CHECK(sha256Matches(hash, upper));
    CHECK(!sha256Matches(hash, std::string(64, '0')));
    CHECK(!sha256Matches("", hash));

    // Check-found-newer auto-downloads (boss 2026-12-28): manual
    // check always, startup check unless dismissed; never when
    // already downloaded or a download is running.
    CHECK(shouldAutoDownload(true, false, false, false));
    CHECK(shouldAutoDownload(true, true, false, false));
    CHECK(shouldAutoDownload(false, false, false, false));
    CHECK(!shouldAutoDownload(false, true, false, false));
    CHECK(!shouldAutoDownload(true, false, true, false));
    CHECK(!shouldAutoDownload(true, false, false, true));

    // Surface phase: progress while downloading, restart once
    // downloaded+verified.
    CHECK(updatePhase(false, false, false) == UpdatePhase::None);
    CHECK(updatePhase(true, false, false) ==
          UpdatePhase::Available);
    CHECK(updatePhase(true, true, false) ==
          UpdatePhase::Downloading);
    CHECK(updatePhase(true, false, true) ==
          UpdatePhase::Downloaded);
    CHECK(updatePhase(false, false, true) == UpdatePhase::None);

    // Downloaded banner: shown on completion / Settings close
    // unless 忽略此版本 was clicked during this download.
    CHECK(showDownloadedBanner(false));
    CHECK(!showDownloadedBanner(true));

    if (failures == 0) std::printf("update_logic_test: all ok\n");
    return failures ? 1 : 0;
}
