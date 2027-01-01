#pragma once
// Agent auto-discovery, mirroring the official Runner catalog
// (crates/runner-core Runtime::ALL / command()): the same runtimes
// the host daemon knows how to launch, detected on THIS machine
// from PATH (PATHEXT-aware on Windows) plus the usual per-user
// install locations that PATH often misses (npm global, ~/.local/bin,
// ~/.bun/bin, ~/.cargo/bin, Scoop/Chocolatey shims, ~/.<agent>/bin).
//
// Scope honesty: discovery describes the local machine. It is exact
// for the local node / self host; for a remote node the picker
// intersects the user's disabled set with the host catalog's
// available+enabled runtimes (fetched via delegate catalog;
// boss 2027-01-01: new-session picker listed every agent).
// Settings shows the detected path / not-found state per agent and
// an enable toggle (official disabled_agents semantics: disabled
// agents stay configured but leave every picker).
#include <QDir>
#include <QFileInfo>
#include <QProcessEnvironment>
#include <QSet>
#include <QSettings>
#include <QString>
#include <QStringList>
#include <QVector>
#include <QElapsedTimer>
#include <QMutex>
#include <QMutexLocker>
#include <algorithm>

namespace agent_discovery {

struct AgentSpec {
    QString runtime; // protocol key, e.g. "claude-code"
    QString label;   // display name
    QString command; // executable base name, e.g. "claude"
};

struct Detected {
    AgentSpec spec;
    QString path; // empty = not found on this machine
    bool enabled = true;
    bool found() const { return !path.isEmpty(); }
};

// Official SETUP_ORDER (onboarding priority), Shell excluded.
inline QVector<AgentSpec> catalog() {
    return {
        {"claude-code", "Claude Code", "claude"},
        {"codex", "Codex", "codex"},
        {"antigravity", "Antigravity CLI", "agy"},
        {"pi", "pi", "pi"},
        {"copilot", "GitHub Copilot CLI", "copilot"},
        {"cursor", "Cursor", "cursor-agent"},
        {"opencode", "OpenCode v2", "opencode"},
        {"grok", "Grok", "grok"},
        {"trae", "TRAE CLI 2.0", "traecli"},
        {"omp", "oh-my-pi", "omp"},
    };
}

// Display name for a runtime key ("claude-code" ->
// "Claude Code"); unknown runtimes keep their key. Used as
// the forked session's name (boss 2026-12-29: fork must be
// named for the agent, not "<source title> (copy)").
inline QString labelForRuntime(const QString &runtime) {
    for (const auto &spec : catalog())
        if (spec.runtime == runtime) return spec.label;
    return runtime;
}

inline QSet<QString> disabledAgents() {
    QSet<QString> out;
    for (const QString &r :
         QSettings().value("agents/disabled").toStringList())
        out.insert(r);
    return out;
}
inline void invalidateDiscoveryCache();
inline void setAgentEnabled(const QString &runtime, bool enabled) {
    QSet<QString> set = disabledAgents();
    if (enabled) set.remove(runtime);
    else set.insert(runtime);
    QStringList list(set.begin(), set.end());
    list.sort();
    QSettings s;
    s.setValue("agents/disabled", list);
    s.sync();
    invalidateDiscoveryCache();
}

// Candidate file names for a command in one directory.
inline QStringList candidateNames(const QString &command,
                                  const QStringList &pathExt) {
    QStringList names{command};
    for (QString ext : pathExt) {
        ext = ext.trimmed().toLower();
        if (ext.isEmpty()) continue;
        if (!ext.startsWith('.')) ext.prepend('.');
        names.append(command + ext);
    }
    return names;
}

// Search dirs (in order) for command; first existing regular file
// wins. Pure given the dir list, so tests drive it with temp dirs.
inline QString findInDirs(const QString &command, const QStringList &dirs,
                          const QStringList &pathExt) {
    const QStringList names = candidateNames(command, pathExt);
    for (const QString &dir : dirs) {
        if (dir.isEmpty()) continue;
        for (const QString &name : names) {
            QFileInfo info(QDir(dir).filePath(name));
            if (info.isFile()) return info.absoluteFilePath();
        }
    }
    return QString();
}

inline QStringList searchDirs(const QProcessEnvironment &env) {
    QStringList dirs = env.value("PATH").split(
#ifdef Q_OS_WIN
        ';',
#else
        ':',
#endif
        Qt::SkipEmptyParts);
    const QString home = QDir::homePath();
    // Known per-user install locations PATH frequently misses.
    QStringList extra{
        home + "/.local/bin",
        home + "/.bun/bin",
        home + "/.cargo/bin",
        home + "/.npm-global/bin",
        home + "/.volta/bin",
        home + "/.claude/local",
        home + "/.codex/bin",
        home + "/.pi/bin",
        home + "/.opencode/bin",
        home + "/.grok/bin",
        home + "/.cursor/bin",
    };
#ifdef Q_OS_WIN
    const QString appData = env.value("APPDATA");
    const QString localAppData = env.value("LOCALAPPDATA");
    if (!appData.isEmpty()) extra.append(appData + "/npm");
    if (!localAppData.isEmpty()) {
        extra.append(localAppData + "/Programs");
        extra.append(localAppData + "/Microsoft/WinGet/Links");
    }
    extra.append(home + "/scoop/shims");
    extra.append("C:/ProgramData/chocolatey/bin");
#endif
    for (const QString &d : extra)
        if (!dirs.contains(d)) dirs.append(d);
    return dirs;
}

inline QStringList pathExt(const QProcessEnvironment &env) {
#ifdef Q_OS_WIN
    QString ext = env.value("PATHEXT");
    if (ext.isEmpty()) ext = ".COM;.EXE;.BAT;.CMD";
    return ext.split(';', Qt::SkipEmptyParts);
#else
    Q_UNUSED(env);
    return {};
#endif
}

// Boss order for Settings/pickers: enabled (and found) first,
// then detected but disabled, then not found; name in plain
// ASCII (byte) order inside each group. Enabled-but-not-found
// belongs to the last group -- its state is 未找到.
inline int detectedRank(const Detected &d) {
    if (!d.found()) return 2;
    return d.enabled ? 0 : 1;
}
// Agents offered for new sessions: enabled ones; the local node
// additionally requires local detection (exact for this machine).
// Remote nodes: the host catalog (companion `catalog` action,
// runtimes[].available/enabled -- official picker hides
// host-disabled and unavailable agents) narrows the list when
// known; unknown catalog (offline / older host) keeps every
// locally-enabled agent as fallback. Pure, tested.
inline QVector<Detected> offered(const QVector<Detected> &list,
                                 bool local,
                                 const QSet<QString> *hostAllowed =
                                     nullptr) {
    QVector<Detected> out;
    for (const auto &d : list) {
        if (!d.enabled || (local && !d.found())) continue;
        if (hostAllowed && !hostAllowed->contains(d.spec.runtime))
            continue;
        out.append(d);
    }
    return out;
}
inline void sortDetected(QVector<Detected> &list) {
    std::stable_sort(list.begin(), list.end(),
                     [](const Detected &a, const Detected &b) {
        int ra = detectedRank(a), rb = detectedRank(b);
        if (ra != rb) return ra < rb;
        return a.spec.label.toStdString() < b.spec.label.toStdString();
    });
}

// Discovery cache: a full pass is 10 agents x every PATH dir x
// PATHEXT (~thousands of stats; slow under Windows AV), and the
// palette/picker used to re-run it per host before showing --
// that was the Ctrl+Shift+P lag. Cached 60 s; Settings forces.
inline QVector<Detected> &discoveryCache() {
    static QVector<Detected> cache;
    return cache;
}
inline QElapsedTimer &discoveryCacheTimer() {
    static QElapsedTimer timer;
    return timer;
}
inline QMutex &discoveryMutex() {
    static QMutex mutex;
    return mutex;
}
inline void invalidateDiscoveryCache() {
    QMutexLocker lock(&discoveryMutex());
    discoveryCache().clear();
    discoveryCacheTimer().invalidate();
}
// Thread-safe: Settings re-detection runs this off the UI
// thread (a full pass is thousands of stats; it used to block
// the dialog). The scan itself runs unlocked; only cache
// read/write is locked.
inline QVector<Detected> discover(bool force = false) {
    {
        QMutexLocker lock(&discoveryMutex());
        if (!force && !discoveryCache().isEmpty() &&
            discoveryCacheTimer().isValid() &&
            discoveryCacheTimer().elapsed() < 60000)
            return discoveryCache();
    }
    const QProcessEnvironment env = QProcessEnvironment::systemEnvironment();
    const QStringList dirs = searchDirs(env);
    const QStringList exts = pathExt(env);
    const QSet<QString> disabled = disabledAgents();
    QVector<Detected> out;
    for (const AgentSpec &spec : catalog()) {
        Detected d;
        d.spec = spec;
        d.path = findInDirs(spec.command, dirs, exts);
        d.enabled = !disabled.contains(spec.runtime);
        out.append(d);
    }
    sortDetected(out);
    {
        QMutexLocker lock(&discoveryMutex());
        discoveryCache() = out;
        discoveryCacheTimer().restart();
    }
    return out;
}

} // namespace agent_discovery
