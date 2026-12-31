// runnerd management (boss 2026-12-31), superseding the
// connect-only rule: probe the IPC pipe first and keep the
// existing connect logic when it answers; when it does not,
// start runnerd.exe from beside our exe, copying it from an
// official Runner install when missing there, or -- only on
// the explicit settings action -- downloading the official
// upstream installer. Upstream publishes no standalone
// runnerd.exe (verified 2026-12-31, v0.23.1 + nightly): the
// Windows payload is the Inno installer, and its
// runner-agent-cli.exe is the binary the official app copies
// to app-data bin\runnerd.exe (daemon mode by exe stem).
// Restart uses the official takeover SHUTDOWN, which runnerd
// itself refuses while the official app is connected.
#include "main_window.h"
#include "runnerd_logic.h"

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <tlhelp32.h>
#endif

namespace {

struct Probe {
    bool answers = false;
    bool mismatch = false;
    qint64 pid = 0;
    int appClients = 0;
};

QString exeDir() { return QCoreApplication::applicationDirPath(); }
QString envPath(const char *name) {
    return QString::fromLocal8Bit(qgetenv(name));
}
QString appDataDir(); // below
// Temp extract run (boss 2026-12-31: 7z Temp dir, IPC
// connected, no exe-dir runnerd.exe): the exe dir is
// ephemeral, so the daemon copy lives in the official
// app-data bin dir instead of beside our exe.
bool exeDirIsTemp() {
    QString temp =
        QStandardPaths::writableLocation(QStandardPaths::TempLocation);
    if (temp.isEmpty()) temp = envPath("TEMP");
    return runnerd_logic::isUnderTempDir(
        QDir::toNativeSeparators(exeDir()).toStdString(),
        QDir::toNativeSeparators(temp).toStdString());
}
QString daemonDir() {
    return exeDirIsTemp() ? appDataDir() + "/bin" : exeDir();
}
QString exeRunnerd() { return daemonDir() + "/runnerd.exe"; }
QString appDataDir() {
    QString base = envPath("APPDATA");
    if (base.isEmpty())
        base = QDir::homePath() + "/AppData/Roaming";
    return base + "/" + runnerd_logic::kAppDataSubdir;
}

#ifdef _WIN32
// One framed pipe connection with overlapped I/O + timeouts,
// so a wedged daemon can never hang the probe thread forever.
struct Pipe {
    HANDLE h = INVALID_HANDLE_VALUE;
    ~Pipe() { close(); }
    void close() {
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        h = INVALID_HANDLE_VALUE;
    }
    bool open(DWORD timeoutMs) {
        std::wstring name =
            QString::fromLatin1(runnerd_logic::kPipePath)
                .toStdWString();
        DWORD deadline = GetTickCount() + timeoutMs;
        for (;;) {
            h = CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE,
                            0, nullptr, OPEN_EXISTING,
                            FILE_FLAG_OVERLAPPED, nullptr);
            if (h != INVALID_HANDLE_VALUE) return true;
            if (GetLastError() != ERROR_PIPE_BUSY) return false;
            DWORD now = GetTickCount();
            if (now >= deadline) return false;
            WaitNamedPipeW(name.c_str(), deadline - now);
        }
    }
    bool io(bool write, void *buf, DWORD len, DWORD timeoutMs) {
        OVERLAPPED ov{};
        ov.hEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!ov.hEvent) return false;
        DWORD done = 0;
        BOOL ok = write ? WriteFile(h, buf, len, &done, &ov)
                        : ReadFile(h, buf, len, &done, &ov);
        if (!ok && GetLastError() == ERROR_IO_PENDING)
            ok = GetOverlappedResult(h, &ov, &done, FALSE) ||
                 (WaitForSingleObject(ov.hEvent, timeoutMs) ==
                      WAIT_OBJECT_0 &&
                  GetOverlappedResult(h, &ov, &done, FALSE));
        if (!ok) CancelIo(h);
        CloseHandle(ov.hEvent);
        return ok && done == len;
    }
    bool sendFrame(quint8 kind, const QByteArray &json) {
        QByteArray frame;
        quint32 len = quint32(json.size()) + 1;
        frame.append(reinterpret_cast<const char *>(&len), 4);
        frame.append(char(kind));
        frame.append(json);
        return io(true, frame.data(), DWORD(frame.size()), 3000);
    }
    // Returns frame kind, or -1 on timeout/disconnect.
    int recvFrame(QByteArray *json, DWORD timeoutMs) {
        quint32 len = 0;
        if (!io(false, &len, 4, timeoutMs)) return -1;
        if (len < 1 || len > 64u * 1024 * 1024) return -1;
        QByteArray body(int(len), 0);
        if (!io(false, body.data(), len, timeoutMs)) return -1;
        *json = body.mid(1);
        return quint8(body[0]);
    }
};

Probe probePipe(Pipe *keepOpen = nullptr) {
    Probe p;
    Pipe pipe;
    if (!pipe.open(800)) return p;
    QByteArray hello = QJsonDocument(QJsonObject{
        {"exe_sha256", ""}, {"client", "runner-qt-probe"}})
                           .toJson(QJsonDocument::Compact);
    if (!pipe.sendFrame(1, hello)) return p;
    QByteArray json;
    int kind = pipe.recvFrame(&json, 3000);
    if (kind == 3) { p.mismatch = true; return p; }
    if (kind != 2) return p;
    QJsonObject welcome = QJsonDocument::fromJson(json).object();
    p.answers = true;
    p.pid = welcome["pid"].toVariant().toLongLong();
    p.appClients = welcome["app_clients"].toInt();
    if (keepOpen) {
        keepOpen->close();
        keepOpen->h = pipe.h;
        pipe.h = INVALID_HANDLE_VALUE;
    }
    return p;
}

QVector<qint64> runnerdPids() {
    QVector<qint64> out;
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snap == INVALID_HANDLE_VALUE) return out;
    PROCESSENTRY32W entry{sizeof(entry)};
    if (Process32FirstW(snap, &entry)) {
        do {
            if (_wcsicmp(entry.szExeFile, L"runnerd.exe") == 0)
                out.append(entry.th32ProcessID);
        } while (Process32NextW(snap, &entry));
    }
    CloseHandle(snap);
    return out;
}

bool spawnDaemon(QString *error) {
    QStringList args;
    for (const auto &a : runnerd_logic::daemonArgs(
             appDataDir().toStdString(),
             QDir::homePath().toStdString()))
        args.append(QString::fromStdString(a));
    QDir().mkpath(appDataDir() + "/logs");
    // Official spawn flags: no window, own process group,
    // break away from our job so closing RunnerQt (or its
    // launcher job) never kills the daemon or its sessions.
    auto quote = [](QString s) {
        s.replace('"', "\\\"");
        return '"' + s + '"';
    };
    QString cmdline = quote(QDir::toNativeSeparators(exeRunnerd()));
    for (const QString &a : args)
        cmdline += ' ' + quote(QDir::toNativeSeparators(a));
    std::wstring cmd = cmdline.toStdWString();
    std::wstring cwd = QDir::homePath().toStdWString();
    for (DWORD flags : {DWORD(CREATE_NO_WINDOW |
                              CREATE_NEW_PROCESS_GROUP |
                              CREATE_BREAKAWAY_FROM_JOB),
                        DWORD(CREATE_NO_WINDOW |
                              CREATE_NEW_PROCESS_GROUP)}) {
        STARTUPINFOW si{sizeof(si)};
        PROCESS_INFORMATION pi{};
        std::wstring mutableCmd = cmd;
        if (CreateProcessW(nullptr, mutableCmd.data(), nullptr,
                           nullptr, FALSE, flags, nullptr,
                           cwd.c_str(), &si, &pi)) {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return true;
        }
        if (GetLastError() != ERROR_ACCESS_DENIED) break;
    }
    *error = "启动 runnerd.exe 失败（Windows 错误 " +
             QString::number(GetLastError()) + "）";
    return false;
}
#else
Probe probePipe(void * = nullptr) { return {}; }
QVector<qint64> runnerdPids() { return {}; }
bool spawnDaemon(QString *error) {
    *error = "runnerd 管理仅支持 Windows";
    return false;
}
#endif

bool copyAtomic(const QString &src, const QString &dst,
                QString *error) {
    QString tmp = dst + ".tmp";
    QFile::remove(tmp);
    if (!QFile::copy(src, tmp)) {
        *error = "复制失败：" + src + " → " + dst +
                 "（exe 目录是否可写？）";
        return false;
    }
    QFile::remove(dst);
    if (!QFile::rename(tmp, dst)) {
        QFile::remove(tmp);
        *error = "替换失败：" + dst + "（可能正在运行）";
        return false;
    }
    return true;
}

// Copy daemon + ConPTY companions from an official source
// into the exe directory. Returns source path or empty.
QString copyFromOfficial(QString *error) {
    auto candidates = runnerd_logic::officialCandidates(
        envPath("APPDATA").toStdString(),
        envPath("LOCALAPPDATA").toStdString(),
        envPath("ProgramFiles").toStdString());
    for (const auto &c : candidates) {
        QString src = QString::fromStdString(c.path);
        if (QFileInfo(src).canonicalFilePath() ==
            QFileInfo(exeRunnerd()).canonicalFilePath())
            continue;
        if (!QFile::exists(src)) continue;
        QDir().mkpath(daemonDir());
        if (!copyAtomic(src, exeRunnerd(), error)) return {};
        QString srcDir = QFileInfo(src).absolutePath();
        for (const auto &name : runnerd_logic::companionNames()) {
            QString companion = srcDir + "/" +
                                QString::fromStdString(name);
            if (QFile::exists(companion))
                copyAtomic(companion,
                           daemonDir() + "/" +
                               QString::fromStdString(name),
                           error);
        }
        return src;
    }
    return {};
}

bool waitForIpc(int seconds) {
    for (int i = 0; i < seconds * 5; ++i) {
        if (probePipe().answers) return true;
        QThread::msleep(200);
    }
    return probePipe().answers;
}

// Ensure a daemon answers IPC. `allowDownload` is only true
// from the explicit settings action; startup never downloads
// or installs anything. Returns "" on success, "download"
// when the caller must fetch the upstream installer first,
// else a user-facing error.
QString ensureDaemon(bool allowDownload) {
    Probe probe = probePipe();
    if (probe.answers) return {};
    if (probe.mismatch)
        return "本地 runnerd 协议不匹配，请先更新官方 Runner";
    // A runnerd process that is not answering yet is starting
    // or wedged; official connect_or_spawn waits on its lock
    // instead of spawning. Spawning a duplicate only exits on
    // the daemon lock, and copying over the exe-dir binary
    // while it runs fails -- so wait, then report, never spawn
    // beside a live process (boss 2026-12-31 remote nodes
    // vanished after qt start; rule out qt replacing daemon).
    if (!runnerdPids().isEmpty()) {
        if (waitForIpc(10)) return {};
        return "runnerd 进程存在但 IPC 10 秒内未应答，未另起进程；"
               "请看 " +
               appDataDir() + "/logs/runnerd.log";
    }
    bool exeDirHas = QFile::exists(exeRunnerd());
    QString error;
    if (!exeDirHas) {
        QString src = copyFromOfficial(&error);
        if (src.isEmpty()) {
            if (!error.isEmpty()) return error;
            return allowDownload
                       ? QStringLiteral("download")
                       : QStringLiteral(
                             "未找到 runnerd：exe 目录与官方 Runner "
                             "安装中都没有。可在设置→账户下载获取。");
        }
    }
    if (!spawnDaemon(&error)) return error;
    if (!waitForIpc(30))
        return "runnerd 已启动但 IPC 30 秒内未应答，请看 " +
               appDataDir() + "/logs/runnerd.log";
    return {};
}

} // namespace

void MainWindow::setRunnerdStatus(const QString &text) {
    runnerdStatusText_ = text;
    if (settingsRunnerdStatus_)
        settingsRunnerdStatus_->setText(text);
}

void MainWindow::refreshRunnerdStatus() {
    if (runnerdBusy_.exchange(true)) return;
    std::thread([this, self = QPointer<MainWindow>(this)] {
        Probe probe = probePipe();
        QVector<qint64> pids = runnerdPids();
        bool exeDirHas = QFile::exists(exeRunnerd());
        QString text = QString::fromStdString(
            runnerd_logic::statusText(probe.answers, probe.pid,
                                      !pids.isEmpty(), exeDirHas));
        if (probe.mismatch)
            text = "运行中但协议不匹配，请更新官方 Runner";
        if (!pids.isEmpty() && !probe.answers)
            text += "（PID " +
                    QString::number(pids.first()) + "）";
        text += exeDirIsTemp()
                    ? "\n临时目录运行：runnerd 副本位置 " +
                          exeRunnerd() +
                          (exeDirHas ? "（存在）" : "（不存在）") +
                          (probe.answers
                               ? "；IPC 已连接，无需副本"
                               : "")
                    : "\nexe 目录：" + exeRunnerd() +
                          (exeDirHas ? "（存在）" : "（不存在）");
        QMetaObject::invokeMethod(
            this,
            [this, text, self] {
                if (!self) return;
                runnerdBusy_ = false;
                setRunnerdStatus(text);
            },
            Qt::QueuedConnection);
    }).detach();
}

void MainWindow::ensureRunnerdAtStartup() {
    // Local sources only: probe, exe-dir copy, official copy.
    // Download/install is an explicit settings action.
    if (runnerdBusy_.exchange(true)) return;
    std::thread([this, self = QPointer<MainWindow>(this)] {
        QString result = ensureDaemon(false);
        QMetaObject::invokeMethod(
            this,
            [this, result, self] {
                if (!self) return;
                runnerdBusy_ = false;
                if (!result.isEmpty())
                    setRunnerdStatus(result);
                refreshRunnerdStatus();
            },
            Qt::QueuedConnection);
    }).detach();
}

void MainWindow::startRunnerdClicked() {
    if (runnerdBusy_.exchange(true)) return;
    setRunnerdStatus("正在检查 runnerd…");
    std::thread([this, self = QPointer<MainWindow>(this)] {
        QString result = ensureDaemon(true);
        QMetaObject::invokeMethod(
            this,
            [this, result, self] {
                if (!self) return;
                runnerdBusy_ = false;
                if (result == "download")
                    confirmDownloadRunnerd();
                else if (result.isEmpty()) {
                    showToast("runnerd 已运行");
                    refreshRunnerdStatus();
                } else {
                    showError(result);
                    refreshRunnerdStatus();
                }
            },
            Qt::QueuedConnection);
    }).detach();
}

void MainWindow::confirmDownloadRunnerd() {
    auto answer = QMessageBox::question(
        this, "下载 runnerd",
        "本机没有可用的 runnerd。upstream 不提供独立的 "
        "runnerd.exe 下载，只有官方 Runner 安装包。\n\n"
        "将从 GitHub（yicheng47/runner 最新正式版）下载安装包、"
        "校验 SHA-256 后静默安装官方 Runner，再把其中的 "
        "runner-agent-cli.exe 复制为 exe 目录下的 "
        "runnerd.exe 并启动。\n\n继续？",
        QMessageBox::Yes | QMessageBox::No, QMessageBox::No);
    if (answer != QMessageBox::Yes) {
        refreshRunnerdStatus();
        return;
    }
    setRunnerdStatus("正在查询 upstream 最新正式版…");
    QNetworkRequest req{QUrl(
        QString::fromLatin1(runnerd_logic::kLatestReleaseApi))};
    req.setRawHeader("Accept", "application/vnd.github+json");
    QNetworkReply *reply = ensureNet()->get(req);
    connect(reply, &QNetworkReply::finished, this, [this, reply] {
        reply->deleteLater();
        QJsonObject release =
            QJsonDocument::fromJson(reply->readAll()).object();
        QString url, digest, name;
        for (const QJsonValue &v : release["assets"].toArray()) {
            QJsonObject asset = v.toObject();
            if (!runnerd_logic::isWindowsInstallerAsset(
                    asset["name"].toString().toStdString()))
                continue;
            name = asset["name"].toString();
            url = asset["browser_download_url"].toString();
            digest = QString::fromStdString(runnerd_logic::parseDigest(
                asset["digest"].toString().toStdString()));
            break;
        }
        if (url.isEmpty() ||
            !runnerd_logic::isCanonicalInstallerUrl(
                url.toStdString()) ||
            digest.isEmpty()) {
            showError("upstream 未提供可校验的 Windows 安装包"
                      "（资产或 SHA-256 缺失），已中止");
            refreshRunnerdStatus();
            return;
        }
        downloadRunnerdInstaller(url, name, digest);
    });
}

void MainWindow::downloadRunnerdInstaller(const QString &url,
                                          const QString &name,
                                          const QString &sha256) {
    QString path = QStandardPaths::writableLocation(
                       QStandardPaths::TempLocation) +
                   "/" + name;
    auto *file = new QFile(path, this);
    if (!file->open(QIODevice::WriteOnly)) {
        showError("无法写入临时文件：" + path);
        file->deleteLater();
        return;
    }
    setRunnerdStatus("正在下载 " + name + "…");
    QNetworkReply *reply =
        ensureNet()->get(QNetworkRequest{QUrl(url)});
    connect(reply, &QNetworkReply::readyRead, this,
            [reply, file] { file->write(reply->readAll()); });
    connect(reply, &QNetworkReply::downloadProgress, this,
            [this, name](qint64 got, qint64 total) {
                if (total > 0)
                    setRunnerdStatus(
                        "正在下载 " + name + "…" +
                        QString::number(got * 100 / total) + "%");
            });
    connect(reply, &QNetworkReply::finished, this,
            [this, reply, file, path, sha256] {
                file->write(reply->readAll());
                file->close();
                bool ok = reply->error() == QNetworkReply::NoError;
                reply->deleteLater();
                file->deleteLater();
                if (!ok) {
                    QFile::remove(path);
                    showError("下载官方 Runner 安装包失败");
                    refreshRunnerdStatus();
                    return;
                }
                QFile check(path);
                QCryptographicHash hash(QCryptographicHash::Sha256);
                if (!check.open(QIODevice::ReadOnly) ||
                    !hash.addData(&check) ||
                    QString::fromLatin1(hash.result().toHex()) !=
                        sha256) {
                    QFile::remove(path);
                    showError("安装包 SHA-256 校验失败，已删除");
                    refreshRunnerdStatus();
                    return;
                }
                installRunnerdFromInstaller(path);
            });
}

void MainWindow::installRunnerdFromInstaller(
    const QString &installerPath) {
    if (runnerdBusy_.exchange(true)) return;
    setRunnerdStatus("正在静默安装官方 Runner…");
    std::thread([this, installerPath, self = QPointer<MainWindow>(this)] {
        QProcess proc;
        proc.start(installerPath,
                   {"/VERYSILENT", "/SUPPRESSMSGBOXES",
                    "/NORESTART", "/SP-"});
        bool ok = proc.waitForFinished(300000) &&
                  proc.exitCode() == 0;
        QFile::remove(installerPath);
        QString result = ok ? ensureDaemon(false)
                            : QStringLiteral(
                                  "官方 Runner 静默安装失败");
        QMetaObject::invokeMethod(
            this,
            [this, result, self] {
                if (!self) return;
                runnerdBusy_ = false;
                if (result.isEmpty())
                    showToast("runnerd 已获取并启动");
                else
                    showError(result);
                refreshRunnerdStatus();
            },
            Qt::QueuedConnection);
    }).detach();
}

void MainWindow::restartRunnerdClicked() {
    auto answer = QMessageBox::question(
        this, "重启 runnerd",
        "重启会停止当前 runnerd 及其全部会话（官方 takeover "
        "语义）。若官方 Runner 正在连接，runnerd 会拒绝重启。\n\n"
        "确定重启？",
        QMessageBox::Yes | QMessageBox::No, QMessageBox::No);
    if (answer != QMessageBox::Yes) return;
    if (runnerdBusy_.exchange(true)) return;
    setRunnerdStatus("正在重启 runnerd…");
    std::thread([this, self = QPointer<MainWindow>(this)] {
        QString result;
#ifdef _WIN32
        Pipe pipe;
        Probe probe = probePipe(&pipe);
        if (probe.answers) {
            QByteArray shutdown = QJsonDocument(QJsonObject{
                {"stop_sessions", true}, {"takeover", true}})
                                      .toJson(QJsonDocument::Compact);
            if (!pipe.sendFrame(4, shutdown)) {
                result = "向 runnerd 发送重启请求失败";
            } else {
                // Wait for refusal event or disconnect.
                for (;;) {
                    QByteArray json;
                    int kind = pipe.recvFrame(&json, 15000);
                    if (kind < 0) break; // disconnected: stopped
                    if (kind != 7) continue;
                    QJsonObject ev =
                        QJsonDocument::fromJson(json).object();
                    QString name =
                        ev["event"].toObject()["name"].toString();
                    if (name == "daemon/takeover-refused") {
                        result = "runnerd 拒绝重启：官方 Runner "
                                 "正在连接，请先关闭它";
                        break;
                    }
                    if (name == "daemon/disconnected") break;
                }
            }
            pipe.close();
            if (result.isEmpty()) {
                // Old process must exit before its exe can be
                // replaced / a new daemon can take the pipe.
                for (int i = 0; i < 75 && probePipe().answers; ++i)
                    QThread::msleep(200);
                if (probePipe().answers)
                    result = "旧 runnerd 15 秒内未退出";
            }
        }
#endif
        if (result.isEmpty()) {
            // Refresh the exe-dir copy from the official
            // install when one exists (version follows
            // upstream), then start.
            QString error;
            copyFromOfficial(&error);
            result = ensureDaemon(false);
        }
        QMetaObject::invokeMethod(
            this,
            [this, result, self] {
                if (!self) return;
                runnerdBusy_ = false;
                if (result.isEmpty())
                    showToast("runnerd 已重启");
                else
                    showError(result);
                refreshRunnerdStatus();
            },
            Qt::QueuedConnection);
    }).detach();
}
