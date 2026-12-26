// MainWindow core/session/update/notify + entry point.
// Settings/picker/palette/tabs definitions live in their own
// translation units (v0.23.31 split; zero behaviour change).
#include "main_window.h"
static std::atomic<int> g_pendingGuiEvents{0};
static std::atomic<qint64> g_droppedGuiEvents{0};

#ifdef Q_OS_WIN
#include <psapi.h>
#endif
#ifdef Q_OS_WIN
// Undocumented but stable user32 export (the Alt-Tab activation
// path); used only as a last resort in tryBringToFrontWin.
// Declared here, not in main_window.h, to avoid C4273 in every TU.
extern "C" void WINAPI SwitchToThisWindow(HWND hwnd, BOOL altTab);
#endif

void MainWindow::wakeExisting() {
    if (enrollDialog_) {
        focusWindow();
    } else if (enrolledKnown_ && enrolled_) {
        focusWindow();
    }
    // else: first instance still starting; it will show the
    // right surface on its own.
}

void MainWindow::handleLaunchPayload(const QString &payload) {
    handleLaunchPayloadImpl(payload);
}

MainWindow::MainWindow() {
    setWindowTitle("Runner");
    // Window icon comes from QApplication::setWindowIcon in
    // main() (cached runnerIcon); setting it again here only
    // re-decoded the PNG on the startup path.
    frameless::apply(this);

    // Full-window terminal area: session tab pages (each tab
    // one pane, or two split panes) over an empty state. The
    // visible tab strip lives in the titlebar (TitleTabBar);
    // QTabWidget only owns the pages, its own bar stays hidden.
    // Terminal font/auto-copy are window-level settings applied
    // to every pane as created.
    termFont_ = QFont("Cascadia Mono", 11);
    // Already loaded with the rest of the terminal settings
    // (member init); no second QSettings read at startup.
    centerStack_ = new QStackedWidget(this);
    auto *empty = new QWidget(centerStack_);
    empty->setObjectName("emptyCenter");
    auto *emptyLayout = new QVBoxLayout(empty);
    emptyLayout->addStretch();
    auto *openBtn = new QPushButton("+ 打开会话", empty);
    openBtn->setMinimumSize(190, 40);
    connect(openBtn, &QPushButton::clicked, this,
            [this] { showPicker(); });
    auto *openRow = new QHBoxLayout;
    openRow->addStretch();
    openRow->addWidget(openBtn);
    openRow->addStretch();
    emptyLayout->addLayout(openRow);
    auto *emptyHint = new QLabel(
        "Ctrl+Shift+K 切换会话 · Ctrl+N / + 新建会话\n"
        "Ctrl+Shift+P 命令面板 · Ctrl+Shift+H 切换节点 · "
        "Alt+1…9 / Ctrl+1…9 跳标签 · Alt+F 关闭标签\n"
        "Ctrl+Shift+\\ 向右分屏 · Ctrl+Shift+- 向下分屏",
        empty);
    emptyHint->setObjectName("emptyHint");
    emptyHint->setAlignment(Qt::AlignCenter);
    emptyLayout->addSpacing(14);
    emptyLayout->addWidget(emptyHint);
    emptyLayout->addStretch();
    centerStack_->addWidget(empty);
    tabs_ = new QTabWidget(centerStack_);
    tabs_->setObjectName("sessionTabs");
    tabs_->setDocumentMode(true);
    tabs_->tabBar()->hide(); // titlebar TitleTabBar is the strip
    connect(tabs_, &QTabWidget::currentChanged, this,
            [this](int index) { onTabChanged(index); });
    centerStack_->addWidget(tabs_);
    centerStack_->setCurrentIndex(0);
    // Reserved shortcuts are dispatched centrally in
    // eventFilter (see handleShortcut); no QAction shortcuts,
    // so the terminal never swallows a reserved key and
    // non-reserved Ctrl+letter still reaches it untouched.

    loadCustomShortcuts();
    resize(1340, 840);
    restoreLayout();
    tabPrefs_ = QJsonDocument::fromJson(
                    QSettings().value("tabs/prefs")
                        .toString()
                        .toUtf8())
                    .object();
    // Colour labels removed (v0.23.38): strip legacy "color"
    // keys so stale prefs do not linger or resurrect.
    {
        bool cleaned = false;
        for (auto it = tabPrefs_.begin(); it != tabPrefs_.end();) {
            QJsonObject pref = it.value().toObject();
            if (pref.contains("color")) {
                pref.remove("color");
                cleaned = true;
                if (pref.isEmpty()) {
                    it = tabPrefs_.erase(it);
                    continue;
                }
                it.value() = pref;
            }
            ++it;
        }
        if (cleaned) saveTabPrefs();
    }
    buildTitleBar(centerStack_);
    // Restore open tabs/splits; panes attach (or get pruned)
    // when each host's overview arrives. Must run after
    // restoreLayout and before any saveLayout can overwrite
    // the persisted layout (guarded by layoutRestored_).
    restoreTabs();
    layoutRestored_ = true;
    refreshTitleTabs(); // strip reflects restored tabs at once
    if (perf_log::enabled()) {
        // Startup attach count: only the restored active
        // tab's panes will attach (on first overview/connect);
        // every other restored pane stays a placeholder.
        int panes = 0, visible = 0;
        for (int i = 0; i < tabPages_.size(); ++i) {
            panes += int(tabPages_[i]->panes.size());
            if (i == tabs_->currentIndex())
                visible = int(tabPages_[i]->panes.size());
        }
        perf_log::write(QStringLiteral(
            "startup tabs=%1 panes=%2 visiblePanes=%3 "
            "backgroundPlaceholders=%4 memEstBytes=%5")
            .arg(tabPages_.size()).arg(panes).arg(visible)
            .arg(panes - visible).arg(totalPaneMemoryBytes()));
        applyPerfEnabled();
    }

    toast_ = new QLabel(this);
    toast_->setObjectName("toast");
    toast_->hide();
    toastTimer_ = new QTimer(this);
    toastTimer_->setSingleShot(true);
    connect(toastTimer_, &QTimer::timeout, toast_, &QLabel::hide);

    auto *flash = new QTimer(this);
    connect(flash, &QTimer::timeout, this, [this] {
        flashOn_ = !flashOn_;
        if (picker_) {
            bool anyStarting = false;
            for (const auto &chats : chatsByHost_)
                for (const auto &c : chats)
                    if (c.status == "starting") anyStarting = true;
            if (anyStarting) refreshPicker();
        }
        // "starting" panes flash their tab dot/header too.
        for (int i = 0; i < tabPages_.size(); ++i)
            for (auto *pane : tabPages_[i]->panes)
                if (pane->status == "starting") {
                    pane->refreshHeader(flashOn_);
                    refreshTab(i);
                    break;
                }
    });
    flash->start(600);
    initNotifications();
    // QNetworkAccessManager is created lazily on first use
    // (ensureNet): the updater is its only consumer, and its
    // first check is already delayed 8s, so the network/TLS
    // stack stays off the startup path.
    // Auto-update check: delayed so startup/enrollment settles
    // first; throttled to once a day inside maybeAutoCheckUpdate.
    QTimer::singleShot(8000, this, [this] { maybeAutoCheckUpdate(); });
    // Memory watchdog (60G incident): sample RSS + GUI event
    // backlog every 10s; log to create.log only when abnormal
    // so the next growth leaves a trail with pane estimates.
    auto *memWatch = new QTimer(this);
    connect(memWatch, &QTimer::timeout, this, [this] {
        qint64 rss = -1;
#ifdef Q_OS_WIN
        PROCESS_MEMORY_COUNTERS pmc{};
        if (GetProcessMemoryInfo(GetCurrentProcess(), &pmc,
                                 sizeof(pmc)))
            rss = qint64(pmc.WorkingSetSize);
#else
        QFile statm(QStringLiteral("/proc/self/statm"));
        if (statm.open(QIODevice::ReadOnly)) {
            const auto parts = statm.readAll().split(' ');
            if (parts.size() > 1)
                rss = parts[1].toLongLong() * 4096;
        }
#endif
        const int pending = g_pendingGuiEvents.load();
        const qint64 dropped = g_droppedGuiEvents.load();
        if (rss > 1024LL * 1024 * 1024 || pending > 64 ||
            dropped > 0) {
            create_log::write(QStringLiteral(
                "memory-watch rssBytes=%1 paneEstBytes=%2 "
                "pendingGuiEvents=%3 droppedGuiEvents=%4 "
                "glyphEstBytes=%5")
                .arg(rss).arg(totalPaneMemoryBytes())
                .arg(pending).arg(dropped)
                .arg(glyphcache::shared().stats().estBytes));
            if (dropped > 0) g_droppedGuiEvents.store(0);
        }
    });
    memWatch->start(10000);
    qApp->installEventFilter(this);
}

void MainWindow::applyTerminalFont(const QFont &font) {
    termFont_ = font;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            pane->term->setTerminalFont(font);
}

void MainWindow::applyTheme() {
    bool systemDark = false;
#if QT_VERSION >= QT_VERSION_CHECK(6, 5, 0)
    systemDark = QApplication::styleHints()->colorScheme() ==
                 Qt::ColorScheme::Dark;
#endif
    const bool dark = themeMode_ == 2 ||
                      (themeMode_ == 0 && systemDark);
    uitheme::setDark(dark);
    syncDaemonPalette(dark);
    qApp->setStyleSheet(dark ? kDarkStyle : kLightStyle);
    QPalette pal = QApplication::style()->standardPalette();
    if (dark) {
        pal.setColor(QPalette::Window, QColor(0x34, 0x37, 0x3f));
        pal.setColor(QPalette::WindowText, uitheme::fg());
        pal.setColor(QPalette::Base, QColor(0x2f, 0x32, 0x39));
        pal.setColor(QPalette::Text, uitheme::fg());
        pal.setColor(QPalette::Button, QColor(0x40, 0x43, 0x4b));
        pal.setColor(QPalette::ButtonText, uitheme::fg());
        pal.setColor(QPalette::Highlight, uitheme::selBg());
        pal.setColor(QPalette::HighlightedText, uitheme::fg());
    }
    qApp->setPalette(pal);
    applyTerminalSettings();
    refreshTitleTabs();
    update();
}

QVector<agent_discovery::Detected> MainWindow::agentsForHost(const QString &host) {
    bool local = host == "local" || host == selfId_;
    return agent_discovery::offered(agent_discovery::discover(),
                                    local);
}

void MainWindow::showToast(const QString &text) {
    toast_->setText(text);
    toast_->adjustSize();
    toast_->move((width() - toast_->width()) / 2, height() - toast_->height() - 16);
    toast_->show();
    toast_->raise();
    toastTimer_->start(4000);
}

void MainWindow::showError(const QString &text) {
    if (QWidget *modal = QApplication::activeModalWidget();
        modal && modal != this) {
        framelessMessage(modal, "RunnerQt", text, {"确定"});
        return;
    }
    showToast(text);
}

void MainWindow::onEvent(const QJsonObject &ev) {
    QString type = ev["event"].toString();
    QString host = ev["host"].toString();
    if (type == "enrollment") {
        QString state = ev["state"].toString();
        if (state == "none") {
            enrolledKnown_ = true; enrolled_ = false;
            if (!isVisible()) showEnrollmentDialog();
        } else if (state == "waiting") {
            updateEnrollmentDialog(ev);
        } else if (state == "done") {
            enrolledKnown_ = true; enrolled_ = true;
            accountUser_ = ev["username"].toString();
            closeEnrollmentDialog();
            if (!isVisible()) show();
            showToast("注册完成：" + accountUser_);
        } else if (state == "failed") {
            if (enrollDialog_) {
                enrollWaiting_ = false;
                enrollUrl_.clear();
                enrollStatus_->setText("注册失败：" + ev["message"].toString());
                enrollButton_->setText("重新注册");
                enrollButton_->setEnabled(true);
            } else {
                framelessMessage(this, "注册失败", ev["message"].toString(), {"确定"});
            }
        }
    } else if (type == "nodes") {
        enrolledKnown_ = true; enrolled_ = true;
        directEnabled_ = ev["directEnabled"].toBool(true);
        localEnabled_ = ev["localEnabled"].toBool(true);
        delegateEnabled_ = ev["delegateEnabled"].toBool(false);
        endpoints_ = ev["endpoints"].toObject();
        if (!ev["username"].toString().isEmpty())
            accountUser_ = ev["username"].toString();
        if (!isVisible() && !enrollDialog_) show();
        onNodes(ev);
    } else if (type == "endpoints") {
        directEnabled_ = ev["directEnabled"].toBool(true);
        localEnabled_ = ev["localEnabled"].toBool(true);
        delegateEnabled_ = ev["delegateEnabled"].toBool(false);
        endpoints_ = ev["endpoints"].toObject();
        refreshDirectTable();
        refreshSessionUi();
    } else if (type == "delegate") {
        delegateEnabled_ = ev["enabled"].toBool(false);
        showToast(delegateEnabled_
            ? "已开启委托本机 Runner（原型），请重启 RunnerQt 生效"
            : "已关闭委托模式，请重启 RunnerQt 生效");
    } else if (type == "presence") {
        if (ev["connected"].toBool())
            sendCommand({{"cmd", "refreshNodes"}});
    } else if (type == "hostState") {
        hostStates_[host] = ev["state"].toString();
        hostMessages_[host] = ev["message"].toString();
        hostRoutes_[host] = ev["route"].toString();
        if (host == "local") {
            hostNames_[host] = QStringLiteral("本机");
            hostOnline_[host] =
                ev["state"].toString() == "connected";
        }
        hostRouteEndpoints_[host] = ev["endpoint"].toString();
        refreshSessionUi();
        refreshDirectTable();
        // Reconnected (route switch / drop): re-attach this
        // host's panes in the current tab so the visible
        // session resumes. Background panes stay lazy
        // placeholders and attach on activation (attachPane
        // refuses them anyway). Overview follows and prunes
        // panes whose session is gone.
        if (ev["state"].toString() == "connected") {
            for (auto *tab : tabPages_)
                for (auto *pane : tab->panes)
                    if (pane->host == host &&
                        paneInCurrentTab(pane))
                        attachPane(pane);
        }
        if (ev["state"].toString() == "needsPin" && host == pendingPinHost_) {
            pendingPinHost_.clear();
            promptPin(host, ev["message"].toString());
        }
    } else if (type == "overview") {
        // An overview only arrives over a live channel: if
        // the connected hostState was ever lost, this
        // corrects a stale 未运行 instead of leaving it (#5).
        if (hostStates_.value(host) != "connected") {
            hostStates_[host] = "connected";
            if (host == "local") hostOnline_[host] = true;
        }
        onOverview(host, ev["overview"].toObject());
    } else if (type == "status") {
        QVector<PendingNotification> pending;
        for (auto &chat : chatsByHost_[host]) {
            if (chat.session == ev["session"].toString()) {
                chat.status = ev["status"].toString();
                chat.unread = ev["unread"].toBool();
                applyAskOverride(chat);
                collectNotification(chat, pending);
            }
        }
        presentNotifications(pending);
        refreshSessionUi();
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            pane->status = ev["status"].toString();
            if (const ChatInfo *chat =
                    findChat(host, pane->session))
                pane->status = chat->status; // ask override
            pane->unread = unread_logic::merge(
                pane->unread, ev["unread"].toBool(),
                isPaneViewed(pane));
            if (ev["unread"].toBool()) markPaneViewed(pane, true);
            pane->refreshHeader(flashOn_);
            refreshTab(tabIndexOfPane(pane));
            // A resumed session attaches again -- current tab
            // only; a background pane keeps its placeholder
            // (status/unread above already updated its tab).
            if (pane->status == "stopped") {
                showPanePlaceholder(pane);
                rebalanceScrollback();
            }
            else if (!pane->attached && paneInCurrentTab(pane) &&
                     hostStates_.value(host) == "connected")
                attachPane(pane);
        }
    } else if (type == "snapshot") {
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            // In-flight snapshot for a pane since backgrounded
            // (lazy detach raced it): drop it rather than
            // resurrecting scrollback memory; activation
            // re-attaches and gets a fresh snapshot.
            if (!paneInCurrentTab(pane)) {
                pane->attached = false;
                pane->snapshotSeen = false;
                // Attach completed after lazy detach raced
                // it: cancel the host subscription instead
                // of leaking it (its later error/output
                // would surface in another tab).
                sendCommand({{"cmd", "closeSession"},
                             {"host", pane->host},
                             {"session", pane->session}});
                showPanePlaceholder(pane);
                if (perf_log::enabled())
                    perf_log::write(QStringLiteral(
                        "snapshot-drop-background host=%1 "
                        "session=%2").arg(host, pane->session.left(8)));
                return;
            }
            {
                const QJsonObject ctl = ev["controller"].toObject();
                pane->setController(ctl["kind"].toString(),
                                    ctl["name"].toString());
            }
            if (perf_log::enabled()) {
                ++perfSnapshotCount_;
                perf_log::write(QStringLiteral(
                    "snapshot host=%1 session=%2 format=%3 "
                    "bytes=%4 attachToSnapshotMs=%5")
                    .arg(host, pane->session.left(8),
                         ev["format"].toString())
                    .arg(ev["data"].toString().size() * 3 / 4)
                    .arg(pane->attachSentAt
                             ? QDateTime::currentMSecsSinceEpoch() -
                                   pane->attachSentAt
                             : -1));
            }
            create_log::write(QStringLiteral(
                "snapshot host=%1 session=%2 format=%3 "
                "unavailable=%4 bytes=%5")
                .arg(host, pane->session.left(8),
                     ev["format"].toString())
                .arg(ev["unavailable"].toBool())
                .arg(ev["data"].toString().size() * 3 / 4));
            QByteArray data = QByteArray::fromBase64(ev["data"].toString().toLatin1());
            int unfinished = qBound(0, ev["unfinishedLen"].toInt(), int(data.size()));
            pane->term->syncGrid();
            if (ev["format"].toString() == "ghostty" &&
                (ev["unavailable"].toBool() ||
                 !pane->term->restoreGhosttySnapshot(data))) {
                // Never feed GhosttyBinary as VT (blank pane).
                // Mark unattached; overview sync retries.
                pane->attached = false;
                pane->snapshotSeen = false;
                // Memory guard: capped exponential backoff.
                // The old attachSentAt-4000 made overview
                // re-request a full snapshot ~every second
                // forever when restore kept failing.
                ++pane->attachErrorRetries;
                const qint64 delay = memory_guard::
                    attachRetryDelayMs(pane->attachErrorRetries);
                const qint64 nowMs =
                    QDateTime::currentMSecsSinceEpoch();
                pane->attachRetryAfterMs =
                    delay < 0 ? nowMs + 60000 : nowMs + delay;
                pane->attachSentAt = nowMs;
                create_log::write(QStringLiteral(
                    "snapshot-restore-failed host=%1 session=%2 "
                    "retry=%3 delayMs=%4")
                    .arg(host, pane->session.left(8))
                    .arg(pane->attachErrorRetries).arg(delay));
                pane->showPlaceholder(
                    delay < 0
                        ? "会话内容加载失败（已停止重试，"
                          "重新打开标签可再试）"
                        : "会话内容加载失败，正在重试…");
                return;
            }
            if (ev["format"].toString() == "ghostty") {
                pane->attached = true;
                pane->snapshotSeen = true;
                pane->hadSnapshot = true;
                pane->attachErrorRetries = 0;
                pane->clearPlaceholder();
                resendViewport(pane);
                if (pane == focusedPane() && isVisible() &&
                    isActiveWindow() && !overlay_ && !picker_)
                    pane->term->setFocus();
                maybeSendPendingShellCommand(pane);
                return;
            }
            pane->term->resetTerminal();
            pane->term->feed(data.left(data.size() - unfinished));
            pane->term->setPrecedingChar(ev["precedingChar"].toString());
            if (unfinished > 0) pane->term->feed(data.right(unfinished));
            pane->term->scrollToBottom();
            pane->attached = true;
            pane->snapshotSeen = true;
            pane->hadSnapshot = true;
            pane->attachErrorRetries = 0;
            pane->clearPlaceholder();
            resendViewport(pane);
            // Only the focused pane grabs keyboard focus; a
            // background tab attaching must not steal typing.
            if (pane == focusedPane() && isVisible() &&
                    isActiveWindow() && !overlay_ && !picker_)
                pane->term->setFocus();
            maybeSendPendingShellCommand(pane);
        }
    } else if (type == "resized") {
        // Host accepted a (possibly other-controller) size:
        // adopt it so cursor/content mapping stays true, and
        // surface who holds the size (iOS banner + 接管尺寸).
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            const QJsonObject ctl = ev["controller"].toObject();
            pane->setController(ctl["kind"].toString(),
                                ctl["name"].toString());
            if (paneInCurrentTab(pane) && ev["cols"].toInt() > 0)
                pane->term->setGridSize(ev["cols"].toInt(),
                                        ev["rows"].toInt());
        }
    } else if (type == "output") {
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            // Background panes are detached; any in-flight
            // output is dropped (snapshot on activation is
            // authoritative), keeping feed/paint at zero.
            if (!paneInCurrentTab(pane)) return;
            // Output is NOT a snapshot: marking snapshotSeen
            // here disabled the attach retry and left a pane
            // blank forever when the snapshot was lost but
            // output kept trickling (local blank report).
            // Feed it (the snapshot resets when it lands) and
            // keep the loading placeholder until then.
            if (!pane->snapshotSeen) {
                create_log::write(QStringLiteral(
                    "output-before-snapshot host=%1 session=%2")
                    .arg(host, pane->session.left(8)));
            } else {
                pane->attachErrorRetries = 0;
                pane->clearPlaceholder();
            }
            pane->term->feed(QByteArray::fromBase64(ev["data"].toString().toLatin1()));
        }
    } else if (type == "closed") {
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            pane->attached = false;
            pane->status = "stopped";
            showPanePlaceholder(pane);
            rebalanceScrollback();
            pane->refreshHeader(flashOn_);
            refreshTab(tabIndexOfPane(pane));
            if (tabIndexOfPane(pane) == tabs_->currentIndex())
                showToast("会话已停止（" + ev["reason"].toString() + "）");
        }
    } else if (type == "result") {
        QString tag = ev["tag"].toString();
        QJsonObject result = ev["result"].toObject();
        if (tag == "startChat" || tag == "startShell" ||
            tag == "fork") {
            QString session = result["session"].toString();
            create_log::write(QStringLiteral(
                "result %1 host=%2 session=%3")
                                  .arg(tag, host, session.left(8)));
            if (!session.isEmpty()) {
                if (tag == "startShell" &&
                    host == pendingShellHost_)
                    pendingShellSession_ = session;
                if (tag == "fork")
                    showToast("已派生新会话，正在打开…");
                // Consume this request's own entry (#4): split
                // intent travels with the submitted create,
                // never with a window-level flag.
                auto pending = tag == "fork"
                    ? std::nullopt
                    : pendingCreates_.take(
                          host.toStdString(), tag.toStdString(),
                          QDateTime::currentMSecsSinceEpoch());
                if (const ChatInfo *chat = findChat(host, session)) {
                    ChatInfo copy = *chat;
                    if (pending && pending->split)
                        openInSplitTab(
                            copy,
                            Qt::Orientation(pending->orientation),
                            pending->targetTabId);
                    else
                        openChat(copy);
                } else {
                    pendingOpenHost_ = host;
                    pendingOpenSession_ = session;
                    pendingOpenSplit_ = pending && pending->split;
                    if (pending) {
                        pendingOpenSplitOrientation_ =
                            Qt::Orientation(pending->orientation);
                        pendingOpenSplitTargetTabId_ =
                            pending->targetTabId;
                        pendingOpenSplitExpiry_ = pending->expiryMs;
                    }
                    create_log::write(QStringLiteral(
                        "pendingOpen host=%1 session=%2 (awaiting overview)")
                                          .arg(host, session.left(8)));
                }
            }
        } else if (tag == "resume") {
            // Resume completed: attach now (current tab
            // only via attachPane) instead of relying on a
            // status tick that may race session readiness.
            QString session = result["session"].toString();
            if (SessionPane *pane = paneFor(host, session)) {
                if (pane->status == "stopped")
                    pane->status = "starting";
                pane->attached = false;
                pane->clearPlaceholder();
                attachPane(pane);
                refreshSessionUi();
            }
        } else if (tag == "restart") {
            QString session = result["session"].toString();
            SessionPane *pane =
                host == pendingRestartHost_
                    ? paneFor(host, pendingRestartSession_)
                    : nullptr;
            if (pane && !session.isEmpty() &&
                session != pane->session) {
                // Retarget the existing tab at the restarted
                // session instead of opening a duplicate; guard
                // against a stale overview pruning it before
                // the new id shows up there.
                detachPane(pane);
                pane->session = session;
                pane->status = "starting";
                pane->attached = false;
                pane->clearPlaceholder();
                pruneGuard_[host + "|" + session] =
                    QDateTime::currentMSecsSinceEpoch() + 15000;
                // Background restart: stays a placeholder and
                // attaches on activation; no focus steal.
                attachPane(pane);
                saveLayout();
                refreshSessionUi();
            } else if (pane && !session.isEmpty()) {
                pane->status = "starting";
                pane->attached = false;
                pane->clearPlaceholder();
                attachPane(pane); // current-tab only, as above
                refreshSessionUi();
            } else if (!session.isEmpty()) {
                if (const ChatInfo *chat = findChat(host, session)) {
                    ChatInfo copy = *chat;
                    openChat(copy);
                } else {
                    pendingOpenHost_ = host;
                    pendingOpenSession_ = session;
                }
            }
            pendingRestartHost_.clear();
            pendingRestartSession_.clear();
            showToast("会话已重启");
        } else if (tag == "stop") {
            showToast("已停止会话");
        } else if (tag == "unarchive") {
            showToast("已恢复归档会话，正在打开…");
            // pendingOpen was set when the restore was asked;
            // the next overview carries the session again.
            // Carry this request's split intent with it (#4).
            auto pending = pendingCreates_.take(
                host.toStdString(), "unarchive",
                QDateTime::currentMSecsSinceEpoch());
            pendingOpenSplit_ = pending && pending->split;
            if (pending) {
                pendingOpenSplitOrientation_ =
                    Qt::Orientation(pending->orientation);
                pendingOpenSplitTargetTabId_ = pending->targetTabId;
                pendingOpenSplitExpiry_ = pending->expiryMs;
            }
        }
    } else if (type == "error") {
        QString tag = ev["tag"].toString();
        if (tag == "restart") {
            pendingRestartHost_.clear();
            pendingRestartSession_.clear();
        }
        if (tag == "fork" || tag == "unarchive") {
            pendingOpenHost_.clear();
            pendingOpenSession_.clear();
            pendingOpenSplit_ = false;
        }
        // A failed create/restore consumes its own entry so
        // it cannot claim a later ordinary create (#4).
        if (tag == "startChat" || tag == "startShell" ||
            tag == "unarchive")
            pendingCreates_.take(
                host.toStdString(), tag.toStdString(),
                QDateTime::currentMSecsSinceEpoch());
        // Benign races (resume -> switch tab) must not
        // toast; see lazy_attach::suppressHostError.
        bool awaitingCurrentAttach = false;
        bool stoppedPaneCurrent = false;
        SessionPane *awaitingPane = nullptr;
        for (auto *tab : tabPages_)
            for (auto *pane : tab->panes) {
                if (pane->host != host ||
                    !paneInCurrentTab(pane))
                    continue;
                if (pane->attached && !pane->snapshotSeen) {
                    awaitingCurrentAttach = true;
                    awaitingPane = pane;
                }
                if (pane->status == "stopped")
                    stoppedPaneCurrent = true;
            }
        if (lazy_attach::suppressHostError(
                tag.toStdString(), awaitingCurrentAttach,
                stoppedPaneCurrent))
            return;
        // Attach raced session readiness (just resumed):
        // retry a couple of times before surfacing.
        if (tag == "attach" && awaitingPane &&
            awaitingPane->attachErrorRetries <
                memory_guard::kMaxAttachRetries) {
            ++awaitingPane->attachErrorRetries;
            awaitingPane->attached = false;
            const int delay = int(memory_guard::
                attachRetryDelayMs(
                    awaitingPane->attachErrorRetries));
            awaitingPane->attachRetryAfterMs =
                QDateTime::currentMSecsSinceEpoch() + delay;
            QPointer<SessionPane> guard(awaitingPane);
            QTimer::singleShot(delay, this, [this, guard] {
                if (guard && paneInCurrentTab(guard) &&
                    !guard->snapshotSeen)
                    attachPane(guard);
            });
            return;
        }
        if (isVisible())
            showError("错误：" + ev["message"].toString());
    }
}

void MainWindow::showEvent(QShowEvent *event) {
    QMainWindow::showEvent(event);
    // Tabs restored before first show must paint with real
    // geometry; refresh + log the strip state (diagnostic for
    // the v0.11.x invisible-tabs report).
    refreshTitleTabs();
    if (titleTabBar_) titleTabBar_->logState("window-show");
}

void MainWindow::changeEvent(QEvent *event) {
    QMainWindow::changeEvent(event);
    if (event->type() == QEvent::WindowStateChange && maxButton_)
        maxButton_->setGlyph(isMaximized() ? QStringLiteral("\uE923")
                                          : QStringLiteral("\uE922"));
    if (event->type() == QEvent::WindowStateChange &&
        centralLayout_) {
        const int frame =
            (isMaximized() || isFullScreen()) ? 0 : 1;
        centralLayout_->setContentsMargins(frame, frame, frame,
                                           frame);
    }
    // Returning to the window views the current tab: clear
    // its unread now (not on background attach/overview).
    if (event->type() == QEvent::ActivationChange &&
        isActiveWindow())
        stopTaskbarFlash();
    if (event->type() == QEvent::ActivationChange ||
        event->type() == QEvent::WindowStateChange)
        markActiveTabViewed();
}

void MainWindow::closeEvent(QCloseEvent *event) {
    saveLayout();
    QMainWindow::closeEvent(event);
}

void MainWindow::resizeEvent(QResizeEvent *event) {
    QMainWindow::resizeEvent(event);
    if (toast_ && toast_->isVisible())
        toast_->move((width() - toast_->width()) / 2,
                     height() - toast_->height() - 16);
    if (overlay_)
        overlay_->move((width() - overlay_->width()) / 2, 56);
    if (picker_) {
        // Keep the Ctrl+Shift+K panel centred on resize;
        // new/split pickers stay right-anchored.
        bool centred = pickerMode_ == PickerSessions &&
                       !pickerSplit_;
        picker_->move(centred
                          ? qMax(0, (width() - picker_->width()) / 2)
                          : qMax(0, width() - picker_->width() - 8),
                      38);
    }
}

bool MainWindow::eventFilter(QObject *watched, QEvent *event) {
    // Palette/picker are child overlays (not Qt::Popup
    // top-levels -- see showOverlay), so click-outside is
    // handled here: a press outside the overlay closes it
    // and is consumed, like a popup. Presses inside a
    // context menu / modal opened from the overlay are
    // exempt (their actions still need the overlay state).
    if (event->type() == QEvent::MouseButtonPress &&
        (overlay_ || picker_) &&
        !QApplication::activeModalWidget()) {
        auto *mouse = static_cast<QMouseEvent *>(event);
        QWidget *popup = QApplication::activePopupWidget();
        bool inPopup = false;
        for (QObject *o = watched; o; o = o->parent())
            if (popup && o == popup) inPopup = true;
        if (!inPopup) {
            QFrame *frame = overlay_ ? overlay_ : picker_;
            QPoint global = mouse->globalPosition().toPoint();
            if (!QRect(frame->mapToGlobal(QPoint(0, 0)),
                       frame->size())
                     .contains(global)) {
                if (overlay_) closeOverlay(false);
                else closePicker(false);
                return true;
            }
        }
    }
    // Reserved shortcuts, intercepted at application level
    // before the focus widget (terminal included) sees them.
    // The overlay input keeps its own keys (navigation/Esc);
    // Ctrl+Shift+P/H still toggle/switch overlays from there.
    if (overlayEdit_ && watched == overlayEdit_ &&
        event->type() == QEvent::InputMethod) {
        overlayComposing_ =
            !static_cast<QInputMethodEvent *>(event)
                 ->preeditString()
                 .isEmpty();
    }
    if (pickerEdit_ && watched == pickerEdit_ &&
        event->type() == QEvent::InputMethod) {
        pickerComposing_ =
            !static_cast<QInputMethodEvent *>(event)
                 ->preeditString()
                 .isEmpty();
    }
    if (event->type() == QEvent::KeyPress ||
        event->type() == QEvent::KeyRelease) {
        auto *key = static_cast<QKeyEvent *>(event);
        if (overlayEdit_ && watched == overlayEdit_ &&
            event->type() == QEvent::KeyPress &&
            handleOverlayKey(key))
            return true;
        if (pickerEdit_ && watched == pickerEdit_ &&
            event->type() == QEvent::KeyPress &&
            handlePickerKey(key))
            return true;
        if (handleShortcut(key))
            return true;
    }
    // Clicking/tabbing into a split pane makes it the focused
    // pane (titlebar tab state follows).
    if (event->type() == QEvent::FocusIn) {
        if (SessionPane *pane = paneForTerminal(watched)) {
            if (pane != focusedPane() ||
                tabIndexOfPane(pane) != tabs_->currentIndex())
                focusPane(pane, false);
        }
    }
    return QMainWindow::eventFilter(watched, event);
}

QNetworkAccessManager *MainWindow::ensureNet() {
    if (!net_) net_ = new QNetworkAccessManager(this);
    return net_;
}

void MainWindow::initNotifications() {
    QSettings ns;
    notificationsEnabled_ = ns.value("notifications/enabled", true).toBool();
    notifyCompleted_ = ns.value("notifications/completed", true).toBool();
    notifyNeedsYou_ = ns.value("notifications/needsYou", true).toBool();
    notifyError_ = ns.value("notifications/error", true).toBool();
    notifySound_ = ns.value("notifications/sound", true).toBool();
    notifyTaskbarFlash_ =
        ns.value("notifications/taskbarFlash", true).toBool();
    // WinRT toast identity: set the process AUMID now (cheap,
    // taskbar grouping); the Start Menu shortcut is created /
    // repaired automatically shortly after startup (v0.21.0:
    // no Settings button for it any more), deferred past the
    // first paint so COM + file IO stays off the ctor path.
    // ensureIdentity is idempotent and skips the rewrite when
    // the shortcut already targets this exe; the first toast
    // re-ensures as a fallback. Failure = in-app fallback.
    win_toast::setProcessAumid();
    QTimer::singleShot(0, this, [this] {
        if (!win_toast::ensureIdentity())
            toastIdentityError_ = win_toast::lastError();
        toastIdentityEnsured_ = true;
    });
}

void MainWindow::openNotifiedSession(const QString &host, const QString &session) {
    // Foreground first: openChat/focusPane on a minimized or
    // hidden window switches the tab invisibly and the click
    // looks dead (boss 2026-12-26).
    focusWindow();
    if (!host.isEmpty() && !session.isEmpty()) {
        const ChatInfo *found = findChat(host, session);
        if (!found) {
            // Host key may differ from the toast's (local vs
            // delegate identity); session ids are unique enough
            // to fall back to any host carrying it.
            for (auto it = chatsByHost_.constBegin();
                 it != chatsByHost_.constEnd() && !found; ++it)
                for (const auto &chat : it.value())
                    if (chat.session == session) { found = &chat; break; }
        }
        if (found) {
            ChatInfo chat = *found;
            openChat(chat);
        } else {
            // Cold start from an Action Center click: the
            // overview has not arrived yet; pendingOpen
            // opens it when it does.
            pendingOpenHost_ = host;
            pendingOpenSession_ = session;
        }
    }
    focusWindow();
}

void MainWindow::handleLaunchPayloadImpl(const QString &payload) {
    QString decoded = QUrl::fromPercentEncoding(payload.toUtf8());
    QStringList parts = decoded.split(QChar(0x1f));
    if (parts.size() == 2)
        openNotifiedSession(parts[0], parts[1]);
    else
        wakeExisting();
}

bool MainWindow::showWinToast(const QString &title, const QString &body,
                  const QString &host, const QString &session) {
    if (!toastIdentityEnsured_) {
        toastIdentityEnsured_ = true;
        if (!win_toast::ensureIdentity())
            toastIdentityError_ = win_toast::lastError();
    }
    bool ok = win_toast::show(
        title, body, host + QChar(0x1f) + session, notifySound_,
        [this, host, session] {
            // Activated fires on a WinRT thread.
            QMetaObject::invokeMethod(
                this, [this, host, session] {
                    openNotifiedSession(host, session);
                },
                Qt::QueuedConnection);
        });
    if (!ok) {
        lastToastError_ = win_toast::lastError();
        if (!toastIdentityError_.isEmpty())
            lastToastError_ +=
                QStringLiteral("；身份：") + toastIdentityError_;
        create_log::write(
            QStringLiteral("winrt toast failed: %1")
                .arg(lastToastError_));
    }
    return ok;
}

void MainWindow::flashTaskbarForAttention() {
#ifdef Q_OS_WIN
    HWND hwnd = reinterpret_cast<HWND>(winId());
    if (!hwnd || !IsWindow(hwnd)) return;
    // FLASHW_TIMERNOFG: keep flashing the taskbar button (and
    // caption) until the window comes to the foreground; the
    // count is ignored in this mode. Activation also sends
    // FLASHW_STOP explicitly (changeEvent), so a flash started
    // while minimized cannot outlive the user's return.
    FLASHWINFO flash{sizeof(flash), hwnd,
                     FLASHW_ALL | FLASHW_TIMERNOFG, 0, 0};
    FlashWindowEx(&flash);
#endif
}

void MainWindow::stopTaskbarFlash() {
#ifdef Q_OS_WIN
    if (!windowHandle()) return;
    HWND hwnd = reinterpret_cast<HWND>(winId());
    if (!hwnd || !IsWindow(hwnd)) return;
    FLASHWINFO flash{sizeof(flash), hwnd, FLASHW_STOP, 0, 0};
    FlashWindowEx(&flash);
#endif
}

void MainWindow::sendTestNotification() {
    if (!notificationsEnabled_) {
        showToast("通知总开关已关闭，先开启「发送 Windows 通知」");
        return;
    }
    notifyHost_.clear();
    notifySession_.clear();
    if (showWinToast("Runner 测试通知", "通知可用。点击通知将打开 RunnerQt。",
                     QString(), QString()))
        return;
    // Discriminator: stage + HRESULT in one short line the
    // boss can report verbatim (also in create.log).
    showToast(lastToastError_.isEmpty()
                  ? QStringLiteral("WinRT 通知不可用")
                  : QStringLiteral("WinRT 通知不可用：") +
                        lastToastError_);
}

void MainWindow::logForeground(const QString &line) {
    QString dir = QStandardPaths::writableLocation(
        QStandardPaths::AppDataLocation);
    if (dir.isEmpty()) return;
    QDir().mkpath(dir);
    QFile file(dir + "/foreground.log");
    if (file.size() > 64 * 1024) file.remove();
    if (file.open(QIODevice::Append | QIODevice::Text)) {
        file.write(QDateTime::currentDateTime()
                       .toString(Qt::ISODate)
                       .toUtf8());
        file.write(" ");
        file.write(line.toUtf8());
        file.write("\n");
    }
}

void MainWindow::bringToFront(QWidget *w) {
    if (w->isMinimized()) w->showNormal(); else w->show();
#ifdef Q_OS_WIN
    HWND hwnd = reinterpret_cast<HWND>(w->winId());
    if (!tryBringToFrontWin(hwnd, "immediate")) {
        QPointer<QWidget> guard(w);
        const int delays[] = {150, 400, 900};
        for (int i = 0; i < 3; ++i) {
            const bool last = i == 2;
            QTimer::singleShot(delays[i], w, [guard, hwnd, last] {
                if (!guard || !IsWindow(hwnd)) return;
                if (GetForegroundWindow() == hwnd) return;
                if (tryBringToFrontWin(hwnd, "retry")) {
                    guard->raise();
                    guard->activateWindow();
                } else if (last) {
                    FLASHWINFO flash{sizeof(flash), hwnd,
                                     FLASHW_ALL | FLASHW_TIMERNOFG,
                                     3, 0};
                    FlashWindowEx(&flash);
                }
            });
        }
    }
#endif
    w->raise();
    w->activateWindow();
    if (QWindow *win = w->windowHandle()) win->requestActivate();
}

void MainWindow::focusWindow() {
    bringToFront(enrollDialog_ ? static_cast<QWidget *>(enrollDialog_)
                               : static_cast<QWidget *>(this));
}

void MainWindow::collectNotification(const ChatInfo &chat,
                         QVector<PendingNotification> &out) {
    // Currently open in the active window: no notification
    // (iOS clears unread on open). Minimized/background still
    // notifies, including for the open session.
    // Visible = its pane is in the active tab (either split
    // half counts) of the active window.
    SessionPane *pane = paneFor(chat.host, chat.session);
    bool viewing = pane && tabIndexOfPane(pane) == tabs_->currentIndex() &&
                   isVisible() && isActiveWindow() && !isMinimized();
    notify_logic::Kind kind = notifyTracker_.observe(
        chat.host.toStdString(), chat.session.toStdString(),
        {chat.status.toStdString(), chat.unread}, viewing,
        QDateTime::currentMSecsSinceEpoch());
    if (kind != notify_logic::Kind::None) {
        QString title = displayTitle(chat.host, chat.session,
                                     chat.title);
        if (chat.isMissionMember())
            title += "（Mission：" + chat.missionTitle +
                     (chat.handle.isEmpty()
                          ? QString()
                          : " · @" + chat.handle) +
                     "）";
        out.append({kind, chat.host, chat.session, title});
    }
}

QString MainWindow::notifyLabel(notify_logic::Kind kind) {
    switch (kind) {
    case notify_logic::Kind::NeedsYou: return "需要你的决定";
    case notify_logic::Kind::Error: return "会话出错";
    default: return "任务完成";
    }
}

void MainWindow::presentNotifications(const QVector<PendingNotification> &all) {
    QVector<PendingNotification> items;
    for (const auto &item : all) {
        bool on = item.kind == notify_logic::Kind::Completed
                      ? notifyCompleted_
                  : item.kind == notify_logic::Kind::NeedsYou
                      ? notifyNeedsYou_
                      : notifyError_;
        if (on) items.append(item);
    }
    if (items.isEmpty() || !notificationsEnabled_) return;
    for (const auto &item : items) {
        if (notify_logic::shouldFlashTaskbar(
                item.kind, notifyTaskbarFlash_, isVisible(),
                isActiveWindow(), isMinimized())) {
            flashTaskbarForAttention();
            break;
        }
    }
    // WinRT toast (Action Center); in-app toast fallback.
    {
        QString title, body;
        if (items.size() == 1) {
            const auto &item = items.first();
            QString hostName = hostNames_.value(item.host);
            title = notifyLabel(item.kind) + "：" + item.title;
            body = hostName.isEmpty() ? "点击打开会话"
                                      : hostName + " · 点击打开会话";
        } else {
            title = QString("Runner：%1 个会话有更新").arg(items.size());
            QStringList lines;
            for (int i = 0; i < items.size() && i < 5; ++i) {
                QString hostName = hostNames_.value(items[i].host);
                lines.append("· " + notifyLabel(items[i].kind) + "：" +
                             items[i].title +
                             (hostName.isEmpty() ? "" : "（" + hostName + "）"));
            }
            if (items.size() > 5)
                lines.append(QString("…等 %1 个会话").arg(items.size()));
            body = lines.join('\n');
        }
        if (showWinToast(title, body, items.first().host,
                         items.first().session))
            return;
    }
    // No tray icon (boss ruling): WinRT is the only system
    // notification path; fallback is an in-app toast.
    showToast(items.size() == 1
                  ? notifyLabel(items.first().kind) + "：" +
                        items.first().title
                  : QString("Runner：%1 个会话有更新")
                        .arg(items.size()));
}

QString MainWindow::currentVersion() {
    return QString::fromUtf8(rq_core_version());
}

void MainWindow::maybeAutoCheckUpdate() {
    if (!isVisible()) {
        // Enrollment gate still up; retry a few times, then
        // give up until next launch (manual check still works).
        if (++autoCheckAttempts_ <= 6)
            QTimer::singleShot(15000, this,
                               [this] { maybeAutoCheckUpdate(); });
        return;
    }
    QSettings s;
    bool enabled = s.value("update/autoCheck", true).toBool();
    qint64 last = s.value("update/lastCheck", 0).toLongLong();
    if (!update_logic::autoCheckDue(
            enabled, last, QDateTime::currentSecsSinceEpoch()))
        return;
    // Record the attempt up front: offline/rate-limited still
    // counts, so a broken network never causes a check loop.
    s.setValue("update/lastCheck", QDateTime::currentSecsSinceEpoch());
    s.sync();
    checkForUpdates(false);
}

void MainWindow::checkForUpdates(bool manual) {
    if (updateCheckInFlight_) {
        if (manual) showToast("正在检查更新…");
        return;
    }
    updateCheckInFlight_ = true;
    if (settingsCheckBtn_) settingsCheckBtn_->setEnabled(false);
    if (settingsUpdateStatus_)
        settingsUpdateStatus_->setText("正在检查更新…");
    QNetworkRequest req(QUrl(
        "https://api.github.com/repos/syrr/runner-qt/releases/latest"));
    req.setRawHeader("Accept", "application/vnd.github+json");
    req.setRawHeader("X-GitHub-Api-Version", "2022-11-28");
    req.setHeader(QNetworkRequest::UserAgentHeader,
                  "RunnerQt/" + currentVersion());
    req.setTransferTimeout(15000);
    QNetworkReply *reply = ensureNet()->get(req);
    connect(reply, &QNetworkReply::finished, this,
            [this, reply, manual] {
        updateCheckInFlight_ = false;
        if (settingsCheckBtn_) settingsCheckBtn_->setEnabled(true);
        int status = reply->attribute(
            QNetworkRequest::HttpStatusCodeAttribute).toInt();
        QByteArray body = reply->readAll();
        reply->deleteLater();
        auto fail = [this, manual](const QString &why) {
            // Auto check fails silently (offline, rate limit).
            if (settingsUpdateStatus_)
                settingsUpdateStatus_->setText("检查失败：" + why);
            if (manual && !settingsUpdateStatus_)
                framelessMessage(this, "检查更新",
                                 "检查失败：" + why, {"确定"});
        };
        if (status == 403 || status == 429) {
            fail("GitHub API 限流，稍后再试");
            return;
        }
        if (status != 200) {
            fail(status ? QString("GitHub 返回 HTTP %1").arg(status)
                        : QString("网络不可用"));
            return;
        }
        QJsonObject rel = QJsonDocument::fromJson(body).object();
        QString tag = rel["tag_name"].toString();
        if (tag.isEmpty()) {
            fail("响应无法解析");
            return;
        }
        QSettings s;
        s.setValue("update/lastCheck",
                   QDateTime::currentSecsSinceEpoch());
        s.sync();
        if (!update_logic::isNewer(tag.toStdString(),
                                   currentVersion().toStdString())) {
            updateAvailable_ = false;
            refreshUpdateUi();
            if (settingsUpdateStatus_)
                settingsUpdateStatus_->setText(
                    "已是最新版本 v" + currentVersion());
            if (manual && !settingsUpdateStatus_)
                showToast("已是最新版本 v" + currentVersion());
            return;
        }
        UpdateInfo info;
        info.tag = tag;
        info.version = QString::fromStdString(
            update_logic::normalizeVersion(tag.toStdString()));
        info.notesUrl = rel["html_url"].toString();
        for (const auto &v : rel["assets"].toArray()) {
            QJsonObject asset = v.toObject();
            QString name = asset["name"].toString();
            if (name == "runner-qt-windows.zip") {
                info.assetUrl =
                    asset["browser_download_url"].toString();
                info.size = asset["size"].toVariant().toLongLong();
                // GitHub publishes "sha256:<hex>" digests.
                info.sha256 = QString::fromStdString(
                    update_logic::extractSha256(
                        asset["digest"].toString().toStdString()));
            } else if (name == "runner-qt-windows.zip.sha256") {
                info.sha256Url =
                    asset["browser_download_url"].toString();
            }
        }
        if (info.sha256.isEmpty())
            info.sha256 = QString::fromStdString(
                update_logic::extractSha256(
                    rel["body"].toString().toStdString()));
        update_ = info;
        updateAvailable_ = !info.assetUrl.isEmpty();
        refreshUpdateUi();
        if (!updateAvailable_) {
            fail("新版本缺少 Windows 安装包");
            return;
        }
        bool dismissed =
            s.value("update/dismissedVersion").toString() ==
            info.version;
        if (manual || !dismissed) {
            if (updateBanner_) updateBanner_->show();
            showToast("发现新版本 v" + info.version +
                      "，点顶部横幅下载");
        }
    });
}

void MainWindow::refreshUpdateUi() {
    if (settingsButton_)
        settingsButton_->setToolTip(
            updateAvailable_
                ? "设置（有新版本 v" + update_.version + "）"
                : "设置 (Ctrl+,)");
    if (updateBannerLabel_ && updateAvailable_)
        updateBannerLabel_->setText(
            "RunnerQt v" + update_.version + " 已发布（当前 v" +
            currentVersion() + "）");
    if (updateBannerDownload_) {
        updateBannerDownload_->setText(
            downloadedVersion_ == update_.version && updateAvailable_
                ? "立即更新"
                : "下载更新");
        updateBannerDownload_->setEnabled(!downloading_);
    }
    if (settingsUpdateStatus_ && updateAvailable_)
        settingsUpdateStatus_->setText(
            "发现新版本 v" + update_.version + "（当前 v" +
            currentVersion() + "）");
    if (settingsDownloadBtn_) {
        settingsDownloadBtn_->setVisible(updateAvailable_);
        settingsDownloadBtn_->setText(
            downloadedVersion_ == update_.version
                ? "立即更新到 v" + update_.version
                : "下载更新 v" + update_.version);
        settingsDownloadBtn_->setEnabled(!downloading_);
    }
    if (settingsNotesBtn_)
        settingsNotesBtn_->setVisible(updateAvailable_ &&
                                      !update_.notesUrl.isEmpty());
    if (settingsCheckBtn_)
        settingsCheckBtn_->setEnabled(!updateCheckInFlight_);
}

void MainWindow::downloadUpdate() {
    if (!updateAvailable_ || downloading_) return;
    if (downloadedVersion_ == update_.version &&
        QFile::exists(downloadZipPath_)) {
        promptApplyUpdate(); // already downloaded + verified
        return;
    }
    downloading_ = true;
    downloadCancelled_ = false;
    refreshUpdateUi();
    showDownloadDialog();
    if (!update_.sha256.isEmpty() || update_.sha256Url.isEmpty()) {
        startDownloadAttempt(0);
        return;
    }
    // No digest/notes hash: fetch the published .sha256 asset
    // first (mirror, then direct); without a hash we refuse to
    // download at all rather than apply unverified bytes.
    setDownloadStatus("正在获取 SHA-256 校验文件…");
    fetchChecksum(0);
}

void MainWindow::fetchChecksum(int attempt) {
    QString url = QString::fromStdString(update_logic::mirrorUrl(
        update_.sha256Url.toStdString(), attempt));
    QNetworkRequest req{QUrl(url)};
    req.setHeader(QNetworkRequest::UserAgentHeader,
                  "RunnerQt/" + currentVersion());
    req.setAttribute(QNetworkRequest::RedirectPolicyAttribute,
                     QNetworkRequest::NoLessSafeRedirectPolicy);
    req.setTransferTimeout(20000);
    QNetworkReply *reply = ensureNet()->get(req);
    downloadReply_ = reply;
    connect(reply, &QNetworkReply::finished, this,
            [this, reply, attempt] {
        downloadReply_ = nullptr;
        int status = reply->attribute(
            QNetworkRequest::HttpStatusCodeAttribute).toInt();
        QString text = QString::fromUtf8(reply->readAll());
        reply->deleteLater();
        if (downloadCancelled_) {
            finishDownloadCancelled();
            return;
        }
        QString hash = QString::fromStdString(
            update_logic::extractSha256(text.toStdString()));
        if (status == 200 && !hash.isEmpty()) {
            update_.sha256 = hash;
            startDownloadAttempt(0);
        } else if (attempt + 1 <
                   update_logic::downloadAttemptCount()) {
            fetchChecksum(attempt + 1);
        } else {
            downloading_ = false;
            closeDownloadDialog();
            refreshUpdateUi();
            framelessMessage(
                this, "更新",
                "无法获取 v" + update_.version +
                    " 的 SHA-256 校验值，已停止下载（不应用未校验的"
                    "文件）。可稍后重试，或打开发行说明手动下载。",
                {"确定"});
        }
    });
}

void MainWindow::showDownloadDialog() {
    auto *dialog = new frameless::Dialog(
        this, "下载更新 v" + update_.version);
    dialog->setAttribute(Qt::WA_DeleteOnClose);
    dialog->setMinimumWidth(420);
    auto *body = new QWidget(dialog);
    auto *layout = new QVBoxLayout(body);
    layout->setContentsMargins(16, 14, 16, 14);
    layout->setSpacing(10);
    downloadStatus_ = new QLabel("准备下载…", body);
    downloadStatus_->setWordWrap(true);
    layout->addWidget(downloadStatus_);
    downloadBar_ = new QProgressBar(body);
    downloadBar_->setRange(0, 100);
    downloadBar_->setValue(0);
    layout->addWidget(downloadBar_);
    auto *row = new QHBoxLayout;
    row->addStretch();
    auto *cancel = new QPushButton("取消", body);
    connect(cancel, &QPushButton::clicked, this,
            [this] { cancelDownload(); });
    row->addWidget(cancel);
    layout->addLayout(row);
    dialog->contentLayout()->addWidget(body);
    downloadDialog_ = dialog;
    // Closing the dialog (X) cancels like the button.
    connect(dialog, &QDialog::finished, this, [this](int) {
        if (downloading_) cancelDownload();
    });
    dialog->show();
}

void MainWindow::setDownloadStatus(const QString &text) {
    if (downloadStatus_) downloadStatus_->setText(text);
}

void MainWindow::closeDownloadDialog() {
    if (downloadDialog_) {
        auto *dialog = downloadDialog_.data();
        downloadDialog_ = nullptr;
        dialog->close();
    }
}

void MainWindow::cancelDownload() {
    if (!downloading_) return;
    downloadCancelled_ = true;
    if (downloadReply_)
        downloadReply_->abort(); // finished handler cleans up
    else
        finishDownloadCancelled();
}

void MainWindow::finishDownloadCancelled() {
    downloading_ = false;
    if (downloadFile_) {
        downloadFile_->close();
        downloadFile_->remove();
        delete downloadFile_;
        downloadFile_ = nullptr;
    }
    closeDownloadDialog();
    refreshUpdateUi();
    showToast("已取消下载更新");
}

void MainWindow::startDownloadAttempt(int attempt) {
    downloadAttempt_ = attempt;
    QString dir = QStandardPaths::writableLocation(
                      QStandardPaths::TempLocation) +
                  "/runner-qt-update-" + update_.version;
    QDir().mkpath(dir);
    downloadZipPath_ = dir + "/runner-qt-windows.zip";
    QString partPath = downloadZipPath_ + ".part";
    downloadFile_ = new QFile(partPath);
    if (!downloadFile_->open(QIODevice::WriteOnly |
                             QIODevice::Truncate)) {
        delete downloadFile_;
        downloadFile_ = nullptr;
        downloading_ = false;
        closeDownloadDialog();
        refreshUpdateUi();
        framelessMessage(this, "更新",
                         "无法写入临时目录：" + dir, {"确定"});
        return;
    }
    QString url = QString::fromStdString(update_logic::mirrorUrl(
        update_.assetUrl.toStdString(), attempt));
    setDownloadStatus("正在经 " +
                      QString::fromStdString(
                          update_logic::attemptLabel(attempt)) +
                      " 下载 v" + update_.version + "…");
    if (downloadBar_) downloadBar_->setValue(0);
    QNetworkRequest req{QUrl(url)};
    req.setHeader(QNetworkRequest::UserAgentHeader,
                  "RunnerQt/" + currentVersion());
    req.setAttribute(QNetworkRequest::RedirectPolicyAttribute,
                     QNetworkRequest::NoLessSafeRedirectPolicy);
    req.setTransferTimeout(120000);
    QNetworkReply *reply = ensureNet()->get(req);
    downloadReply_ = reply;
    connect(reply, &QNetworkReply::readyRead, this, [this, reply] {
        if (downloadFile_) downloadFile_->write(reply->readAll());
    });
    connect(reply, &QNetworkReply::downloadProgress, this,
            [this](qint64 received, qint64 total) {
        if (total <= 0 && update_.size > 0) total = update_.size;
        if (downloadBar_ && total > 0)
            downloadBar_->setValue(int(received * 100 / total));
        setDownloadStatus(
            QString("正在下载 v%1（%2）：%3 / %4 MB")
                .arg(update_.version,
                     QString::fromStdString(
                         update_logic::attemptLabel(
                             downloadAttempt_)))
                .arg(received / 1048576.0, 0, 'f', 1)
                .arg(total > 0 ? QString::number(total / 1048576.0,
                                                 'f', 1)
                               : QString("?")));
    });
    connect(reply, &QNetworkReply::finished, this,
            [this, reply, attempt, partPath] {
        downloadReply_ = nullptr;
        int status = reply->attribute(
            QNetworkRequest::HttpStatusCodeAttribute).toInt();
        if (downloadFile_) {
            downloadFile_->write(reply->readAll());
            downloadFile_->close();
        }
        bool ok = reply->error() == QNetworkReply::NoError &&
                  status == 200;
        QString errorText = reply->errorString();
        reply->deleteLater();
        if (downloadCancelled_) {
            finishDownloadCancelled();
            return;
        }
        auto discardPart = [this, partPath] {
            if (downloadFile_) {
                delete downloadFile_;
                downloadFile_ = nullptr;
            }
            QFile::remove(partPath);
        };
        if (!ok) {
            discardPart();
            if (attempt + 1 <
                update_logic::downloadAttemptCount()) {
                startDownloadAttempt(attempt + 1);
                return;
            }
            downloading_ = false;
            closeDownloadDialog();
            refreshUpdateUi();
            framelessMessage(
                this, "更新",
                "下载失败（全部镜像与直连均失败）：" + errorText +
                    "\n可稍后重试，或打开发行说明手动下载。",
                {"确定"});
            return;
        }
        if (downloadFile_) {
            delete downloadFile_;
            downloadFile_ = nullptr;
        }
        QFile::remove(downloadZipPath_);
        if (!QFile::rename(partPath, downloadZipPath_)) {
            QFile::remove(partPath);
            downloading_ = false;
            closeDownloadDialog();
            refreshUpdateUi();
            framelessMessage(this, "更新",
                             "下载文件落盘失败，已停止。", {"确定"});
            return;
        }
        verifyDownloadedZip(attempt);
    });
}

QString MainWindow::fileSha256(const QString &path) {
    QFile file(path);
    if (!file.open(QIODevice::ReadOnly)) return {};
    QCryptographicHash hash(QCryptographicHash::Sha256);
    if (!hash.addData(&file)) return {};
    return QString::fromLatin1(hash.result().toHex());
}

void MainWindow::verifyDownloadedZip(int attempt) {
    setDownloadStatus("下载完成，正在校验 SHA-256…");
    if (downloadBar_) downloadBar_->setValue(100);
    QString actual = fileSha256(downloadZipPath_);
    if (update_.sha256.isEmpty() ||
        !update_logic::sha256Matches(update_.sha256.toStdString(),
                                     actual.toStdString())) {
        QFile::remove(downloadZipPath_);
        if (!update_.sha256.isEmpty() &&
            attempt + 1 < update_logic::downloadAttemptCount()) {
            // This source served wrong bytes; try the next
            // mirror/direct source in the chain.
            setDownloadStatus("文件校验不符，切换下载源重试…");
            startDownloadAttempt(attempt + 1);
            return;
        }
        downloading_ = false;
        closeDownloadDialog();
        refreshUpdateUi();
        framelessMessage(
            this, "更新",
            update_.sha256.isEmpty()
                ? "该版本未发布 SHA-256 校验值，已删除下载文件，"
                  "不应用未校验的更新。"
                : "SHA-256 校验不符，已删除下载文件，不应用该更新。\n"
                  "期望：" + update_.sha256 + "\n实际：" + actual,
            {"确定"});
        return;
    }
    downloading_ = false;
    downloadedVersion_ = update_.version;
    closeDownloadDialog();
    refreshUpdateUi();
    promptApplyUpdate();
}

void MainWindow::promptApplyUpdate() {
    int choice = framelessMessage(
        this, "更新到 v" + update_.version,
        "已下载并通过 SHA-256 校验。\n\n"
        "「立即重启更新」会替换当前程序并重启（会话仅分离，"
        "不会结束）；旧版保留为 runner-qt.exe.old-v" +
            currentVersion() + "，出问题可手动改名回滚。\n"
        "也可以先打开下载文件夹手动处理。",
        {"立即重启更新", "稍后", "打开下载文件夹"});
    if (choice == 0)
        extractAndApply();
    else if (choice == 2)
        QDesktopServices::openUrl(QUrl::fromLocalFile(
            QFileInfo(downloadZipPath_).absolutePath()));
}

void MainWindow::extractAndApply() {
    QString dir = QFileInfo(downloadZipPath_).absolutePath() +
                  "/extracted";
    QDir(dir).removeRecursively();
    QDir().mkpath(dir);
    showToast("正在解压更新…");
    auto *process = new QProcess(this);
    auto onDone = [this, process, dir](bool ok) {
        if (process->property("done").toBool()) return;
        process->setProperty("done", true);
        process->deleteLater();
        QString newExe = dir + "/runner-qt.exe";
        if (!ok || !QFile::exists(newExe)) {
            // Recursive fallback: zip layout may gain a folder.
            QDirIterator it(dir, {"runner-qt.exe"}, QDir::Files,
                            QDirIterator::Subdirectories);
            newExe = it.hasNext() ? it.next() : QString();
        }
        if (newExe.isEmpty() || QFileInfo(newExe).size() < 1048576) {
            int choice = framelessMessage(
                this, "更新",
                "解压失败或安装包内容异常，未做任何替换。\n"
                "已校验的 zip 在下载文件夹中，可手动解压替换。",
                {"打开下载文件夹", "确定"});
            if (choice == 0)
                QDesktopServices::openUrl(QUrl::fromLocalFile(
                    QFileInfo(downloadZipPath_).absolutePath()));
            return;
        }
        applyUpdate(newExe);
    };
    connect(process,
            QOverload<int, QProcess::ExitStatus>::of(
                &QProcess::finished),
            this, [process, onDone](int code, QProcess::ExitStatus) {
                onDone(code == 0);
            });
    connect(process, &QProcess::errorOccurred, this,
            [this, process, dir, onDone](QProcess::ProcessError) {
        // No tar.exe (very old Windows): PowerShell fallback.
        if (process->property("retried").toBool()) {
            onDone(false);
            return;
        }
        process->setProperty("retried", true);
        process->start(
            "powershell",
            {"-NoProfile", "-NonInteractive", "-Command",
             "Expand-Archive -LiteralPath '" +
                 QString(downloadZipPath_).replace("'", "''") +
                 "' -DestinationPath '" +
                 QString(dir).replace("'", "''") + "' -Force"});
    });
    // bsdtar ships with Windows 10 1803+ and reads zip.
    process->start("tar", {"-xf", downloadZipPath_, "-C", dir});
}

void MainWindow::applyUpdate(const QString &newExe) {
#ifdef Q_OS_WIN
    QString exePath = QCoreApplication::applicationFilePath();
    QString oldPath = exePath + ".old-v" + currentVersion();
    auto failWithFolder = [this](const QString &why) {
        int choice = framelessMessage(
            this, "更新", why + "\n未完成替换，当前版本不受影响。",
            {"打开下载文件夹", "确定"});
        if (choice == 0)
            QDesktopServices::openUrl(QUrl::fromLocalFile(
                QFileInfo(downloadZipPath_).absolutePath()));
    };
    if (QFile::exists(oldPath) && !QFile::remove(oldPath)) {
        failWithFolder("无法删除上一代备份 " +
                       QFileInfo(oldPath).fileName() +
                       "（可能仍有旧实例在运行）。");
        return;
    }
    // Windows allows renaming a running exe; that frees the
    // original path for the new binary. Any failure before the
    // new exe is in place renames the old one back (rollback).
    if (!QFile::rename(exePath, oldPath)) {
        failWithFolder("无法替换当前程序文件（目录可能不可写，"
                       "或有其他实例在运行）。");
        return;
    }
    if (!QFile::copy(newExe, exePath)) {
        QFile::remove(exePath);
        QFile::rename(oldPath, exePath); // rollback
        failWithFolder("写入新版本失败，已回滚到当前版本。");
        return;
    }
    saveLayout();
    // --rq-restarted: the new exe must take over as the
    // single instance once this process exits, not wake it
    // and exit itself (see main()).
    if (!QProcess::startDetached(
            exePath, {QStringLiteral("--rq-restarted")},
            QFileInfo(exePath).absolutePath())) {
        QFile::remove(exePath);
        QFile::rename(oldPath, exePath); // rollback
        failWithFolder("新版本启动失败，已回滚到当前版本。");
        return;
    }
    QApplication::quit();
#else
    Q_UNUSED(newExe);
    int choice = framelessMessage(
        this, "更新",
        "当前平台不支持原地替换；已校验的 zip 在下载文件夹中，"
        "请手动解压替换。",
        {"打开下载文件夹", "确定"});
    if (choice == 0)
        QDesktopServices::openUrl(QUrl::fromLocalFile(
            QFileInfo(downloadZipPath_).absolutePath()));
#endif
}

void MainWindow::showEnrollmentDialog() {
    if (enrollDialog_) return;
    enrollDialog_ = new frameless::Dialog(nullptr, "注册 RunnerQt");
    enrollDialog_->setMinimumWidth(420);
    auto *body = new QWidget(enrollDialog_);
    auto *layout = new QVBoxLayout(body);
    layout->setContentsMargins(20, 18, 20, 18);
    layout->setSpacing(12);
    auto *brandRow = new QHBoxLayout;
    auto *brand = new QLabel(body);
    brand->setPixmap(runnerIcon("brand-mark.svg").pixmap(28, 28));
    brandRow->addWidget(brand);
    auto *heading = new QLabel("欢迎使用 RunnerQt", body);
    QFont hf = heading->font(); hf.setPointSize(14); hf.setBold(true);
    heading->setFont(hf);
    brandRow->addWidget(heading);
    brandRow->addStretch();
    layout->addLayout(brandRow);
    auto *intro = new QLabel(
        "本机尚未注册到你的 Runner 账户。注册后即可看到所有节点，"
        "并通过 PIN 配对连接它们。", body);
    intro->setWordWrap(true);
    layout->addWidget(intro);
    enrollStatus_ = new QLabel(
        "点击「开始注册」，将自动打开浏览器批准页，"
        "确认后本窗口会自动进入主界面。", body);
    enrollStatus_->setWordWrap(true);
    layout->addWidget(enrollStatus_);
    auto *row = new QHBoxLayout;
    enrollButton_ = new QPushButton("开始注册", body);
    enrollButton_->setDefault(true);
    connect(enrollButton_, &QPushButton::clicked, this, [this] {
        if (enrollWaiting_) {
            // Approval pending: the same button reopens the
            // approval page (browser closed / didn't come up).
            if (!enrollUrl_.isEmpty() &&
                !QDesktopServices::openUrl(QUrl(enrollUrl_)))
                enrollStatus_->setText(
                    "无法打开浏览器，请手动打开批准页：\n" + enrollUrl_);
            return;
        }
        enrollButton_->setEnabled(false);
        enrollButton_->setText("正在获取验证码…");
        enrollStatus_->setText("正在向 Runner 申请验证码…");
        sendCommand({{"cmd", "enroll"}});
    });
    auto *quit = new QPushButton("退出", body);
    connect(quit, &QPushButton::clicked, this, [] { QApplication::quit(); });
    row->addWidget(enrollButton_);
    row->addStretch();
    row->addWidget(quit);
    layout->addLayout(row);
    enrollDialog_->contentLayout()->addWidget(body);
    connect(enrollDialog_, &QDialog::finished, this, [this](int) {
        if (!enrolled_ && !isVisible()) QApplication::quit();
    });
    enrollDialog_->show();
}

void MainWindow::updateEnrollmentDialog(const QJsonObject &ev) {
    if (!enrollDialog_) showEnrollmentDialog();
    enrollUrl_ = ev["url"].toString();
    if (enrollUrl_.isEmpty()) {
        enrollWaiting_ = false;
        enrollStatus_->setText("注册失败：批准链接缺失");
        enrollButton_->setText("重新注册");
        enrollButton_->setEnabled(true);
        return;
    }
    enrollWaiting_ = true;
    // Single-button flow: open the approval page right away;
    // the button then reopens it if needed.
    bool opened = !enrollUrl_.isEmpty() &&
                  QDesktopServices::openUrl(QUrl(enrollUrl_));
    enrollStatus_->setText(
        QString("验证码：%1\n%2在浏览器确认批准后，本窗口会自动进入主界面。")
            .arg(ev["userCode"].toString(),
                 opened ? "已打开浏览器批准页，"
                        : "无法自动打开浏览器，点击按钮重试，"));
    enrollButton_->setText(opened ? "重新打开浏览器批准"
                                  : "打开浏览器批准");
    enrollButton_->setEnabled(!enrollUrl_.isEmpty());
}

void MainWindow::closeEnrollmentDialog() {
    enrollWaiting_ = false;
    enrollUrl_.clear();
    if (enrollDialog_) {
        enrollDialog_->close();
        enrollDialog_->deleteLater();
        enrollDialog_ = nullptr;
    }
}

void MainWindow::onNodes(const QJsonObject &ev) {
    hosts_ = ev["hosts"].toArray();
    selfId_ = ev["selfId"].toString();
    QJsonArray paired = ev["paired"].toArray();
    pairedIds_.clear();
    for (const auto &v : paired) pairedIds_.insert(v.toString());
    for (const auto &value : hosts_) {
        QJsonObject host = value.toObject();
        QString id = host["id"].toString();
        hostNames_[id] = host["name"].toString();
        hostOnline_[id] = host["online"].toBool();
        bool isSelf = host["self"].toBool() || id == selfId_;
        if (host["online"].toBool() && !isSelf && paired.contains(id))
            sendCommand({{"cmd", "connect"}, {"host", id},
                         {"name", host["name"].toString()}});
    }
    if (rebuildDirectTable_) rebuildDirectTable_();
    refreshSessionUi();
}

QStringList MainWindow::paneSessions(const QJsonObject &pane) {
    QStringList out;
    if (pane.contains("session")) {
        QString s = pane["session"].toString();
        if (!s.isEmpty()) out.append(s);
    }
    for (const char *key : {"a", "b"})
        if (pane[key].isObject()) out += paneSessions(pane[key].toObject());
    return out;
}

void MainWindow::applyAskOverride(ChatInfo &chat) {
    if (chat.missionId.isEmpty() || chat.handle.isEmpty() ||
        chat.status == "stopped" || chat.status == "error")
        return;
    for (const MissionInfo &mission : missionsByHost_.value(chat.host)) {
        if (mission.id != chat.missionId) continue;
        for (const AskInfo &ask : mission.asks)
            if (ask.from == chat.handle) {
                chat.status = "needsYou";
                return;
            }
    }
}

void MainWindow::onOverview(const QString &host, const QJsonObject &overview) {
    QElapsedTimer perfTimer;
    if (perf_log::enabled()) perfTimer.start();
    // Host terminal palette: follow it per pane; absent or
    // malformed reverts to the built-in palette. setPalette
    // no-ops when unchanged, so ticks don't flicker.
    session_actions_logic::Palette palette =
        parseHostPalette(overview["terminalPalette"]);
    // Incremental (v0.20.0, overview_diff.h): downstream work
    // is driven by what actually changed vs the previous
    // overview of this host. An identical tick (the common
    // periodic case) now costs only the synthesis + diff.
    const bool paletteChanged =
        hostPalettes_.value(host) != palette;
    if (palette.valid)
        hostPalettes_[host] = palette;
    else
        hostPalettes_.remove(host);
    if (paletteChanged)
        for (auto *tab : tabPages_)
            for (auto *pane : tab->panes)
                if (pane->host == host)
                    pane->term->setPalette(
                        effectivePalette(host));

    QMap<QString, QString> projectNames;
    for (const auto &p : overview["projects"].toArray())
        projectNames[p.toObject()["id"].toString()] = p.toObject()["name"].toString();
    QJsonObject sessions = overview["sessions"].toObject();
    auto fillFromSession = [&](ChatInfo &chat, const QJsonObject &info) {
        chat.title = info["title"].toString();
        chat.status = info["status"].toString("idle");
        chat.kind = info["kind"].toString("chat");
        chat.runtime = info["runtime"].toString();
        chat.cwd = info["cwd"].toString();
        chat.unread = info["unread"].toBool();
        if (info["forkable"].isBool())
            chat.forkable = info["forkable"].toBool();
        QJsonObject checkout = info["checkout"].toObject();
        chat.branch = checkout["branch"].toString();
        chat.commit = checkout["commit"].toString();
        chat.checkoutTop = checkout["top"].toString();
    };
    QVector<ChatInfo> chats;
    QSet<QString> seen;
    for (const auto &t : overview["tabs"].toArray()) {
        QJsonObject tab = t.toObject();
        QStringList ids = paneSessions(tab["panes"].toObject());
        for (const auto &sh : tab["shells"].toArray()) ids.append(sh.toString());
        for (const QString &id : ids) {
            if (seen.contains(id) || !sessions.contains(id)) continue;
            seen.insert(id);
            ChatInfo chat;
            chat.host = host;
            chat.session = id;
            chat.tab = tab["id"].toString();
            fillFromSession(chat, sessions[id].toObject());
            if (chat.title.isEmpty()) chat.title = tab["name"].toString();
            if (chat.title.isEmpty()) chat.title = id.left(8);
            chat.project = projectNames.value(tab["project"].toString());
            chats.append(chat);
        }
    }
    // Missions: member sessions + shells become regular chats
    // annotated with mission/handle (visibility only; no
    // feed/crew editing). A member already in a tab keeps its
    // tab and just gains the annotation.
    QVector<MissionInfo> missions;
    for (const auto &m : overview["missions"].toArray()) {
        QJsonObject obj = m.toObject();
        MissionInfo mission;
        mission.host = host;
        mission.id = obj["id"].toString();
        if (mission.id.isEmpty()) continue;
        mission.title = obj["title"].toString();
        if (mission.title.isEmpty()) mission.title = mission.id.left(8);
        mission.crew = obj["crew"].toString();
        mission.state = obj["state"].toString();
        mission.phase = obj["phase"].toString();
        mission.project =
            projectNames.value(obj["project"].toString());
        for (const auto &a : obj["asks"].toArray()) {
            QJsonObject askObj = a.toObject();
            AskInfo ask;
            ask.question = askObj["question"].toString();
            ask.from = askObj["from"].toString();
            ask.prompt = askObj["prompt"].toString();
            for (const auto &c : askObj["choices"].toArray())
                ask.choices.append(c.toString());
            if (!ask.prompt.isEmpty() || !ask.from.isEmpty())
                mission.asks.append(ask);
        }
        auto addMember = [&](const QString &id, const QString &handle,
                             bool lead, bool shell) {
            if (id.isEmpty()) return;
            mission.memberSessions.append(id);
            for (ChatInfo &existing : chats) {
                if (existing.session == id) {
                    existing.missionId = mission.id;
                    existing.missionTitle = mission.title;
                    existing.handle = handle;
                    existing.lead = lead;
                    return;
                }
            }
            if (!sessions.contains(id)) return;
            ChatInfo chat;
            chat.host = host;
            chat.session = id;
            fillFromSession(chat, sessions[id].toObject());
            if (chat.kind.isEmpty() || chat.kind == "chat")
                chat.kind = shell ? "shell" : "agent";
            if (chat.title.isEmpty())
                chat.title = handle.isEmpty() ? id.left(8) : handle;
            chat.missionId = mission.id;
            chat.missionTitle = mission.title;
            chat.handle = handle;
            chat.lead = lead;
            chat.project = mission.project;
            chats.append(chat);
        };
        for (const auto &mem : obj["members"].toArray()) {
            QJsonObject member = mem.toObject();
            addMember(member["session"].toString(),
                      member["handle"].toString(),
                      member["lead"].toBool(), false);
        }
        for (const auto &sh : obj["shells"].toArray())
            addMember(sh.toString(), QString(), false, true);
        missions.append(mission);
    }
    const bool missionsChanged = !overview_diff::missionsEqual(
        missionsByHost_.value(host), missions);
    missionsByHost_[host] = missions;
    for (ChatInfo &chat : chats) applyAskOverride(chat);
    // Archived direct sessions (local daemon only; companion
    // overviews never carry this). Kept apart from chats so
    // pane pruning still treats archiving as "gone".
    QVector<ChatInfo> archived;
    for (const auto &a : overview["archived"].toArray()) {
        QJsonObject obj = a.toObject();
        ChatInfo chat;
        chat.host = host;
        chat.session = obj["session"].toString();
        if (chat.session.isEmpty()) continue;
        chat.title = obj["title"].toString();
        if (chat.title.isEmpty()) chat.title = chat.session.left(8);
        chat.status = "stopped";
        chat.kind = obj["runtime"].toString() == "shell"
                        ? "shell" : "chat";
        chat.runtime = obj["runtime"].toString();
        chat.cwd = obj["cwd"].toString();
        chat.project = projectNames.value(obj["project"].toString());
        chat.archived = true;
        archived.append(chat);
    }
    const bool archivedChanged = !overview_diff::archivedEqual(
        archivedByHost_.value(host), archived);
    archivedByHost_[host] = archived;
    const overview_diff::ChatsDiff diff =
        overview_diff::diffChats(chatsByHost_.value(host), chats);
    QVector<PendingNotification> pending;
    // Only added/changed sessions can produce a notification
    // transition (the tracker classifies status/unread
    // changes; an unchanged report is always None), so the
    // rest are not re-observed.
    for (const auto &chat : chats)
        if (diff.touches(chat.session))
            collectNotification(chat, pending);
    if (!diff.removed.isEmpty()) {
        std::set<std::string> present;
        for (const auto &chat : chats)
            present.insert(chat.session.toStdString());
        notifyTracker_.retainOnly(host.toStdString(), present);
    }
    chatsByHost_[host] = chats;
    presentNotifications(pending);
    // Update/prune/attach this host's panes (restored tabs
    // validate here; archived sessions lose their pane).
    // The diff lets sync skip panes whose session did not
    // change (attach retries and prune-guard expiry are
    // still checked every tick inside).
    syncPanesWithOverview(host, chats, diff);
    // Titlebar/picker rebuild only when something visible
    // changed; an identical tick leaves both untouched.
    if (diff.any() || missionsChanged || archivedChanged ||
        paletteChanged)
        refreshSessionUi();
    if (host == pendingOpenHost_) {
        for (const auto &chat : chats) {
            if (chat.session == pendingOpenSession_) {
                pendingOpenHost_.clear();
                pendingOpenSession_.clear();
                if (pendingOpenSplit_ &&
                    QDateTime::currentMSecsSinceEpoch() <
                        pendingOpenSplitExpiry_)
                    openInSplitTab(chat,
                                   pendingOpenSplitOrientation_,
                                   pendingOpenSplitTargetTabId_);
                else
                    openChat(chat);
                pendingOpenSplit_ = false;
                break;
            }
        }
    }
    if (perf_log::enabled()) {
        ++perfOverviewCount_;
        perfOverviewNs_ += perfTimer.nsecsElapsed();
        perf_log::write(QStringLiteral(
            "overview host=%1 chats=%2 ms=%3 panes=%4 "
            "memEstBytes=%5 diff=+%6/-%7/~%8%9")
            .arg(host).arg(chats.size())
            .arg(perfTimer.nsecsElapsed() / 1e6, 0, 'f', 3)
            .arg([this] {
                int n = 0;
                for (auto *t : tabPages_) n += int(t->panes.size());
                return n;
            }())
            .arg(totalPaneMemoryBytes())
            .arg(diff.added.size()).arg(diff.removed.size())
            .arg(diff.changed.size())
            .arg(diff.any() || missionsChanged || archivedChanged ||
                         paletteChanged
                     ? ""
                     : " skipped"));
    }
}

void MainWindow::refreshSessionUi() {
    refreshTitleTabs();
    if (picker_) refreshPicker();
    // Open palette must not show a stale snapshot: rebuild
    // items on overview/status ticks, throttled, keeping
    // the query and (by title) the selection.
    if (overlay_ && !overlayKind_.isEmpty() &&
        overlayRefreshTimer_.elapsed() > 1000) {
        overlayRefreshTimer_.restart();
        QString query = overlayEdit_ ? overlayEdit_->text()
                                     : QString();
        QString selectedTitle;
        if (overlayList_ && overlayModel_) {
            int row = overlayList_->currentIndex().row();
            if (row >= 0 && row < overlayModel_->rowCount())
                selectedTitle =
                    overlayModel_->item(row)->text();
        }
        overlayItems_ = buildOverlayItems(overlayKind_);
        refreshOverlay(query);
        if (!selectedTitle.isEmpty() && overlayModel_ &&
            overlayList_) {
            for (int r = 0; r < overlayModel_->rowCount(); ++r)
                if (overlayModel_->item(r)->text() ==
                    selectedTitle) {
                    overlayList_->setCurrentIndex(
                        overlayModel_->index(r, 0));
                    break;
                }
        }
    }
}

QString MainWindow::hostDisplayName(const QString &host) const {
    QString name = hostNames_.value(host);
    if (!name.isEmpty()) return name;
    if (host == "local") return QStringLiteral("本机");
    for (const auto &value : hosts_) {
        QJsonObject h = value.toObject();
        if (h["id"].toString() == host &&
            !h["name"].toString().isEmpty())
            return h["name"].toString();
    }
    return host.left(8);
}

void MainWindow::setTerminalImeSuspended(bool suspended) {
    ime_log::write(suspended
                       ? QStringLiteral("overlay open: suspend terminals")
                       : QStringLiteral("overlay close: resume terminals"));
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            pane->term->setImeSuspended(suspended);
    if (suspended)
        QGuiApplication::inputMethod()->reset();
}

QAction *MainWindow::addDeferredAction(QMenu &menu, const QIcon &icon,
                           const QString &text,
                           std::function<void()> fn) {
    return menu.addAction(icon, text, this,
                          [this, fn] { menuChosen_ = fn; });
}

QAction *MainWindow::addDeferredAction(QMenu &menu, const QString &text,
                           std::function<void()> fn) {
    return menu.addAction(text, this,
                          [this, fn] { menuChosen_ = fn; });
}

void MainWindow::execMenu(QMenu &menu, const QPoint &pos) {
    menuChosen_ = nullptr;
    menu.exec(pos);
    std::function<void()> fn = std::move(menuChosen_);
    menuChosen_ = nullptr;
    create_log::write(fn ? QStringLiteral("menu: chosen, running deferred")
                         : QStringLiteral("menu: dismissed"));
    if (fn)
        QTimer::singleShot(0, this, [fn] { fn(); });
}

int MainWindow::pickerHeight() {
    int rows = 0;
    if (pickerModel_)
        for (int r = 0; r < pickerModel_->rowCount(); ++r) {
            QString kind = pickerModel_->item(r)
                               ->data(kPickerKindRole)
                               .toString();
            rows += kind == "node" || kind == "group" ? 36
                    : kind == "ask" ? 44
                    : kind == "section" || kind == "subsection" ? 26
                                        : 34;
        }
    int edit = pickerEdit_ ? pickerEdit_->sizeHint().height() : 40;
    int footer =
        pickerFooter_ ? pickerFooter_->sizeHint().height() : 24;
    int maxH = qMax(200, height() - 70);
    return qMin(edit + rows + footer + 2, maxH);
}

bool MainWindow::ensureConnected(const QString &host) {
    if (hostStates_.value(host) == "connected") return true;
    if (host == "local") {
        showToast("本地 Runner 未运行，请打开官方 Runner 后重试");
        return false;
    }
    if (host == selfId_ || hostOnline_.value(host)) {
        pendingPinHost_ = host;
        sendCommand({{"cmd", "connect"}, {"host", host},
                     {"name", hostNames_.value(host)}});
        if (hostStates_.value(host) == "needsPin")
            promptPin(host, hostMessages_.value(host));
        else
            showToast("正在连接 " + hostNames_.value(host) + "，连接后重试");
    } else {
        showToast("节点离线");
    }
    return false;
}

void MainWindow::queuePendingCreate(const QString &host,
                                    const char *kind,
                                    int splitOrientation) {
    pending_create::Entry entry;
    entry.host = host.toStdString();
    entry.kind = kind;
    entry.split = splitOrientation >= 0;
    entry.orientation = splitOrientation;
    TabPage *tab = activeTab();
    entry.targetTabId = tab ? tab->id : 0;
    qint64 now = QDateTime::currentMSecsSinceEpoch();
    entry.expiryMs = now + 30000;
    pendingCreates_.push(std::move(entry), now);
}

void MainWindow::createAgent(const QString &host, const QString &runtime,
                 const QJsonObject &extra, int splitOrientation) {
    create_log::write(QStringLiteral(
        "createAgent host=%1 runtime=%2").arg(host, runtime));
    if (!ensureConnected(host)) {
        create_log::write(QStringLiteral(
            "createAgent aborted: not connected host=%1").arg(host));
        return;
    }
    QJsonObject cmd{{"cmd", "createChat"}, {"host", host},
                    {"runtime", runtime},
                    {"cols", newSessionCols()}, {"rows", newSessionRows()}};
    for (auto it = extra.begin(); it != extra.end(); ++it) cmd[it.key()] = it.value();
    create_log::write(QStringLiteral("send createChat host=%1").arg(host));
    queuePendingCreate(host, "startChat", splitOrientation);
    sendCommand(cmd);
}

void MainWindow::createCustomAgent(const QString &host,
                                   const CustomAgent &agent,
                                   int splitOrientation) {
    create_log::write(QStringLiteral(
        "createCustomAgent host=%1 name=%2").arg(host, agent.name));
    QJsonObject extra;
    if (!agent.workingDir.isEmpty()) extra["cwd"] = agent.workingDir;
    if (!agent.model.isEmpty()) extra["model"] = agent.model;
    createAgent(host, agent.runtime, extra, splitOrientation);
}

void MainWindow::createTerminal(const QString &host,
                                const QString &command,
                                int splitOrientation) {
    create_log::write(QStringLiteral(
        "createTerminal host=%1 command=%2")
                          .arg(host, command.isEmpty()
                                         ? QStringLiteral("(default)")
                                         : command));
    if (!ensureConnected(host)) {
        create_log::write(QStringLiteral(
            "createTerminal aborted: not connected host=%1")
                              .arg(host));
        return;
    }
    // StartShell cannot pick a shell; run command in the new
    // default shell once it opens (cmd/custom script path).
    pendingShellCommand_ = command;
    pendingShellSession_.clear();
    pendingShellHost_ = host;
    pendingShellExpiry_ = QDateTime::currentMSecsSinceEpoch() + 30000;
    create_log::write(QStringLiteral("send createShell host=%1").arg(host));
    queuePendingCreate(host, "startShell", splitOrientation);
    sendCommand({{"cmd", "createShell"}, {"host", host},
                 {"cols", newSessionCols()}, {"rows", newSessionRows()}});
}

void MainWindow::maybeSendPendingShellCommand(SessionPane *pane) {
    if (pendingShellCommand_.isEmpty() || !pane) return;
    if (pendingShellSession_.isEmpty() ||
        pendingShellSession_ != pane->session ||
        pendingShellHost_ != pane->host ||
        QDateTime::currentMSecsSinceEpoch() > pendingShellExpiry_) {
        if (QDateTime::currentMSecsSinceEpoch() > pendingShellExpiry_) {
            pendingShellCommand_.clear();
            pendingShellSession_.clear();
            pendingShellHost_.clear();
        }
        return;
    }
    QString command = pendingShellCommand_;
    pendingShellCommand_.clear();
    pendingShellSession_.clear();
    pendingShellHost_.clear();
    QString host = pane->host, session = pane->session;
    QTimer::singleShot(300, this, [host, session, command] {
        sendInput(host, session, (command + "\r").toUtf8());
    });
}

const ChatInfo *MainWindow::findChat(const QString &host, const QString &session) {
    return findInHostMap(chatsByHost_, host, [&](const ChatInfo &c) {
        return c.session == session;
    });
}

const ChatInfo *MainWindow::findArchived(const QString &host,
                             const QString &session) {
    return findInHostMap(archivedByHost_, host,
                         [&](const ChatInfo &c) {
                             return c.session == session;
                         });
}

const MissionInfo *MainWindow::findMission(const QString &host,
                               const QString &missionId) {
    return findInHostMap(missionsByHost_, host,
                         [&](const MissionInfo &m) {
                             return m.id == missionId;
                         });
}

const ChatInfo *MainWindow::missionOpenTarget(const QString &host,
                                  const QString &missionId,
                                  const QString &asker) {
    const MissionInfo *mission = findMission(host, missionId);
    if (!mission) return nullptr;
    const ChatInfo *lead = nullptr, *first = nullptr;
    for (const QString &sid : mission->memberSessions) {
        const ChatInfo *chat = findChat(host, sid);
        if (!chat) continue;
        if (!first) first = chat;
        if (!asker.isEmpty() && chat->handle == asker) return chat;
        if (chat->status == "needsYou" && asker.isEmpty())
            return chat;
        if (chat->lead && !lead) lead = chat;
    }
    return lead ? lead : first;
}

QVector<QJsonObject> MainWindow::orderedHosts(bool includeHidden) {
    QVector<QJsonObject> ordered;
    for (const auto &v : hosts_) {
        QJsonObject host = v.toObject();
        // The local runnerd node replaces the hub self node
        // and the same machine's hub path while local connect
        // is on: one machine, one group （本机直连）. The
        // account page keeps the rows for pairing management.
        if (!includeHidden && localEnabled_ &&
            hostIsLocalDuplicate(host))
            continue;
        ordered.append(host);
    }
    if (localEnabled_) {
        QJsonObject local;
        local["id"] = "local";
        local["name"] = QStringLiteral("本机");
        local["online"] = hostStates_.value("local") == "connected";
        ordered.prepend(local);
    }
    auto rank = [this](const QJsonObject &h) {
        return palette_logic::nodeRank(
                                       h["id"].toString() == "local",
                                       hostIsSelf(h),
                                       h["online"].toBool(),
                                       pairedIds_.contains(
                                           h["id"].toString()));
    };
    std::stable_sort(ordered.begin(), ordered.end(),
                     [&](const QJsonObject &a, const QJsonObject &b) {
                         return rank(a) < rank(b);
                     });
    return ordered;
}

bool MainWindow::hostIsSelf(const QJsonObject &host) const {
    if (host["self"].toBool()) return true;
    if (selfId_.isEmpty()) return false;
    // Hub host ids come in several shapes (numeric relay id,
    // fingerprint, relay aliases); our enrollment host_id may
    // match any of them, not only "id".
    if (host["id"].toString() == selfId_ ||
        host["fingerprint"].toString() == selfId_)
        return true;
    for (const QJsonValue &alias :
         host["relayHostAliases"].toArray())
        if (alias.toString() == selfId_) return true;
    return false;
}

bool MainWindow::hostIsLocalDuplicate(
        const QJsonObject &host) const {
    if (hostIsSelf(host)) return true;
    const QString id = host["id"].toString();
    if (id.isEmpty() || id == "local") return false;
    const QVector<ChatInfo> localChats =
        chatsByHost_.value("local");
    if (localChats.isEmpty()) return false;
    QSet<QString> localSessions;
    for (const ChatInfo &chat : localChats)
        if (!chat.session.isEmpty())
            localSessions.insert(chat.session);
    for (const ChatInfo &chat : chatsByHost_.value(id))
        if (localSessions.contains(chat.session)) return true;
    return false;
}

QVector<ChatInfo> MainWindow::sessionsOf(const QString &host) {
    QVector<ChatInfo> chats = chatsByHost_.value(host);
    std::stable_sort(chats.begin(), chats.end(),
                     [](const ChatInfo &a, const ChatInfo &b) {
        int ra = session_sort_logic::statusRank(
            a.status.toStdString(), a.unread);
        int rb = session_sort_logic::statusRank(
            b.status.toStdString(), b.unread);
        if (ra != rb) return ra < rb;
        if (a.isShell() != b.isShell()) return !a.isShell();
        int byTitle = QString::compare(a.title, b.title,
                                       Qt::CaseInsensitive);
        if (byTitle != 0) return byTitle < 0;
        return a.session < b.session;
    });
    return chats;
}

QString MainWindow::statusLabel(const QString &status, bool unread) {
    QString label = status == "working" ? "工作中"
                    : status == "starting" ? "启动中"
                    : status == "needsYou" ? "需要决定"
                    : status == "error" ? "出错"
                    : status == "stopped" ? "已停止"
                                          : "空闲";
    return unread ? label + " · 未读" : label;
}

MainWindow::Shortcut MainWindow::classifyShortcut(QKeyEvent *key) const {
    Qt::KeyboardModifiers mods = key->modifiers();
    // Alt+1..9 jumps tabs and Alt+F closes the tab (boss
    // ruling, so Ctrl+W returns to the VT for delete-word;
    // Alt+F is readline forward-word, reserved knowingly).
    // Alt alone only: Ctrl+Alt is AltGr on Windows and must
    // reach the terminal/IME untouched, Alt+Shift+digit
    // types symbols, and every other Alt combo (Alt+Enter
    // follow-up in pi, other Alt+letter) still passes
    // through. Only Alt+digit and Alt+F are reserved.
    if ((mods & Qt::AltModifier) &&
        !(mods & (Qt::ControlModifier | Qt::MetaModifier |
                  Qt::ShiftModifier))) {
        if (key->key() >= Qt::Key_1 && key->key() <= Qt::Key_9)
            return Shortcut(ShortcutJumpTab +
                            (key->key() - Qt::Key_1) + 1);
        if (key->key() == Qt::Key_F) return ShortcutCloseTab;
    }
    if (!(mods & Qt::ControlModifier)) return ShortcutNone;
    // AltGr arrives as Ctrl+Alt on Windows: never steal it.
    if (mods & (Qt::AltModifier | Qt::MetaModifier))
        return ShortcutNone;
    bool shift = mods & Qt::ShiftModifier;
    switch (key->key()) {
    case Qt::Key_P: return shift ? ShortcutPalette : ShortcutNone;
    case Qt::Key_H: return shift ? ShortcutHost : ShortcutNone;
    case Qt::Key_K: return shift ? ShortcutSession : ShortcutNone;
    // Ctrl+N: new-session panel (boss 2026-12-26). Steals
    // terminal Ctrl+N knowingly; inside palette/picker it
    // still moves selection (their key handlers run first).
    case Qt::Key_N: return shift ? ShortcutNone : ShortcutNewSession;
    case Qt::Key_Comma: return shift ? ShortcutNone : ShortcutSettings;
    case Qt::Key_Tab: return shift ? ShortcutPrevTab : ShortcutNextTab;
    case Qt::Key_Backtab: return ShortcutPrevTab;
    case Qt::Key_W: return shift ? ShortcutClosePane : ShortcutNone;
    case Qt::Key_Backslash:
        return shift ? ShortcutSplitRight : ShortcutNone;
    case Qt::Key_Minus: return shift ? ShortcutSplitDown : ShortcutNone;
    case Qt::Key_BracketLeft:
        return shift ? ShortcutPrevPane : ShortcutNone;
    case Qt::Key_BracketRight:
        return shift ? ShortcutNextPane : ShortcutNone;
    case Qt::Key_F: return shift ? ShortcutFind : ShortcutNone;
    default:
        if (!shift && key->key() >= Qt::Key_1 &&
            key->key() <= Qt::Key_9)
            return Shortcut(ShortcutJumpTab +
                            (key->key() - Qt::Key_1) + 1);
        return ShortcutNone;
    }
}

bool MainWindow::focusInEditableText() {
    QWidget *focus = QApplication::focusWidget();
    if (auto *edit = qobject_cast<QLineEdit *>(focus))
        return !edit->isReadOnly();
    if (auto *edit = qobject_cast<QPlainTextEdit *>(focus))
        return !edit->isReadOnly();
    if (auto *edit = qobject_cast<QTextEdit *>(focus))
        return !edit->isReadOnly();
    return false;
}

void MainWindow::loadCustomShortcuts() {
    customShortcuts_.clear();
    QSettings settings;
    for (const auto &action : shortcut_logic::actions()) {
        QString seq = settings.value(
            QString("shortcuts/") + action.id,
            QString::fromLatin1(action.defaultSeq)).toString();
        // Re-validate on load: a hand-edited or stale binding
        // that now conflicts falls back to unbound rather
        // than stealing a reserved key.
        std::vector<std::pair<std::string, std::string>> custom;
        for (auto it = customShortcuts_.begin();
             it != customShortcuts_.end(); ++it)
            custom.push_back({it.key().toStdString(),
                              it.value().toStdString()});
        if (!shortcut_logic::validate(seq.toStdString()).empty() ||
            !shortcut_logic::conflict(action.id,
                                      seq.toStdString(),
                                      custom).empty())
            seq.clear();
        customShortcuts_[action.id] = seq;
    }
}

bool MainWindow::handleCustomShortcut(QKeyEvent *key) {
    if (key->key() == Qt::Key_Control ||
        key->key() == Qt::Key_Alt ||
        key->key() == Qt::Key_Shift ||
        key->key() == Qt::Key_Meta)
        return false;
    QKeySequence pressed(
        int(key->modifiers() &
            (Qt::ControlModifier | Qt::AltModifier |
             Qt::ShiftModifier | Qt::MetaModifier)) |
        key->key());
    QString id;
    for (auto it = customShortcuts_.begin();
         it != customShortcuts_.end(); ++it) {
        if (!it.value().isEmpty() &&
            QKeySequence(it.value()) == pressed) {
            id = it.key();
            break;
        }
    }
    if (id.isEmpty()) return false;
    if (overlay_ || picker_ ||
        QApplication::activeModalWidget() || !isVisible() ||
        focusInEditableText())
        return false;
    if (key->type() == QEvent::KeyRelease) return true;
    if (key->isAutoRepeat()) return true;
    // Create on the focused pane's host (current node
    // context), else 本机.
    SessionPane *pane = focusedPane();
    QString host = pane ? pane->host : QStringLiteral("local");
    if (id == "newCmdTerminal")
        createTerminal(host, "cmd");
    else if (id == "newShellTerminal")
        createTerminal(host, "");
    else if (id == "newAgent")
        createAgent(host, "pi", {});
    return true;
}

bool MainWindow::handleShortcut(QKeyEvent *key) {
    if (handleCustomShortcut(key)) return true;
    Shortcut shortcut = classifyShortcut(key);
    if (shortcut == ShortcutNone) return false;
    if (shortcut == ShortcutPalette || shortcut == ShortcutHost ||
        shortcut == ShortcutSession ||
        shortcut == ShortcutNewSession) {
        if (QApplication::activeModalWidget()) return false;
        if (!overlay_ && !picker_ && !isVisible()) return false;
        if (key->type() == QEvent::KeyRelease ||
            key->isAutoRepeat())
            return true;
        if (shortcut == ShortcutSession) {
            // Ctrl+Shift+K: grouped session panel （已打开 /
            // 本机 / 节点…), same surface as the old + picker.
            if (overlay_) closeOverlay(false);
            showPicker();
        } else if (shortcut == ShortcutNewSession) {
            if (overlay_) closeOverlay(false);
            showNewPicker();
        } else
            toggleOverlay(shortcut == ShortcutPalette ? "palette"
                                                      : "host");
        return true;
    }
    if (overlay_ || picker_) return false; // keys belong to inputs
    if (QApplication::activeModalWidget() || !isVisible())
        return false;
    bool global = shortcut == ShortcutSettings;
    if (!global && focusInEditableText()) return false;
    // Reserved keys never reach the terminal, press or release
    // (the release would otherwise hit the Kitty encoder).
    if (key->type() == QEvent::KeyRelease) return true;
    switch (shortcut) {
    case ShortcutSettings:
        if (!key->isAutoRepeat()) openSettings();
        break;
    case ShortcutNextTab: cycleTab(1); break;
    case ShortcutPrevTab: cycleTab(-1); break;
    case ShortcutCloseTab:
        if (!key->isAutoRepeat() && tabs_->currentIndex() >= 0)
            closeTab(tabs_->currentIndex());
        break;
    case ShortcutClosePane:
        if (SessionPane *pane = focusedPane()) closePane(pane);
        break;
    case ShortcutSplitRight:
        splitCurrentWithChooser(Qt::Horizontal);
        break;
    case ShortcutSplitDown:
        splitCurrentWithChooser(Qt::Vertical);
        break;
    case ShortcutPrevPane: cyclePane(-1); break;
    case ShortcutNextPane: cyclePane(1); break;
    case ShortcutFind:
        if (SessionPane *pane = focusedPane()) {
            pane->term->setFocus();
            pane->term->openFind();
        }
        break;
    default: { // Alt/Ctrl+1..9: jump by tab index
        int digit = int(shortcut) - ShortcutJumpTab;
        int index = palette_logic::jumpTabIndex(
            digit, int(tabPages_.size()));
        if (index >= 0)
            tabs_->setCurrentIndex(index);
        else
            showToast(QString("无第 %1 个标签").arg(digit));
        break;
    }
    }
    return true;
}

int MainWindow::overlayHeight() {
    int maxRows = qBound(1, (height() - 140) / 44, 8);
    int rows = overlayModel_
                   ? qMin(overlayModel_->rowCount(), maxRows)
                   : 0;
    int edit = overlayEdit_ ? overlayEdit_->sizeHint().height() : 40;
    int footer = overlayFooter_
                     ? overlayFooter_->sizeHint().height()
                     : 24;
    return edit + rows * 44 + footer + 2;
}

void MainWindow::selectNode(const QString &host) {
    QString name = hostNames_.value(host);
    if (host == selfId_) {
        showToast("本机不作为主机，无会话列表");
        return;
    }
    if (!hostOnline_.value(host)) {
        showToast(host == "local"
                      ? "本地 Runner 未运行，请打开官方 Runner"
                      : "节点离线：" + name);
        return;
    }
    if (hostStates_.value(host) != "connected") {
        ensureConnected(host); // connect / PIN pairing flow
        return;
    }
    QVector<ChatInfo> sessions = sessionsOf(host);
    if (sessions.isEmpty()) {
        showToast(name + " 暂无会话，可在 + 选择器节点行新建");
        return;
    }
    SessionPane *pane = nullptr;
    if (currentHost_ == host)
        pane = paneFor(host, currentSession_);
    if (!pane)
        for (auto *tab : tabPages_) {
            for (auto *p : tab->panes)
                if (p->host == host) { pane = p; break; }
            if (pane) break;
        }
    if (pane) {
        focusPane(pane, true);
        return;
    }
    std::vector<palette_logic::SessionState> states;
    for (const auto &chat : sessions)
        states.push_back({chat.status.toStdString(), chat.unread});
    int pick = palette_logic::pickSessionIndex(states);
    if (pick < 0) pick = 0;
    openChat(sessions[pick]);
}

SessionPane *MainWindow::paneFor(const QString &host, const QString &session) {
    if (host.isEmpty() || session.isEmpty()) return nullptr;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            if (pane->host == host && pane->session == session)
                return pane;
    return nullptr;
}

SessionPane *MainWindow::paneForTerminal(QObject *obj) {
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            if (pane->term == obj) return pane;
    return nullptr;
}

int MainWindow::tabIndexOfPane(SessionPane *pane) {
    for (int i = 0; i < tabPages_.size(); ++i)
        if (tabPages_[i]->panes.contains(pane)) return i;
    return -1;
}

SessionPane *MainWindow::focusedPane() {
    TabPage *tab = activeTab();
    if (!tab || tab->panes.isEmpty()) return nullptr;
    return tab->panes.value(qBound(0, tab->focused,
                                   int(tab->panes.size()) - 1));
}

bool MainWindow::isPaneViewed(SessionPane *pane) {
    return unread_logic::viewed(
               pane && tabs_ &&
                   tabIndexOfPane(pane) == tabs_->currentIndex(),
               isVisible(), isActiveWindow(), isMinimized()) &&
           !QApplication::activeModalWidget();
}

void MainWindow::markPaneViewed(SessionPane *pane, bool force) {
    if (!pane || !isPaneViewed(pane)) return;
    if (!force &&
        !unread_logic::shouldMarkViewed(pane->unread, true))
        return;
    sendCommand({{"cmd", "markViewed"}, {"host", pane->host},
                 {"session", pane->session}});
    pane->unread = false;
    for (auto &chat : chatsByHost_[pane->host])
        if (chat.session == pane->session) chat.unread = false;
    refreshTab(tabIndexOfPane(pane));
}

int MainWindow::newSessionCols() {
    SessionPane *pane = focusedPane();
    return pane ? pane->term->cols() : 80;
}

int MainWindow::newSessionRows() {
    SessionPane *pane = focusedPane();
    return pane ? pane->term->rows() : 24;
}

SessionPane *MainWindow::makePane(const QString &host, const QString &session,
                      const QString &title) {
    auto *pane = new SessionPane(host, session, title, this);
    pane->agentTitle = title;
    pane->title = displayTitle(host, session, title);
    pane->term->setPalette(effectivePalette(host));
    pane->term->setTerminalFont(termFont_);
    pane->term->applySettings(termSettings_);
    // Pane FocusIn tracking: application event filter.
    connect(pane->closeButton, &QToolButton::clicked, this,
            [this, pane] { closePane(pane); });
    connect(pane->takeControlButton, &QPushButton::clicked, this,
            [this, pane] {
                sendCommand({{"cmd", "takeControl"},
                             {"host", pane->host},
                             {"session", pane->session},
                             {"cols", pane->term->desiredCols()},
                             {"rows", pane->term->desiredRows()}});
                pane->term->setFocus();
            });
    // Read host/session from the pane at send time: restart
    // retargets pane->session in place, and a cached copy
    // kept sending keystrokes to the dead session (audit
    // v0.23.28). QPointer guards pane teardown.
    QPointer<SessionPane> guard(pane);
    connect(pane->term, &TerminalWidget::inputBytes, this,
            [guard](const QByteArray &data) {
                if (data.isEmpty() || !guard) return;
                QByteArray hostUtf8 = guard->host.toUtf8();
                QByteArray sessionUtf8 = guard->session.toUtf8();
                rq_input(hostUtf8.constData(),
                         sessionUtf8.constData(),
                         reinterpret_cast<const unsigned char *>(
                             data.constData()),
                         size_t(data.size()));
            });
    connect(pane->term, &TerminalWidget::gridSizeChanged, this,
            [this, pane](int cols, int rows) {
                // Hidden tabs report stale/tiny grids; the
                // viewport is re-sent when the tab activates.
                if (!pane->attached ||
                    tabIndexOfPane(pane) != tabs_->currentIndex())
                    return;
                sendCommand({{"cmd", "resize"}, {"host", pane->host},
                             {"session", pane->session},
                             {"cols", cols}, {"rows", rows}});
            });
    return pane;
}

void MainWindow::resendViewport(SessionPane *pane) {
    if (tabIndexOfPane(pane) != tabs_->currentIndex()) return;
    pane->term->syncGrid();
    sendCommand({{"cmd", "resize"}, {"host", pane->host},
                 {"session", pane->session},
                 {"cols", pane->term->cols()},
                 {"rows", pane->term->rows()}});
}

void MainWindow::rebalanceScrollback() {
    int current = 0, background = 0;
    for (int i = 0; i < tabPages_.size(); ++i)
        for (auto *pane : tabPages_[i]->panes)
            if (i == tabs_->currentIndex() &&
                pane->status != "stopped")
                ++current;
            else
                ++background;
    const auto plan = scrollback_budget::plan(
        termSettings_.scrollbackLines, current, background);
    for (int i = 0; i < tabPages_.size(); ++i)
        for (auto *pane : tabPages_[i]->panes)
            pane->term->setScrollbackBudget(
                i == tabs_->currentIndex() &&
                        pane->status != "stopped"
                    ? plan.currentLines
                    : plan.backgroundLines);
}

QString MainWindow::lazyPlaceholderNote() {
    return QStringLiteral("未加载（切换到此标签时加载）");
}

QString MainWindow::stoppedPlaceholderNote() {
    return QStringLiteral("会话已停止，右键标签可恢复。");
}

void MainWindow::showPanePlaceholder(SessionPane *pane) {
    switch (lazy_attach::placeholderFor(
                paneInCurrentTab(pane),
                pane->status.toStdString(),
                pane->hadSnapshot)) {
    case lazy_attach::Placeholder::Stopped:
        pane->showPlaceholder(stoppedPlaceholderNote());
        break;
    case lazy_attach::Placeholder::Lazy:
        pane->showPlaceholder(lazyPlaceholderNote());
        break;
    case lazy_attach::Placeholder::None:
        break;
    }
}

qint64 MainWindow::totalPaneMemoryBytes() {
    qint64 total = 0;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            total += pane->term->estimatedMemoryBytes();
    return total;
}

void MainWindow::attachVisiblePanes() {
    TabPage *tab = activeTab();
    if (!tab) return;
    const qint64 now = QDateTime::currentMSecsSinceEpoch();
    for (auto *pane : tab->panes) {
        if (pane->status == "stopped") {
            showPanePlaceholder(pane);
        } else if (lazy_attach::shouldAttachOnFocus(
                       pane->attached, pane->snapshotSeen,
                       now - pane->attachSentAt)) {
            attachPane(pane);
        }
    }
}

void MainWindow::detachBackgroundPanes() {
    for (int i = 0; i < tabPages_.size(); ++i) {
        if (i == tabs_->currentIndex()) continue;
        for (auto *pane : tabPages_[i]->panes) {
            if (lazy_attach::shouldDetach(false, pane->attached))
                detachPane(pane);
            showPanePlaceholder(pane);
        }
    }
}

bool MainWindow::attachPane(SessionPane *pane) {
    if (!pane) return false;
    create_log::write(QStringLiteral(
        "attachPane host=%1 session=%2")
                          .arg(pane->host, pane->session.left(8)));
    const ChatInfo *chat = findChat(pane->host, pane->session);
    if (chat) {
        // Discriminator for the v0.23.12 dangling-findChat
        // crash: sane lengths here mean the pointer is live.
        create_log::write(QStringLiteral(
            "attachPane chat titleLen=%1 cwdLen=%2 kind=%3")
                              .arg(chat->title.size())
                              .arg(chat->cwd.size())
                              .arg(chat->kind));
        pane->status = chat->status;
        pane->unread = unread_logic::merge(pane->unread,
                                           chat->unread,
                                           isPaneViewed(pane));
        pane->isShell = chat->isShell();
        pane->term->setSuppressBold(pane->isShell);
        pane->agentTitle = chat->title;
        pane->title = displayTitle(pane->host, pane->session,
                                   chat->title);
        pane->term->setPathContext(pane->host == "local", chat->cwd,
                                   chat->title, chat->runtime,
                                   chat->isShell());
    }
    if (!lazy_attach::shouldAttach(paneInCurrentTab(pane),
                                   pane->status.toStdString())) {
        // Attached-but-backgrounded (should not happen --
        // activation detaches first): close properly rather
        // than just dropping the flag.
        if (pane->attached && !paneInCurrentTab(pane))
            detachPane(pane);
        pane->attached = false;
        showPanePlaceholder(pane);
        return false;
    }
    // Full scrollback allowance back before the snapshot
    // arrives (a stopped placeholder was on the reduced
    // pool; activation already rebalanced the common case).
    rebalanceScrollback();
    // Grid must match the laid-out widget before attach:
    // a snapshot made for the 80x24 default, then resized,
    // leaves pwsh prompts/cursor split across grids.
    pane->term->syncGrid();
    // Even if the host channel is not up yet, the hostState
    // "connected" handler re-attaches; send now for the common
    // already-connected case.
    sendCommand({{"cmd", "openSession"}, {"host", pane->host},
                 {"session", pane->session},
                 {"cols", pane->term->cols()},
                 {"rows", pane->term->rows()},
                 {"history", termSettings_.scrollbackLines}});
    pane->attached = true;
    pane->snapshotSeen = false;
    pane->attachSentAt = QDateTime::currentMSecsSinceEpoch();
    // A fresh pane has no content until the snapshot lands;
    // show that state instead of a blank pane with only a
    // blinking cursor (local-open report). A pane that has
    // loaded before keeps its last frame on re-attach (tab
    // switch) -- no loading flash.
    if (lazy_attach::shouldShowLoadingPlaceholder(
            pane->hadSnapshot))
        pane->showPlaceholder(
            pane->host == "local"
                ? "正在加载本机会话…"
                : "正在加载会话…");
    if (perf_log::enabled()) {
        ++perfAttachCount_;
        perf_log::write(QStringLiteral(
            "attach host=%1 session=%2 cols=%3 rows=%4")
            .arg(pane->host, pane->session.left(8))
            .arg(pane->term->cols()).arg(pane->term->rows()));
    }
    return true;
}

void MainWindow::detachPane(SessionPane *pane) {
    if (!pane || !pane->attached) return; // lazy: nothing to close
    pane->attached = false;
    pane->snapshotSeen = false;
    sendCommand({{"cmd", "closeSession"}, {"host", pane->host},
                 {"session", pane->session}});
    if (perf_log::enabled()) {
        ++perfDetachCount_;
        perf_log::write(QStringLiteral(
            "detach host=%1 session=%2")
            .arg(pane->host, pane->session.left(8)));
    }
}

void MainWindow::applyPerfEnabled() {
    if (perf_log::enabled()) {
        if (!perfTimer_) {
            perfTimer_ = new QTimer(this);
            connect(perfTimer_, &QTimer::timeout, this,
                    [this] { writePerfSummary(); });
        }
        perfTimer_->start(5000);
        perf_log::write(QStringLiteral(
            "perf enabled path=%1").arg(perf_log::logPath()));
    } else if (perfTimer_) {
        perfTimer_->stop();
    }
}

void MainWindow::writePerfSummary() {
    if (!perf_log::enabled()) return;
    int panes = 0, attached = 0, placeholders = 0;
    qint64 memTotal = 0, memAttached = 0, memBackground = 0;
    TerminalWidget::PerfStats delta;
    QStringList paneLines;
    QSet<QString> liveKeys;
    for (int i = 0; i < tabPages_.size(); ++i) {
        for (auto *pane : tabPages_[i]->panes) {
            ++panes;
            const bool isAttached = pane->attached;
            if (isAttached) ++attached;
            if (pane->placeholderShown) ++placeholders;
            const qint64 mem =
                pane->term->estimatedMemoryBytes();
            memTotal += mem;
            if (i == tabs_->currentIndex()) memAttached += mem;
            else memBackground += mem;
            const QString key = pane->host + "|" + pane->session;
            liveKeys.insert(key);
            const auto cur = pane->term->perfStats();
            const auto last = perfLastByPane_.value(key);
            perfLastByPane_[key] = cur;
            delta.feedCalls += cur.feedCalls - last.feedCalls;
            delta.feedBytes += cur.feedBytes - last.feedBytes;
            delta.feedNs += cur.feedNs - last.feedNs;
            delta.paintCalls += cur.paintCalls - last.paintCalls;
            delta.paintNs += cur.paintNs - last.paintNs;
            delta.updateRequests +=
                cur.updateRequests - last.updateRequests;
            paneLines.append(QStringLiteral(
                "pane host=%1 session=%2 tab=%3 current=%4 "
                "attached=%5 placeholder=%6 status=%7 "
                "grid=%8x%9 scrollRows=%10 scrollCap=%17 "
                "memEstBytes=%11 "
                "feedCalls=%12 feedBytes=%13 feedMs=%14 "
                "paintCalls=%15 paintMs=%16")
                .arg(pane->host, pane->session.left(8))
                .arg(i).arg(i == tabs_->currentIndex() ? 1 : 0)
                .arg(isAttached ? 1 : 0)
                .arg(pane->placeholderShown ? 1 : 0)
                .arg(pane->status)
                .arg(pane->term->cols()).arg(pane->term->rows())
                .arg(pane->term->scrollbackRows()).arg(mem)
                .arg(cur.feedCalls - last.feedCalls)
                .arg(cur.feedBytes - last.feedBytes)
                .arg((cur.feedNs - last.feedNs) / 1e6, 0, 'f', 3)
                .arg(cur.paintCalls - last.paintCalls)
                .arg((cur.paintNs - last.paintNs) / 1e6, 0, 'f', 3)
                .arg(pane->term->effectiveScrollbackLines()));
        }
    }
    for (auto it = perfLastByPane_.begin();
         it != perfLastByPane_.end();) {
        if (!liveKeys.contains(it.key()))
            it = perfLastByPane_.erase(it);
        else
            ++it;
    }
    perf_log::write(QStringLiteral(
        "summary tabs=%1 panes=%2 attached=%3 placeholders=%4 "
        "memEstBytes=%5 memCurrentBytes=%6 memBackgroundBytes=%7 "
        "feedCalls=%8 feedBytes=%9 feedMs=%10 paintCalls=%11 "
        "paintMs=%12 updateRequests=%13 overviewCount=%14 "
        "overviewMs=%15 attachCount=%16 detachCount=%17 "
        "snapshotCount=%18 glyphEntries=%19 glyphEstBytes=%20 "
        "glyphHits=%21 glyphMisses=%22")
        .arg(tabPages_.size()).arg(panes).arg(attached)
        .arg(placeholders).arg(memTotal).arg(memAttached)
        .arg(memBackground)
        .arg(delta.feedCalls).arg(delta.feedBytes)
        .arg(delta.feedNs / 1e6, 0, 'f', 3)
        .arg(delta.paintCalls)
        .arg(delta.paintNs / 1e6, 0, 'f', 3)
        .arg(delta.updateRequests)
        .arg(perfOverviewCount_ - perfLastOverviewCount_)
        .arg((perfOverviewNs_ - perfLastOverviewNs_) / 1e6,
             0, 'f', 3)
        .arg(perfAttachCount_ - perfLastAttachCount_)
        .arg(perfDetachCount_ - perfLastDetachCount_)
        .arg(perfSnapshotCount_ - perfLastSnapshotCount_)
        .arg(glyphcache::shared().stats().entries)
        .arg(glyphcache::shared().stats().estBytes)
        .arg(glyphcache::shared().stats().hits)
        .arg(glyphcache::shared().stats().misses));
    for (const QString &line : paneLines) perf_log::write(line);
    perfLastOverviewCount_ = perfOverviewCount_;
    perfLastOverviewNs_ = perfOverviewNs_;
    perfLastAttachCount_ = perfAttachCount_;
    perfLastDetachCount_ = perfDetachCount_;
    perfLastSnapshotCount_ = perfSnapshotCount_;
}

QString MainWindow::prefKey(const QString &host,
                       const QString &session) {
    return host + "|" + session;
}

QString MainWindow::displayTitle(const QString &host, const QString &session,
                     const QString &agentTitle) const {
    return QString::fromUtf8(
        session_title_logic::resolveTitle(
            manualTitle(host, session).toStdString(),
            agentTitle.toStdString(),
            session.left(8).toStdString())
            .c_str());
}

void MainWindow::focusPane(SessionPane *pane, bool grabFocus) {
    ++tabSwitchGen_; // cancel any pending deferred switch
    int index = tabIndexOfPane(pane);
    if (index < 0) return;
    create_log::write(QStringLiteral(
        "focusPane tab=%1 host=%2 session=%3")
                          .arg(index)
                          .arg(pane->host, pane->session.left(8)));
    TabPage *tab = tabPages_[index];
    tab->focused = int(tab->panes.indexOf(pane));
    const int fromIndex = tabs_->currentIndex();
    if (fromIndex != index) {
        switchingTabs_ = true;
        tabs_->setCurrentIndex(index);
        switchingTabs_ = false;
    }
    centerStack_->setCurrentWidget(tabs_);
    currentHost_ = pane->host;
    currentSession_ = pane->session;
    const QString recentKey = pane->host + "|" + pane->session;
    recentSessions_.removeAll(recentKey);
    recentSessions_.prepend(recentKey);
    // Scrollback roles first: the newly current tab is back
    // at the full user setting before attach/snapshot, the
    // rest drop to the background pool.
    rebalanceScrollback();
    // Startup restore (layoutRestored_ still false): panes
    // are placeholders already and the core is not up yet;
    // the first overview/connect attaches the active tab.
    if (layoutRestored_) {
        detachBackgroundPanes();
        attachVisiblePanes();
        if (perf_log::enabled() && fromIndex != index)
            perf_log::write(QStringLiteral(
                "tab-switch from=%1 to=%2 panes=%3 "
                "memEstBytes=%4")
                .arg(fromIndex).arg(index)
                .arg(tab->panes.size())
                .arg(totalPaneMemoryBytes()));
    }
    refreshTab(index);
    // Visible panes may have resized while hidden: re-send
    // their viewports once layout settles.
    QPointer<SessionPane> focusGuard(pane);
    QTimer::singleShot(0, this, [this, index, focusGuard] {
        if (!focusGuard || index != tabs_->currentIndex() ||
            index < 0 || index >= tabPages_.size() ||
            tabIndexOfPane(focusGuard) != index)
            return;
        for (auto *p : tabPages_[index]->panes)
            if (p->attached)
                sendCommand({{"cmd", "resize"}, {"host", p->host},
                             {"session", p->session},
                             {"cols", p->term->cols()},
                             {"rows", p->term->rows()}});
    });
    if (grabFocus) pane->term->setFocus();
    markActiveTabViewed();
    saveLayout();
}

void MainWindow::openChat(const ChatInfo &chat) {
    create_log::write(QStringLiteral(
        "openChat host=%1 session=%2 status=%3")
                          .arg(chat.host, chat.session.left(8),
                               chat.status));
    if (SessionPane *pane = paneFor(chat.host, chat.session)) {
        pane->attachErrorRetries = 0; // manual reopen: fresh budget
        pane->attachRetryAfterMs = 0;
        pane->agentTitle = chat.title;
        pane->title =
            displayTitle(chat.host, chat.session, chat.title);
        pane->status = chat.status;
        // Activation attaches (lazy placeholder -> snapshot);
        // attaching before focusing would be refused as a
        // background pane.
        focusPane(pane, true);
        if (chat.status == "stopped")
            showToast("会话已停止，右键标签可恢复");
        return;
    }
    if (int(tabPages_.size()) >= tabs_logic::kMaxTabs) {
        showToast(QString("标签已达上限 %1，先关闭一些标签")
                      .arg(tabs_logic::kMaxTabs));
        return;
    }
    SessionPane *pane = makePane(chat.host, chat.session, chat.title);
    pane->status = chat.status;
    pane->unread = chat.unread;
    pane->isShell = chat.isShell();
    pane->term->setSuppressBold(pane->isShell);
    pane->term->setPathContext(pane->host == "local", chat.cwd,
                               chat.title, chat.runtime,
                               chat.isShell());
    addTab(pane);
    focusPane(pane, true); // attaches, or stopped placeholder
    if (chat.status == "stopped")
        showToast("会话已停止，右键标签可恢复");
}

void MainWindow::openInSplit(const ChatInfo &chat, Qt::Orientation orientation) {
    TabPage *tab = activeTab();
    if (!tab) { openChat(chat); return; }
    if (SessionPane *pane = paneFor(chat.host, chat.session)) {
        if (tabIndexOfPane(pane) == tabs_->currentIndex()) {
            focusPane(pane, true);
            return;
        }
        // Move the pane out of its old tab into this split.
        removePaneFromTab(pane, false);
        insertPaneIntoSplit(tab, pane, orientation);
        focusPane(pane, true);
        return;
    }
    SessionPane *pane = makePane(chat.host, chat.session, chat.title);
    pane->status = chat.status;
    pane->unread = chat.unread;
    pane->isShell = chat.isShell();
    pane->term->setSuppressBold(pane->isShell);
    pane->term->setPathContext(pane->host == "local", chat.cwd,
                               chat.title, chat.runtime,
                               chat.isShell());
    insertPaneIntoSplit(tab, pane, orientation);
    focusPane(pane, true); // visible split pane attaches
}

void MainWindow::openInSplitTab(const ChatInfo &chat,
                                Qt::Orientation orientation,
                                int targetTabId) {
    for (int i = 0; i < tabPages_.size(); ++i) {
        if (tabPages_[i]->id != targetTabId) continue;
        tabs_->setCurrentIndex(i);
        openInSplit(chat, orientation);
        return;
    }
    // Target tab closed while creating: ordinary new tab.
    openChat(chat);
}

void MainWindow::insertPaneIntoSplit(TabPage *tab, SessionPane *pane,
                         Qt::Orientation orientation) {
    if (tab->panes.size() >= 2) {
        SessionPane *victim = tab->panes[1 - tab->focused];
        detachPane(victim);
        tab->panes.removeOne(victim);
        victim->deleteLater();
        showToast("已替换未聚焦分屏（原会话仍在运行，可从 + 选择器重开）");
    }
    tab->orientation = orientation;
    if (sessionPinned(pane->host, pane->session) &&
        !tab->pinned) {
        tab->pinned = true;
        for (auto *p : tab->panes)
            updatePref(p->host, p->session,
                       [](QJsonObject &pref) {
                           pref["pinned"] = true;
                       });
        enforcePinOrder();
    }
    tab->panes.append(pane);
    tab->focused = int(tab->panes.size()) - 1;
    rebuildTabPage(tab);
}

void MainWindow::closePane(SessionPane *pane) {
    if (!pane) return;
    detachPane(pane); // detach only; session keeps running
    removePaneFromTab(pane, true);
}

void MainWindow::splitCurrentWithChooser(Qt::Orientation orientation) {
    if (!activeTab()) {
        showToast("先打开一个会话，再分屏");
        return;
    }
    // Same picker as titlebar + (boss 2026-12-25): existing
    // chats move into the split, node-row + creates a new
    // chat/terminal and splits it in.
    showPicker(true, orientation);
}

void MainWindow::syncPanesWithOverview(
        const QString &host, const QVector<ChatInfo> &chats,
        const overview_diff::ChatsDiff &diff) {
    QVector<SessionPane *> mine;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            if (pane->host == host) mine.append(pane);
    // Tabs whose panes were actually touched (header/style
    // refresh at the end); a prune shifts indices, so it
    // falls back to refreshing every tab.
    QVector<SessionPane *> touched;
    bool pruned = false;
    const qint64 now = QDateTime::currentMSecsSinceEpoch();
    for (auto *pane : mine) {
        const ChatInfo *chat = nullptr;
        for (const auto &c : chats)
            if (c.session == pane->session) { chat = &c; break; }
        if (!chat) {
            // Restart retarget: a stale overview may not know
            // the new session id yet; keep the pane briefly.
            qint64 guard = pruneGuard_.value(
                host + "|" + pane->session, 0);
            if (guard > QDateTime::currentMSecsSinceEpoch())
                continue;
            pruneGuard_.remove(host + "|" + pane->session);
            closePane(pane);
            pruned = true;
            continue;
        }
        // Incremental skip (v0.20.0): session unchanged since
        // the last overview and the pane needs nothing --
        // no title/status/unread rewrite, no path-context
        // reset, no header/style churn. The exceptions keep
        // the old tick-driven behaviours exact: attach retry
        // for a lost attach (current tab, unattached or
        // snapshot stale >5s), stopped panes dropping their
        // attached flag, and unread-while-viewed markViewed.
        const bool needsAttachRetry =
            chat->status != "stopped" && paneInCurrentTab(pane) &&
            now >= pane->attachRetryAfterMs &&
            pane->attachErrorRetries <=
                memory_guard::kMaxAttachRetries &&
            (!pane->attached ||
             (!pane->snapshotSeen && now - pane->attachSentAt > 5000));
        if (!diff.touches(pane->session) && !needsAttachRetry &&
            !(chat->status == "stopped" && pane->attached) &&
            !(chat->unread && isPaneViewed(pane)))
            continue;
        touched.append(pane);
        pane->agentTitle = chat->title;
        pane->title = displayTitle(pane->host, pane->session,
                                   chat->title);
        pane->status = chat->status;
        // Sticky unread: overview refresh (incl. the one after
        // background attach) never clears it; only viewing does.
        pane->unread = unread_logic::merge(pane->unread,
                                           chat->unread,
                                           isPaneViewed(pane));
        if (chat->unread) markPaneViewed(pane, true);
        pane->isShell = chat->isShell();
        pane->term->setSuppressBold(pane->isShell);
        pane->term->setPathContext(pane->host == "local", chat->cwd,
                                   chat->title, chat->runtime,
                                   chat->isShell());
        // Attached-but-no-snapshot means the attach was lost
        // (sent before the local pipe connected) or the
        // snapshot failed: retry throttled instead of leaving
        // a blank pane forever. Current tab only (lazy
        // attach): background panes keep title/status/unread
        // from this overview and stay placeholders.
        if (needsAttachRetry) {
            // Count snapshot-less re-attaches against the same
            // cap: a snapshot that never lands must not storm
            // the daemon with full-snapshot requests forever.
            if (pane->attachSentAt > 0 && !pane->snapshotSeen &&
                now - pane->attachSentAt > 5000) {
                ++pane->attachErrorRetries;
                const qint64 delay = memory_guard::
                    attachRetryDelayMs(pane->attachErrorRetries);
                pane->attachRetryAfterMs =
                    delay < 0 ? now + 60000 : now + delay;
                create_log::write(QStringLiteral(
                    "attach-no-snapshot host=%1 session=%2 "
                    "retry=%3 delayMs=%4")
                    .arg(host, pane->session.left(8))
                    .arg(pane->attachErrorRetries).arg(delay));
                if (delay < 0) {
                    pane->showPlaceholder(
                        "会话加载超时（已停止重试，"
                        "重新打开标签可再试）");
                } else {
                    attachPane(pane);
                }
            } else {
                attachPane(pane);
            }
        }
        if (chat->status == "stopped") pane->attached = false;
        if (!pane->attached) showPanePlaceholder(pane);
    }
    if (pruned) {
        refreshAllTabs();
    } else {
        QSet<int> dirtyTabs;
        for (auto *pane : touched) {
            const int index = tabIndexOfPane(pane);
            if (index >= 0) dirtyTabs.insert(index);
        }
        for (int index : dirtyTabs) refreshTab(index);
    }
}

void MainWindow::promptPin(const QString &host, const QString &message) {
    bool ok = false;
    QString pin = framelessInput(this, "配对 " + hostNames_.value(host),
        (message.isEmpty() ? QString() : message + "\n") +
        "输入主机 Runner 设置 → Remote access 中的 6 位 PIN：", "", &ok);
    if (ok && !pin.trimmed().isEmpty())
        sendCommand({{"cmd", "pair"}, {"host", host},
                     {"name", hostNames_.value(host)}, {"pin", pin.trimmed()}});
}

session_actions_logic::Actions MainWindow::actionsFor(const ChatInfo &chat) {
    session_actions_logic::SessionFacts facts;
    facts.kind = chat.kind.toStdString();
    facts.status = chat.status.toStdString();
    facts.archived = chat.archived;
    facts.missionMember = chat.isMissionMember();
    facts.hasTab = !chat.tab.isEmpty();
    facts.localHost = chat.host == "local";
    facts.forkable = chat.forkable;
    return session_actions_logic::availableActions(facts);
}

void MainWindow::forkSession(const ChatInfo &chat) {
    if (!ensureConnected(chat.host)) return;
    sendCommand({{"cmd", "forkSession"}, {"host", chat.host},
                 {"session", chat.session},
                 {"cols", newSessionCols()},
                 {"rows", newSessionRows()}});
    showToast("正在派生「" + chat.title + "」…");
}

void MainWindow::restartSession(const ChatInfo &chat) {
    if (!ensureConnected(chat.host)) return;
    if (actionsFor(chat).confirmRestart &&
        framelessMessage(
            this, "重启会话",
            "重启「" + chat.title +
                "」？当前运行将被终止，之后以新进程继续该会话。",
            {"重启", "取消"}) != 0)
        return;
    pendingRestartHost_ = chat.host;
    pendingRestartSession_ = chat.session;
    sendCommand({{"cmd", "restartSession"}, {"host", chat.host},
                 {"session", chat.session},
                 {"cols", newSessionCols()},
                 {"rows", newSessionRows()}});
}

void MainWindow::stopSession(const ChatInfo &chat) {
    if (!ensureConnected(chat.host)) return;
    QString text = "停止「" + chat.title +
                   "」？当前运行将被终止；会话保留，可之后恢复。";
    if (chat.isMissionMember())
        text += "\n这是 Mission「" + chat.missionTitle +
                "」的成员，停止可能影响该 Mission。";
    if (framelessMessage(this, "停止会话", text,
                         {"停止", "取消"}) != 0)
        return;
    sendCommand({{"cmd", "stopSession"}, {"host", chat.host},
                 {"session", chat.session}});
}

void MainWindow::restoreArchived(const ChatInfo &chat,
                                 int splitOrientation) {
    if (!ensureConnected(chat.host)) return;
    pendingOpenHost_ = chat.host;
    pendingOpenSession_ = chat.session;
    pendingOpenSplit_ = false;
    queuePendingCreate(chat.host, "unarchive", splitOrientation);
    sendCommand({{"cmd", "unarchiveSession"}, {"host", chat.host},
                 {"session", chat.session}});
    showToast("正在恢复「" + chat.title + "」…");
}

void MainWindow::addSessionActions(QMenu &menu, const ChatInfo &chat,
                       bool openActions) {
    auto actions = actionsFor(chat);
    if (chat.archived) {
        if (actions.restoreArchived)
            addDeferredAction(menu, runnerIcon("play.svg"),
                           "恢复归档并打开",
                           [this, chat] {
                               closePicker(false);
                               restoreArchived(chat);
                           });
        else {
            QAction *none = menu.addAction(
                "远程节点不支持恢复归档");
            none->setEnabled(false);
        }
        if (actions.deleteArchived)
            addDeferredAction(menu, "永久删除（仅本机）…", [this, chat] {
                closePicker(false);
                if (framelessMessage(this, "永久删除",
                        "永久删除已归档会话「" + chat.title +
                            "」？此操作不可恢复。",
                        {"永久删除", "取消"}) == 0 &&
                    ensureConnected(chat.host))
                    sendCommand({{"cmd", "deleteArchivedSession"},
                                 {"host", chat.host},
                                 {"session", chat.session}});
            });
        return;
    }
    if (openActions) {
        addDeferredAction(menu, "打开", [this, chat] {
            closePicker(false);
            openChat(chat);
        });
        addDeferredAction(menu, runnerIcon("split-right.svg"),
                       "在右侧分屏打开", [this, chat] {
                           closePicker(false);
                           openInSplit(chat, Qt::Horizontal);
                       });
        addDeferredAction(menu, runnerIcon("split-down.svg"),
                       "在下方分屏打开", [this, chat] {
                           closePicker(false);
                           openInSplit(chat, Qt::Vertical);
                       });
        menu.addSeparator();
    }
    if (actions.resume)
        addDeferredAction(menu, runnerIcon("play.svg"), "恢复会话",
                       [this, chat] {
            closePicker(false);
            if (!ensureConnected(chat.host)) return;
            if (SessionPane *pane =
                    paneFor(chat.host, chat.session)) {
                pane->status = "starting";
                pane->clearPlaceholder();
                refreshSessionUi();
            }
            sendCommand({{"cmd", "resumeSession"},
                         {"host", chat.host},
                         {"session", chat.session},
                         {"cols", newSessionCols()},
                         {"rows", newSessionRows()}});
        });
    if (actions.fork)
        addDeferredAction(menu, "Fork（派生新会话）",
                       [this, chat] {
                           closePicker(false);
                           forkSession(chat);
                       });
    if (actions.restart)
        addDeferredAction(menu, runnerIcon("refresh-cw.svg"),
                       "重启会话…", [this, chat] {
                           closePicker(false);
                           restartSession(chat);
                       });
    if (actions.stop)
        addDeferredAction(menu, "停止会话…", [this, chat] {
            closePicker(false);
            stopSession(chat);
        });
    {
        // Copy current directory: program-reported pwd
        // (OSC 7/9/1337, follows cd) when the pane has one,
        // else overview cwd (session start/project dir).
        QString cwd = chat.cwd;
        if (SessionPane *pane = paneFor(chat.host, chat.session)) {
            QString reported = pane->term->reportedDirectory();
            if (!reported.isEmpty()) cwd = reported;
        }
        if (!cwd.isEmpty()) {
            addDeferredAction(menu, "复制当前目录",
                              [this, cwd] {
                QGuiApplication::clipboard()->setText(cwd);
                showToast("已复制目录：" + cwd);
            });
        } else {
            QAction *none = menu.addAction(
                "复制当前目录（未知）");
            none->setEnabled(false);
        }
    }
    {
        bool pinned = sessionPinned(chat.host, chat.session);
        addDeferredAction(menu, pinned ? "取消固定标签" : "固定标签",
                       [this, chat, pinned] {
                           setSessionPinned(chat.host,
                                            chat.session, !pinned);
                       });
        menu.addSeparator();
    }
    if (actions.rename) {
        // Manual rename = local override (v0.23.0): sticks
        // over agent title updates, persisted per session;
        // clearing it returns to following the agent title.
        // Not sent to the host (that would overwrite the
        // agent title and make clearing meaningless).
        addDeferredAction(menu, runnerIcon("pencil.svg"), "重命名…",
                       [this, chat] {
            bool ok = false;
            QString name = framelessInput(
                this, "重命名",
                "新名称（留空恢复跟随会话标题）：",
                displayTitle(chat.host, chat.session, chat.title),
                &ok);
            if (ok)
                setManualTitle(chat.host, chat.session, name);
        });
        if (!manualTitle(chat.host, chat.session).isEmpty())
            addDeferredAction(menu, "恢复跟随会话标题", [this, chat] {
                setManualTitle(chat.host, chat.session, QString());
            });
    }
    if (actions.archive) {
        // Shells close (row deleted), chats archive; the
        // host rejects archiving a terminal and archiving
        // by tab (empty-tab-node delete only).
        const bool shell = chat.kind == "shell" ||
                           chat.runtime == "shell";
        // Wording unified (boss 2026-12-26): agent = 归档
        // (not 删除; permanent delete exists only for local
        // archived sessions), shell = 关闭终端 (host cannot
        // archive terminals; closing ends it, no restore).
        addDeferredAction(menu,
            shell ? "关闭终端（不归档）…" : "归档会话…",
            [this, chat, shell] {
            if (framelessMessage(this,
                    shell ? "关闭终端" : "归档会话",
                    shell ? "关闭终端「" + chat.title +
                                "」？终端不支持归档，关闭后"
                                "会话结束且不可恢复。"
                          : "归档会话「" + chat.title +
                                "」？归档不是删除，会话将"
                                "移入已归档。",
                    {shell ? "关闭终端" : "归档", "取消"}) == 0 &&
                ensureConnected(chat.host))
                sendCommand({{"cmd", "deleteChat"},
                             {"host", chat.host},
                             {"tab", chat.tab},
                             {"kind", shell ? "shell" : chat.kind},
                             {"session", chat.session}});
        });
    }
}

void MainWindow::showSessionContextMenu(const ChatInfo &chat,
                            const QPoint &global) {
    QMenu menu(this);
    addSessionActions(menu, chat, true);
    execMenu(menu, global);
}


// Memory guard: core threads emit faster than the GUI can
// decode snapshots; the queued-connection backlog itself
// (base64 JSON copies) must be bounded. Droppable events are
// shed past the cap; the watchdog logs the drop count.
static void eventCallback(const char *json, void *ctx) {
    auto *window = static_cast<MainWindow *>(ctx);
    QJsonObject ev = QJsonDocument::fromJson(QByteArray(json)).object();
    const int pending = g_pendingGuiEvents.load();
    if (memory_guard::shouldDropGuiEvent(
            ev["event"].toString().toStdString(), pending)) {
        g_droppedGuiEvents.fetch_add(1);
        return;
    }
    g_pendingGuiEvents.fetch_add(1);
    QMetaObject::invokeMethod(window, [window, ev] {
        g_pendingGuiEvents.fetch_sub(1);
        window->onEvent(ev);
    }, Qt::QueuedConnection);
}

int main(int argc, char *argv[]) {
    QElapsedTimer startupTimer;
    startupTimer.start();
    QApplication app(argc, argv);
    // Fusion base: the Windows native style ignores QSS subcontrol
    // heights and paints combo/spin button strips over the frame
    // border; Fusion honours the explicit inset geometry in
    // kLightStyle identically on every platform.
    if (QStyle *fusion = QStyleFactory::create("Fusion"))
        app.setStyle(fusion);
    QApplication::setApplicationName("RunnerQt");
    QApplication::setOrganizationName("syrr");
    // Minidump + create.log crash line (v0.23.7): a create-flow
    // crash must leave evidence, not just a vanished window.
    create_log::installCrashHandler();
    create_log::write(QStringLiteral("startup pid=%1")
                          .arg(QCoreApplication::applicationPid()));
    perf_log::init(); // env RUNNER_QT_PERF / perf/enabled, default off
    if (perf_log::enabled())
        perf_log::write(QStringLiteral("startup begin pid=%1 ms=%2")
                            .arg(QCoreApplication::applicationPid())
                            .arg(startupTimer.elapsed()));
    // Single instance (v0.20.0): a second launch wakes the
    // existing window and exits before building anything (no
    // duplicate enrollment / session fight). The update-restart
    // launch (--rq-restarted, applyUpdate) instead waits for the
    // old process to release the pipe, then takes over; if it
    // never does, proceed unguarded rather than lose the update.
    // Any other failure to wake/listen also proceeds unguarded:
    // the guard is a convenience, never a startup blocker.
    SingleInstance singleInstance(SingleInstance::defaultName());
    const bool restarted =
        app.arguments().contains(QStringLiteral("--rq-restarted"));
    // Toast activation argument (percent-encoded host<US>session).
    QString launchPayload;
    for (const QString &arg : app.arguments().mid(1))
        if (arg.contains(QStringLiteral("%1F"), Qt::CaseInsensitive))
            launchPayload = arg;
    if (restarted) {
        for (int i = 0; i < 50 && !singleInstance.isPrimary(); ++i) {
            if (singleInstance.listen() ==
                SingleInstance::ListenResult::Primary)
                break;
            QThread::msleep(100);
        }
    } else if (singleInstance.tryWakeExisting(400, false, launchPayload)) {
        return 0;
    } else {
        const auto result = singleInstance.listen();
        if (result == SingleInstance::ListenResult::AlreadyPrimary) {
            // A primary owns the mutex but its wake pipe did
            // not answer (still starting, or transport hiccup):
            // retry the wake, then exit either way -- a second
            // window/enrollment is worse than a missed focus.
            singleInstance.tryWakeExisting(2000, true, launchPayload);
            return 0;
        }
        if (result == SingleInstance::ListenResult::Failed &&
            singleInstance.tryWakeExisting(400, false, launchPayload)) {
            // Lost the listen race against a simultaneous
            // launch: wake the winner instead of duplicating it.
            return 0;
        }
        if (!singleInstance.isPrimary()) {
            // Nobody answered and the name is taken: a crashed
            // instance's stale socket. Clear it and take over;
            // if even that fails, proceed unguarded.
            singleInstance.listen(true);
        }
    }
    if (perf_log::enabled())
        perf_log::write(QStringLiteral(
            "startup singleInstance pid=%1 primary=%2 ms=%3")
            .arg(QCoreApplication::applicationPid())
            .arg(singleInstance.isPrimary() ? 1 : 0)
            .arg(startupTimer.elapsed()));
    app.setWindowIcon(runnerIcon("app-icon.png"));
    app.setStyleSheet(kLightStyle); // refined by window.applyTheme()
    QSettings settings;
    // One-time migration: the old default "Segoe UI" may have been
    // saved by merely opening Settings and clicking OK, so treat a
    // saved old-default as the default and move it to Microsoft
    // YaHei. Any other saved family is a real customization and is
    // kept; after this runs once, even re-picking Segoe UI sticks.
    if (!settings.value("font/yaHeiDefaultMigrated", false).toBool()) {
        if (settings.value("font/uiFamily").toString() == "Segoe UI")
            settings.setValue("font/uiFamily", "Microsoft YaHei");
        settings.setValue("font/yaHeiDefaultMigrated", true);
    }
    QFont uiFont = makeUiFont(
        settings.value("font/uiFamily", "Microsoft YaHei").toString(),
        settings.value("font/uiSize", 10).toInt());
    app.setFont(uiFont);
    MainWindow window;
    QObject::connect(&singleInstance, &SingleInstance::wakeRequested,
                     &window, [&window](const QString &payload) {
                         window.handleLaunchPayload(payload);
                     });
    if (!launchPayload.isEmpty())
        QTimer::singleShot(0, &window, [&window, launchPayload] {
            window.handleLaunchPayload(launchPayload);
        });
    if (perf_log::enabled())
        perf_log::write(QStringLiteral(
            "startup windowCtorMs=%1 primary=%2 restarted=%3 pid=%4")
            .arg(startupTimer.elapsed())
            .arg(singleInstance.isPrimary() ? 1 : 0)
            .arg(restarted ? 1 : 0)
            .arg(QCoreApplication::applicationPid()));
    QFont termFont(settings.value("font/termFamily", "Cascadia Mono").toString(),
                   settings.value("font/termSize", 11).toInt());
    window.applyTerminalFont(termFont);
    window.applyTheme();
#if QT_VERSION >= QT_VERSION_CHECK(6, 5, 0)
    QObject::connect(
        QApplication::styleHints(),
        &QStyleHints::colorSchemeChanged, &window,
        [&window](Qt::ColorScheme) { window.applyTheme(); });
#endif
    // Enrollment gate: core emits enrollment/none or nodes; main
    // window shows only once enrolled (dialog first otherwise).
    rq_init(eventCallback, &window);
    QTimer::singleShot(1500, &window, [&window] {
        if (!window.enrolledKnown_ && !window.isVisible())
            window.show(); // never trap user on a silent core
    });
    return app.exec();
}
