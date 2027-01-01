// Agent discovery: catalog mirrors official Runtime order/commands;
// PATH search honours dir order and PATHEXT candidates.
#include "agent_discovery.h"

#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QSettings>
#include <QTemporaryDir>
#include <cstdio>

static int failures = 0;
#define CHECK(cond)                                                        \
    do {                                                                   \
        if (!(cond)) {                                                     \
            std::printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #cond);     \
            ++failures;                                                    \
        }                                                                  \
    } while (0)

static void touch(const QString &path) {
    QFile f(path);
    f.open(QIODevice::WriteOnly);
    f.write("x");
}

int main(int argc, char **argv) {
    QCoreApplication app(argc, argv);
    auto cat = agent_discovery::catalog();
    CHECK(cat.size() == 10);
    CHECK(cat[0].runtime == "claude-code" && cat[0].command == "claude");
    CHECK(cat[1].runtime == "codex" && cat[1].command == "codex");
    CHECK(cat[3].runtime == "pi" && cat[3].command == "pi");
    CHECK(cat[9].runtime == "omp" && cat[9].command == "omp");
    // Fork naming: agent display name, not source title.
    CHECK(agent_discovery::labelForRuntime("pi") == "pi");
    CHECK(agent_discovery::labelForRuntime("claude-code") ==
          "Claude Code");
    CHECK(agent_discovery::labelForRuntime("codex") == "Codex");
    CHECK(agent_discovery::labelForRuntime("custom-x") ==
          "custom-x");
    CHECK(agent_discovery::labelForRuntime("").isEmpty());
    // No duplicate runtimes/commands.
    QSet<QString> seen;
    for (const auto &spec : cat) {
        CHECK(!seen.contains(spec.runtime));
        seen.insert(spec.runtime);
    }

    QTemporaryDir a, b;
    CHECK(a.isValid() && b.isValid());
    touch(QDir(b.path()).filePath("pi"));
    touch(QDir(a.path()).filePath("codex.cmd"));
    touch(QDir(b.path()).filePath("codex.exe"));
    // Dir order wins; bare name found without extensions.
    CHECK(agent_discovery::findInDirs("pi", {a.path(), b.path()}, {}) ==
          QDir(b.path()).filePath("pi"));
    // PATHEXT candidates: .cmd in earlier dir beats .exe later.
    CHECK(agent_discovery::findInDirs("codex", {a.path(), b.path()},
                                      {".EXE", ".CMD"}) ==
          QDir(a.path()).filePath("codex.cmd"));
    // Extension order within one dir.
    touch(QDir(a.path()).filePath("codex.exe"));
    CHECK(agent_discovery::findInDirs("codex", {a.path()},
                                      {".EXE", ".CMD"}) ==
          QDir(a.path()).filePath("codex.exe"));
    CHECK(agent_discovery::findInDirs("nope", {a.path(), b.path()},
                                      {".EXE"})
              .isEmpty());
    CHECK(agent_discovery::candidateNames("claude", {"EXE", ".bat"}) ==
          QStringList({"claude", "claude.exe", "claude.bat"}));

    // Boss order: enabled+found, detected-but-disabled, not
    // found; name ASCII order inside each group.
    auto mk = [](const char *label, bool found, bool enabled) {
        agent_discovery::Detected d;
        d.spec.label = label;
        d.path = found ? "/x" : "";
        d.enabled = enabled;
        return d;
    };
    QVector<agent_discovery::Detected> list{
        mk("pi", true, true), mk("Codex", true, true),
        mk("Grok", false, true), mk("Cursor", true, false),
        mk("Antigravity CLI", true, false), mk("TRAE CLI 2.0", false, false),
        mk("Claude Code", false, true)};
    agent_discovery::sortDetected(list);
    QStringList order;
    for (const auto &d : list) order.append(d.spec.label);
    CHECK(order == QStringList({"Codex", "pi", "Antigravity CLI",
                                "Cursor", "Claude Code", "Grok",
                                "TRAE CLI 2.0"}));

    // Offered filtering (picker effectiveness): disabled codex
    // leaves both pickers; enabled codex is offered remotely even
    // when not detected locally, and locally only when detected.
    {
        auto mkd = [](const char *runtime, bool found, bool enabled) {
            agent_discovery::Detected d;
            d.spec.runtime = runtime;
            d.spec.label = runtime;
            d.path = found ? "/x" : "";
            d.enabled = enabled;
            return d;
        };
        QVector<agent_discovery::Detected> all{
            mkd("codex", false, true), mkd("pi", true, true),
            mkd("grok", true, false)};
        auto runtimes = [](const QVector<agent_discovery::Detected> &v) {
            QStringList out;
            for (const auto &d : v) out.append(d.spec.runtime);
            return out;
        };
        CHECK(runtimes(agent_discovery::offered(all, false)) ==
              QStringList({"codex", "pi"}));
        CHECK(runtimes(agent_discovery::offered(all, true)) ==
              QStringList({"pi"}));
        all[0].path = "/x/codex";
        CHECK(runtimes(agent_discovery::offered(all, true)) ==
              QStringList({"codex", "pi"}));
        all[0].enabled = false;
        CHECK(runtimes(agent_discovery::offered(all, false)) ==
              QStringList({"pi"}));
        // Host catalog narrowing (boss 2027-01-01): remote
        // picker shows only host available+enabled runtimes;
        // empty known catalog shows none, unknown keeps all
        // locally-enabled.
        all[0].enabled = true;
        QSet<QString> hostAllowed{"pi"};
        CHECK(runtimes(agent_discovery::offered(
                  all, false, &hostAllowed)) ==
              QStringList({"pi"}));
        QSet<QString> none;
        CHECK(agent_discovery::offered(all, false, &none)
                  .isEmpty());
    }
    // Enable/disable persists (agents/disabled) and round-trips.
    {
        QTemporaryDir cfg;
        CHECK(cfg.isValid());
        QCoreApplication::setOrganizationName("runner-qt-test");
        QCoreApplication::setApplicationName("agent-discovery-test");
        QSettings::setDefaultFormat(QSettings::IniFormat);
        QSettings::setPath(QSettings::IniFormat, QSettings::UserScope,
                           cfg.path());
        agent_discovery::setAgentEnabled("codex", false);
        CHECK(agent_discovery::disabledAgents().contains("codex"));
        agent_discovery::setAgentEnabled("codex", true);
        CHECK(!agent_discovery::disabledAgents().contains("codex"));
    }

    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
