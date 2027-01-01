#pragma once

// Pure logic for auto-update (GitHub Releases check), kept free of
// Qt so it can be unit-tested (tests/update_logic_test.cpp). The
// network / widget side lives in app/main.cpp.
#include <cctype>
#include <cstdint>
#include <string>
#include <vector>

namespace update_logic {

// Parse "v0.10.0" / "0.10" / "1.2.3-beta.1" into numeric parts.
// A leading v/V and any -prerelease / +build suffix are ignored
// (releases here are plain x.y.z; a prerelease tag would compare
// equal to its release, which is fine because /releases/latest
// never returns prereleases). Returns empty on garbage.
inline std::vector<long> parseVersion(const std::string &s) {
    std::vector<long> parts;
    size_t i = 0;
    while (i < s.size() && std::isspace(static_cast<unsigned char>(s[i])))
        ++i;
    if (i < s.size() && (s[i] == 'v' || s[i] == 'V')) ++i;
    if (i >= s.size() || !std::isdigit(static_cast<unsigned char>(s[i])))
        return {};
    while (i < s.size()) {
        if (!std::isdigit(static_cast<unsigned char>(s[i]))) break;
        long value = 0;
        while (i < s.size() &&
               std::isdigit(static_cast<unsigned char>(s[i]))) {
            value = value * 10 + (s[i] - '0');
            ++i;
        }
        parts.push_back(value);
        if (i < s.size() && s[i] == '.') {
            ++i;
            if (i >= s.size() ||
                !std::isdigit(static_cast<unsigned char>(s[i])))
                return {}; // trailing dot / empty component
            continue;
        }
        break;
    }
    // Anything left must be a -prerelease / +build suffix or
    // trailing whitespace.
    while (i < s.size() && std::isspace(static_cast<unsigned char>(s[i])))
        ++i;
    if (i < s.size() && s[i] != '-' && s[i] != '+') return {};
    return parts;
}

// -1 / 0 / +1; missing components count as 0 (0.10 == 0.10.0).
// Unparseable versions compare equal to everything, so a garbage
// tag never triggers an update prompt.
inline int compareVersions(const std::string &a, const std::string &b) {
    std::vector<long> pa = parseVersion(a), pb = parseVersion(b);
    if (pa.empty() || pb.empty()) return 0;
    size_t n = pa.size() > pb.size() ? pa.size() : pb.size();
    for (size_t i = 0; i < n; ++i) {
        long va = i < pa.size() ? pa[i] : 0;
        long vb = i < pb.size() ? pb[i] : 0;
        if (va != vb) return va < vb ? -1 : 1;
    }
    return 0;
}

inline bool isNewer(const std::string &candidate,
                    const std::string &current) {
    return compareVersions(candidate, current) > 0;
}

// Normalized display form: "v0.10.0" -> "0.10.0"; unparseable input
// is returned trimmed as-is.
inline std::string normalizeVersion(const std::string &s) {
    std::vector<long> parts = parseVersion(s);
    if (parts.empty()) return s;
    while (parts.size() < 3) parts.push_back(0);
    std::string out;
    for (size_t i = 0; i < parts.size(); ++i) {
        if (i) out += '.';
        out += std::to_string(parts[i]);
    }
    return out;
}

// Startup auto-check throttle: at most once per day. A last-check
// timestamp in the future (clock moved back) counts as due only
// after a day past it, i.e. not due — avoids a check loop.
inline bool autoCheckDue(bool enabled, int64_t lastCheckEpoch,
                         int64_t nowEpoch) {
    if (!enabled) return false;
    if (lastCheckEpoch <= 0) return true;
    return nowEpoch - lastCheckEpoch >= 24 * 3600;
}

// Download sources for a GitHub release-asset URL, in order:
// domestic mirrors first (boss's network reaches GitHub releases
// unreliably and ghfast.top stopped resolving 2026-12-21), direct
// GitHub last. Each mirror is a plain URL prefix. SHA-256
// verification gates applying, so a bad mirror can only fail the
// download, never substitute bytes.
inline const std::vector<std::string> &mirrorPrefixes() {
    static const std::vector<std::string> prefixes = {
        "https://gh-proxy.com/",
        "https://gh-proxy.org/",
        "https://ghfast.top/",
    };
    return prefixes;
}

// Total download attempts: every mirror, then direct.
inline int downloadAttemptCount() {
    return static_cast<int>(mirrorPrefixes().size()) + 1;
}

inline bool isDirectAttempt(int attempt) {
    return attempt >= static_cast<int>(mirrorPrefixes().size());
}

// Short label for status text, e.g. "gh-proxy.com 镜像".
inline std::string attemptLabel(int attempt) {
    if (isDirectAttempt(attempt)) return "GitHub 直连";
    const std::string &prefix = mirrorPrefixes()[attempt];
    // Strip scheme and trailing slash: https://gh-proxy.com/ -> gh-proxy.com
    size_t begin = prefix.find("://");
    begin = begin == std::string::npos ? 0 : begin + 3;
    size_t end = prefix.find('/', begin);
    return prefix.substr(begin, end - begin) + " 镜像";
}

inline std::string mirrorUrl(const std::string &assetUrl, int attempt) {
    if (isDirectAttempt(attempt)) return assetUrl;
    return mirrorPrefixes()[attempt] + assetUrl;
}

// Update-check sources, in order: direct GitHub API first (its
// asset digest is the trusted hash anchor), then the same
// mirrors prefixing the API URL. Unauthenticated api.github.com
// is rate-limited per IP (403/429, boss hit it 2026-12-29) and
// the mirrors proxy + cache the API JSON, so a limited or
// unreachable direct check falls through instead of failing.
// Verified live 2026-12-29: gh-proxy.com/.org return the
// releases/latest JSON for the prefixed API URL.
inline const std::string &latestReleaseApiUrl() {
    static const std::string url =
        "https://api.github.com/repos/syrr/runner-qt/releases/latest";
    return url;
}

inline int checkAttemptCount() {
    return static_cast<int>(mirrorPrefixes().size()) + 1;
}

inline bool isDirectCheckAttempt(int attempt) { return attempt <= 0; }

inline std::string checkUrl(int attempt) {
    if (isDirectCheckAttempt(attempt)) return latestReleaseApiUrl();
    return mirrorPrefixes()[attempt - 1] + latestReleaseApiUrl();
}

inline std::string checkAttemptLabel(int attempt) {
    if (isDirectCheckAttempt(attempt)) return "GitHub 直连";
    return attemptLabel(attempt - 1);
}

// Any non-200 (403/429 rate limit, 5xx, 0 = network error) or an
// unparseable 200 body moves to the next check source.
inline bool shouldFallbackCheck(int httpStatus, bool parseOk) {
    return httpStatus != 200 || !parseOk;
}

// Canonical release-asset URL for this repo. A mirror-supplied
// check response is only trusted for discovery: asset URLs must
// be exactly the official ones (the download then re-prefixes
// mirrors itself), so a bad mirror cannot point the download at
// arbitrary bytes.
inline std::string canonicalAssetUrl(const std::string &tag,
                                     const std::string &name) {
    return "https://github.com/syrr/runner-qt/releases/download/" +
           tag + "/" + name;
}

inline bool isCanonicalAssetUrl(const std::string &url,
                                const std::string &tag,
                                const std::string &name) {
    return url == canonicalAssetUrl(tag, name);
}

inline bool isHexDigit(char c) {
    return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') ||
           (c >= 'A' && c <= 'F');
}

// First standalone 64-hex-digit SHA-256 in `text`, lowercased.
// Handles "SHA-256: <hash>", "<hash>  runner-qt-windows.zip"
// (sha256sum format) and GitHub's "sha256:<hash>" asset digest.
// A longer hex run is not a hash and is skipped.
inline std::string extractSha256(const std::string &text) {
    for (size_t i = 0; i < text.size();) {
        if (!isHexDigit(text[i])) {
            ++i;
            continue;
        }
        size_t j = i;
        while (j < text.size() && isHexDigit(text[j])) ++j;
        if (j - i == 64) {
            std::string hash = text.substr(i, 64);
            for (char &c : hash)
                c = static_cast<char>(
                    std::tolower(static_cast<unsigned char>(c)));
            return hash;
        }
        i = j;
    }
    return {};
}

inline bool sha256Matches(const std::string &expected,
                          const std::string &actual) {
    std::string e = extractSha256(expected);
    std::string a = extractSha256(actual);
    return !e.empty() && e == a;
}

// Update flow (boss 2026-12-28): a check that finds a newer
// release starts downloading immediately — progress inline in
// Settings → 关于, no download button and no progress dialog.
// Applying still waits for an explicit 「重启」 click once the
// download is verified. A version the user dismissed
// （忽略此版本） is not auto-downloaded by the startup check,
// but a manual check overrides the dismissal.
inline bool shouldAutoDownload(bool manual, bool dismissed,
                               bool alreadyDownloaded,
                               bool downloading) {
    return !alreadyDownloaded && !downloading &&
           (manual || !dismissed);
}

// Which update surface state the banner / About page shows:
// progress bar while Downloading, 「重启」 button once
// Downloaded, plain availability otherwise.
enum class UpdatePhase { None, Available, Downloading, Downloaded };

inline UpdatePhase updatePhase(bool available, bool downloading,
                               bool downloaded) {
    if (downloading) return UpdatePhase::Downloading;
    if (available && downloaded) return UpdatePhase::Downloaded;
    if (available) return UpdatePhase::Available;
    return UpdatePhase::None;
}

// Download-finished prompt (boss 2027-01-01): like the
// viewport 接管尺寸 banner, the top banner with its
// 「重启更新」 button is the restart prompt — not only the
// Settings → 关于 button. Show it on completion (and again
// when Settings closes over it) even if this version was
// dismissed before a manual check overrode that dismissal;
// only an explicit 忽略此版本 during this download, or
// after it finished, keeps it hidden.
inline bool showDownloadedBanner(bool dismissedThisDownload) {
    return !dismissedThisDownload;
}

} // namespace update_logic
