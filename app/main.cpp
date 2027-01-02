// MainWindow core/session/update/notify + entry point.
// Settings/picker/palette/tabs definitions live in their own
// translation units (v0.23.31 split; zero behaviour change).
#include "main_window.h"
#include "terminal_launch_logic.h"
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

void MainWindow::wakeExisting() { focusWindow(); }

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
        "Alt+1…9 / Ctrl+1…9 跳标签 · Alt+W 关闭标签 · "
        "Ctrl+Shift+Z 恢复关闭标签\n"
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
    // Auto-update check: delayed so startup settles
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

bool MainWindow::event(QEvent *event) {
    if (event->type() == QEvent::DevicePixelRatioChange)
        scheduleDpiRefresh();
    return QMainWindow::event(event);
}

void MainWindow::scheduleDpiRefresh() {
    if (dpiRefreshPending_) return;
    dpiRefreshPending_ = true;
    // Let the display switch settle (screen/logical DPI and
    // window geometry arrive in a burst on remote return).
    QTimer::singleShot(50, this, [this] {
        dpiRefreshPending_ = false;
        refreshAfterDpiChange();
    });
}

void MainWindow::refreshAfterDpiChange() {
    const qreal dpr = devicePixelRatioF();
    if (!dpi_logic::changed(lastDpr_, dpr)) return;
    const qreal oldDpr = lastDpr_;
    lastDpr_ = dpr;
    // UI font from settings (point size), not the possibly
    // pixel-resolved font object from the old scale.
    QSettings settings;
    QApplication::setFont(makeUiFont(
        settings.value("font/uiFamily", "Microsoft YaHei")
            .toString(),
        settings.value("font/uiSize", 10).toInt()));
    if (toast_) {
        toast_->setFont(QApplication::font());
        if (toast_->isVisible()) {
            toast_->adjustSize();
            toast_->move((width() - toast_->width()) / 2,
                         height() - toast_->height() - 16);
        }
    }
    applyTheme(); // stylesheet + terminal settings/cell size
    applyTerminalFont(termFont_); // re-resolve cell metrics
    refreshTitleTabs();
    if (picker_ && picker_->isVisible()) {
        refreshPicker();
        picker_->resize(picker_->width(), pickerHeight());
    }
    QScreen *scr = screen();
    create_log::write(QStringLiteral(
        "dpi-refresh old=%1 new=%2 logicalDpi=%3 uiPt=%4 "
        "uiPx=%5 toastPx=%6")
        .arg(oldDpr).arg(dpr)
        .arg(scr ? scr->logicalDotsPerInch() : -1)
        .arg(QApplication::font().pointSize())
        .arg(QFontMetrics(QApplication::font()).height())
        .arg(toast_ ? QFontMetrics(toast_->font()).height()
                    : -1));
    update();
}

QVector<agent_discovery::Detected> MainWindow::agentsForHost(const QString &host) {
    bool local = host == "local" || host == selfId_;
    // Remote: intersect with the host catalog's available+
    // enabled runtimes when known (boss 2027-01-01: picker
    // listed every agent). Unknown catalog keeps fallback.
    auto it = local ? hostCatalogAgents_.constEnd()
                    : hostCatalogAgents_.constFind(host);
    return agent_discovery::offered(
        agent_discovery::discover(), local,
        it == hostCatalogAgents_.constEnd() ? nullptr : &it.value());
}

void MainWindow::showToast(const QString &text) {
    // Re-resolve at the current DPR every time: a toast first
    // shown under 200% remote scaling kept its enlarged font
    // after returning to 100% (boss 2026-12-29).
    toast_->setFont(QApplication::font());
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
    if (type == "settings") {
        localEnabled_ = ev["localEnabled"].toBool(true);
        if (ev.contains("mode"))
            mode_ = ev["mode"].toString("official");
        if (ev.contains("backend")) {
            backend_ = ev["backend"].toString("official");
            // Mirror core state to QSettings (core is
            // authoritative at startup; this keeps the
            // user-visible setting in sync).
            QSettings mirror;
            if (mirror.value("backend/mode").toString() != backend_)
                mirror.setValue("backend/mode", backend_);
        }
        if (ev.contains("remoteBackend")) {
            remoteBackend_ = ev["remoteBackend"].toString("official");
            QSettings mirror;
            if (mirror.value("backend/remoteMode").toString() != remoteBackend_)
                mirror.setValue("backend/remoteMode", remoteBackend_);
        }
        if (ev.contains("companionEnabled")) {
            QSettings mirror;
            mirror.setValue("companion/enabled",
                            ev["companionEnabled"].toBool(false));
            mirror.setValue("companion/direct",
                            ev["companionDirect"].toString());
        }
        refreshDirectTable();
        refreshSessionUi();
    } else if (type == "enrollment") {
        // Own identity registration state from the own
        // daemon (user code / verification URL / account
        // metadata only -- never device code/credential).
        QString prev = enrollment_["state"].toString();
        enrollment_ = ev;
        if (refreshEnrollmentUi_) refreshEnrollmentUi_();
        QString state = ev["state"].toString();
        // Surface transitions that need the user even
        // when Settings is closed (polling continues in
        // the daemon while the GUI is elsewhere).
        if (state != prev && isVisible()) {
            if (state == "confirmingAccount")
                showToast("自有身份注册：网页已批准，"
                          "请在设置 → 账户确认账号");
            else if (state == "enrolled" &&
                     prev == "confirmingAccount")
                showToast("自有身份已注册");
            else if (state == "idle" &&
                     (prev == "awaitingApproval" ||
                      prev == "starting") &&
                     !ev["error"].toString().isEmpty())
                showError("自有身份注册失败：" +
                          ev["error"].toString());
        }
    } else if (type == "pairingLink") {
        // Keep a previously shown link across status
        // events (status never re-emits the secret);
        // closed/error clears it.
        QString state = ev["state"].toString();
        if (state == "open" && !ev.contains("link")
            && pairingLink_.contains("link"))
            ev["link"] = pairingLink_["link"];
        pairingLink_ = ev;
        if (refreshPairingLinkUi_) refreshPairingLinkUi_();
    } else if (type == "pairingPin") {
        pairingPin_ = ev;
        if (refreshPairingPinUi_) refreshPairingPinUi_();
    } else if (type == "closeGui") {
        // Tray 退出 (boss 2027-01-02): daemon asks the
        // GUI to close; daemon/sessions keep running on
        // 保持后台运行, daemon shutdown follows on
        // 完全退出. close() saves layout; quit() covers
        // a modal Settings dialog keeping us alive.
        close();
        QCoreApplication::quit();
    } else if (type == "nodes") {
        localEnabled_ = ev["localEnabled"].toBool(true);
        accountUser_ = ev["username"].toString();
        accountDisplayName_ = ev["displayName"].toString();
        remoteOrigin_ = ev["origin"].toString();
        hostName_ = ev["hostName"].toString();
        remoteState_ = ev["remoteState"].toString();
        remoteError_ = ev["remoteError"].toString();
        // Delegate 401/auth errors belong to the official
        // Runner sign-in (qt has no credential of its own):
        // say so once per distinct error, local unaffected.
        if (!remoteError_.isEmpty() &&
            remoteError_ != remoteErrorShown_ && isVisible()) {
            remoteErrorShown_ = remoteError_;
            showError("远程节点不可用：" + remoteError_ +
                      "（请在官方 Runner 中检查登录；本机不受影响）");
        }
        if (remoteError_.isEmpty()) remoteErrorShown_.clear();
        onNodes(ev);
    } else if (type == "hostCatalog") {
        QSet<QString> allowed;
        for (const auto &v : ev["runtimes"].toArray()) {
            QJsonObject r = v.toObject();
            if (r["available"].toBool() && r["enabled"].toBool(true))
                allowed.insert(r["name"].toString());
        }
        hostCatalogAgents_[host] = allowed;
        if (picker_ && picker_->isVisible()) refreshPicker();
    } else if (type == "hostState") {
        const QString prevState = hostStates_.value(host);
        const QString newState = ev["state"].toString();
        if (host != "local" && prevState != newState &&
            (newState == "reconnecting" ||
             newState == "connecting") &&
            prevState == "connected" && isVisible())
            showToast("远端连接中断，正在重连…");
        if (host != "local" && newState == "connected" &&
            prevState == "reconnecting" && isVisible())
            showToast("远端已重连");
        hostStates_[host] = newState;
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
                if (!chat.unread) chat.unreadSince = 0;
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
            maybeAutoTakeControl(pane);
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
                if (!pane->pendingResumeInput.isEmpty()) {
                    QByteArray queued = pane->pendingResumeInput;
                    pane->pendingResumeInput.clear();
                    sendInput(pane->host, pane->session, queued);
                }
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
            if (!pane->pendingResumeInput.isEmpty()) {
                QByteArray queued = pane->pendingResumeInput;
                pane->pendingResumeInput.clear();
                sendInput(pane->host, pane->session, queued);
            }
        }
    } else if (type == "resized") {
        // Host accepted a (possibly other-controller) size:
        // adopt it so cursor/content mapping stays true, and
        // surface who holds the size (iOS banner + 接管尺寸).
        if (SessionPane *pane = paneFor(host, ev["session"].toString())) {
            const QJsonObject ctl = ev["controller"].toObject();
            pane->setController(ctl["kind"].toString(),
                                ctl["name"].toString());
            maybeAutoTakeControl(pane);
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
            if (session.isEmpty() && host == pendingArchivedHost_)
                session = pendingArchivedSession_;
            const bool archivedRestore =
                host == pendingArchivedHost_ &&
                session == pendingArchivedSession_;
            if (archivedRestore) {
                pendingArchivedHost_.clear();
                pendingArchivedSession_.clear();
            }
            if (SessionPane *pane = paneFor(host, session)) {
                pane->resumeInFlight = false;
                if (pane->status == "stopped")
                    pane->status = "starting";
                pane->attached = false;
                pane->clearPlaceholder();
                attachPane(pane);
                refreshSessionUi();
            } else if (archivedRestore && !session.isEmpty()) {
                // Auto-resume after unarchive (boss 2026-12-29):
                // open only now, as starting, never as a stopped
                // pane asking for a second manual restore.
                if (const ChatInfo *chat = findChat(host, session)) {
                    ChatInfo copy = *chat;
                    if (copy.status == "stopped")
                        copy.status = "starting";
                    if (pendingOpenSplit_ &&
                        QDateTime::currentMSecsSinceEpoch() <
                            pendingOpenSplitExpiry_)
                        openInSplitTab(copy,
                                       pendingOpenSplitOrientation_,
                                       pendingOpenSplitTargetTabId_);
                    else
                        openChat(copy);
                    pendingOpenSplit_ = false;
                } else {
                    pendingOpenHost_ = host;
                    pendingOpenSession_ = session;
                    pendingOpenStarting_ = true;
                }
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
            // Carry this request's split intent with it (#4),
            // then auto-resume before opening (boss
            // 2026-12-29): unarchiving alone lands on a stopped
            // pane. pendingOpen is armed by the resume result
            // (or its error fallback), not here, so an overview
            // racing in between cannot open it stopped first.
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
            if (host == pendingArchivedHost_ &&
                !pendingArchivedSession_.isEmpty()) {
                showToast("已取消归档，正在恢复会话…");
                sendCommand({{"cmd", "resumeSession"},
                             {"host", host},
                             {"session", pendingArchivedSession_},
                             {"cols", newSessionCols()},
                             {"rows", newSessionRows()}});
            } else {
                showToast("已恢复归档会话，正在打开…");
            }
        }
    } else if (type == "warning") {
        if (isVisible())
            showToast(ev["message"].toString());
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
            if (tag == "unarchive" && host == pendingArchivedHost_) {
                pendingArchivedHost_.clear();
                pendingArchivedSession_.clear();
            }
        }
        if (tag == "resume") {
            // Roll back the optimistic starting state even
            // when no typed input is queued. The old code
            // only did this for pendingResumeInput, and the
            // benign-error suppression then keyed off the
            // (now starting, not stopped) pane -- so a failed
            // delegate resume (missing-id protocol mismatch
            // in v0.23.48) flashed forever, blank, silently.
            const QString failedSession =
                ev["session"].toString();
            for (auto *tab : tabPages_)
                for (auto *pane : tab->panes)
                    if (pane->host == host &&
                        (pane->session == failedSession ||
                         (failedSession.isEmpty() &&
                          pane->resumeInFlight))) {
                        pane->pendingResumeInput.clear();
                        pane->resumeInFlight = false;
                        pane->attached = false;
                        pane->snapshotSeen = false;
                        if (pane->status == "starting") {
                            pane->status = "stopped";
                            showPanePlaceholder(pane);
                        }
                        pane->refreshHeader(flashOn_);
                    }
            refreshSessionUi();
        }
        if (tag == "resume" && host == pendingArchivedHost_ &&
            !pendingArchivedSession_.isEmpty()) {
            // Auto-resume failed: still open the unarchived
            // session (stopped) so manual restore stays one
            // right-click away, and say so instead of letting
            // the benign-resume suppression swallow it.
            QString session = pendingArchivedSession_;
            pendingArchivedHost_.clear();
            pendingArchivedSession_.clear();
            if (const ChatInfo *chat = findChat(host, session)) {
                ChatInfo copy = *chat;
                if (pendingOpenSplit_ &&
                    QDateTime::currentMSecsSinceEpoch() <
                        pendingOpenSplitExpiry_)
                    openInSplitTab(copy, pendingOpenSplitOrientation_,
                                   pendingOpenSplitTargetTabId_);
                else
                    openChat(copy);
                pendingOpenSplit_ = false;
            } else {
                pendingOpenHost_ = host;
                pendingOpenSession_ = session;
            }
            showError("自动恢复会话失败，可右键标签手动恢复：" +
                      ev["message"].toString());
            return;
        }
        // A failed create/restore consumes its own entry so
        // it cannot claim a later ordinary create (#4).
        if (tag == "startChat" || tag == "startShell" ||
            tag == "unarchive")
            pendingCreates_.take(
                host.toStdString(), tag.toStdString(),
                QDateTime::currentMSecsSinceEpoch());
        // Controlled-elsewhere input rejection: if the pane's
        // controller banner already explains it, stay silent
        // (automatic replies during load must not toast);
        // otherwise say it in Chinese with the remedy.
        if (tag == "input" &&
            ev["message"].toString() ==
                "terminal is controlled elsewhere") {
            SessionPane *pane = paneFor(
                host, ev["session"].toString());
            if (pane && pane->status == "stopped")
                return;
            if (pane && controller_logic::
                    suppressControlledElsewhereError(
                        tag.toStdString(),
                        ev["message"].toString().toStdString(),
                        pane->controllerKind.toStdString()))
                return;
            if (isVisible())
                showError("终端由其他设备控制，"
                          "请点击「接管尺寸」后输入");
            return;
        }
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
    if (lastDpr_ <= 0) lastDpr_ = devicePixelRatioF();
    if (!dpiScreenHooked_ && windowHandle()) {
        dpiScreenHooked_ = true;
        connect(windowHandle(), &QWindow::screenChanged, this,
                [this](QScreen *) { scheduleDpiRefresh(); });
        if (QScreen *scr = screen())
            connect(scr, &QScreen::logicalDotsPerInchChanged,
                    this,
                    [this](qreal) { scheduleDpiRefresh(); });
    }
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
        if (frameOverlay_) frameOverlay_->setVisible(frame != 0);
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
    if (frameOverlay_ && centralWidget()) {
        frameOverlay_->setGeometry(centralWidget()->rect());
        frameOverlay_->raise();
    }
    if (toast_ && toast_->isVisible())
        toast_->move((width() - toast_->width()) / 2,
                     height() - toast_->height() - 16);
    if (overlay_) {
        overlay_->resize(palette_logic::panelWidthFor(width()),
                         overlay_->height());
        overlay_->move(palette_logic::panelXFor(width()),
                       palette_logic::kPanelTop);
    }
    if (picker_) {
        // K keeps H/P geometry on resize; new/split pickers
        // stay right-anchored under the titlebar.
        bool centred = pickerMode_ == PickerSessions &&
                       !pickerSplit_;
        if (centred) {
            picker_->resize(
                palette_logic::panelWidthFor(width()),
                picker_->height());
            picker_->move(palette_logic::panelXFor(width()),
                          palette_logic::kPanelTop);
        } else {
            picker_->move(qMax(0, width() - picker_->width() - 8),
                          38);
        }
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
    if ((pickerEdit_ && watched == pickerEdit_) ||
        (pickerCwdEdit_ && watched == pickerCwdEdit_)) {
        if (event->type() == QEvent::InputMethod) {
            pickerComposing_ =
                !static_cast<QInputMethodEvent *>(event)
                     ->preeditString()
                     .isEmpty();
        }
    }
    if (event->type() == QEvent::KeyPress ||
        event->type() == QEvent::KeyRelease) {
        auto *key = static_cast<QKeyEvent *>(event);
        if (overlayEdit_ && watched == overlayEdit_ &&
            event->type() == QEvent::KeyPress &&
            handleOverlayKey(key))
            return true;
        if (((pickerEdit_ && watched == pickerEdit_) ||
             (pickerCwdEdit_ && watched == pickerCwdEdit_)) &&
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
        // A local session may be reported under the self-node
        // id (machine name) as well as "local" （本机）; the
        // toast must land on the local identity so it focuses
        // the existing 本机 tab instead of opening a second
        // tab under the node name (boss 2026-12-29).
        const QString canonical = canonicalHostId(host, session);
        const ChatInfo *found = findChat(canonical, session);
        if (!found) found = findChat(host, session);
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
        } else if (SessionPane *pane =
                       paneForCanonical(host, session)) {
            focusPane(pane, true);
        } else {
            // Cold start from an Action Center click: the
            // overview has not arrived yet; pendingOpen
            // opens it when it does.
            pendingOpenHost_ = canonical;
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
                  const QString &host, const QString &session,
                  const QString &tag) {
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
        },
        tag);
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
    // Follow the user's ForegroundFlashCount system setting
    // (SPI_GETFOREGROUNDFLASHCOUNT; default 7), after which the
    // taskbar button stays highlighted until clicked. A setting
    // of 0 means flash until foreground, which only users who
    // chose it get (FLASHW_TIMERNOFG). Read per flash so a
    // settings change applies without restart; fall back to the
    // Windows default when the query fails. Activation also
    // sends FLASHW_STOP explicitly (changeEvent), clearing the
    // highlight on return.
    DWORD count = notify_logic::kTaskbarFlashCount;
    SystemParametersInfoW(SPI_GETFOREGROUNDFLASHCOUNT, 0, &count, 0);
    FLASHWINFO flash{sizeof(flash), hwnd,
                     count == 0 ? (FLASHW_ALL | FLASHW_TIMERNOFG)
                                : FLASHW_ALL,
                     count, 0};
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
                     QString(), QString(), QStringLiteral("test")))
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
                    // Bounded: TIMERNOFG would ignore the
                    // count and flash until foreground.
                    FLASHWINFO flash{sizeof(flash), hwnd,
                                     FLASHW_ALL, 3, 0};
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
    bringToFront(this);
}

void MainWindow::collectNotification(const ChatInfo &chat,
                         QVector<PendingNotification> &out) {
    // Currently open in the active window: no notification
    // (iOS clears unread on open). Minimized/background still
    // notifies, including for the open session.
    // Visible = its pane is in the active tab (either split
    // half counts) of the active window.
    // Same session under self-node and "local": one identity.
    // The duplicate report is dropped when the local path
    // already knows the session (its report notifies as
    // 本机）; otherwise it is canonicalised to "local" so the
    // toast body/click never use the machine node name.
    const bool duplicate =
        hostIdIsLocalDuplicate(chat.host, chat.session);
    const QString canonical =
        canonicalHostId(chat.host, chat.session);
    const bool localKnows =
        findChat("local", chat.session) != nullptr ||
        findArchived("local", chat.session) != nullptr ||
        paneFor("local", chat.session) != nullptr;
    if (palette_logic::skipDuplicateNotification(duplicate,
                                                 localKnows))
        return;
    SessionPane *pane = paneForCanonical(chat.host, chat.session);
    bool viewing = pane && tabIndexOfPane(pane) == tabs_->currentIndex() &&
                   isVisible() && isActiveWindow() && !isMinimized();
    notify_logic::Kind suppressedKind = notify_logic::Kind::None;
    notify_logic::Kind kind = notifyTracker_.observe(
        canonical.toStdString(), chat.session.toStdString(),
        {chat.status.toStdString(), chat.unread,
         chat.unreadSince}, viewing,
        &suppressedKind);
    if (suppressedKind != notify_logic::Kind::None)
        create_log::write(QStringLiteral(
            "notify suppressed-latch host=%1 session=%2 kind=%3 "
            "status=%4 unread=%5")
            .arg(canonical, chat.session.left(8))
            .arg(int(suppressedKind)).arg(chat.status)
            .arg(chat.unread ? 1 : 0));
    bool enabled = notificationsEnabled_ &&
        (kind == notify_logic::Kind::Completed ? notifyCompleted_ :
         kind == notify_logic::Kind::NeedsYou ? notifyNeedsYou_ :
         kind == notify_logic::Kind::Error ? notifyError_ : false);
    if (kind != notify_logic::Kind::None && !enabled)
        notifyTracker_.noteUndelivered(
            canonical.toStdString(),
            chat.session.toStdString(), kind);
    if (enabled && notifyTracker_.allowNotification(
            canonical.toStdString(), chat.session.toStdString(), kind,
            QDateTime::currentMSecsSinceEpoch())) {
        QString title = displayTitle(canonical, chat.session,
                                     chat.title);
        if (chat.isMissionMember())
            title += "（Mission：" + chat.missionTitle +
                     (chat.handle.isEmpty()
                          ? QString()
                          : " · @" + chat.handle) +
                     "）";
        create_log::write(QStringLiteral(
            "notify deliver host=%1 session=%2 kind=%3 "
            "status=%4 unread=%5 unreadSince=%6")
            .arg(canonical, chat.session.left(8))
            .arg(int(kind)).arg(chat.status)
            .arg(chat.unread ? 1 : 0).arg(chat.unreadSince));
        out.append({kind, canonical, chat.session, title});
    } else if (enabled && kind != notify_logic::Kind::None) {
        create_log::write(QStringLiteral(
            "notify suppressed-cooldown host=%1 session=%2 "
            "kind=%3 status=%4 unread=%5")
            .arg(canonical, chat.session.left(8))
            .arg(int(kind)).arg(chat.status)
            .arg(chat.unread ? 1 : 0));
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
    QSet<QString> seen;
    for (const auto &item : all) {
        bool on = item.kind == notify_logic::Kind::Completed
                      ? notifyCompleted_
                  : item.kind == notify_logic::Kind::NeedsYou
                      ? notifyNeedsYou_
                      : notifyError_;
        // One toast/flash per session+kind per batch, even if
        // overview + status both queued it.
        QString key = item.session + QChar(0x1f) +
                      QString::number(int(item.kind));
        if (on && !seen.contains(key)) {
            seen.insert(key);
            items.append(item);
        }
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
            QString hostName = hostDisplayName(item.host);
            title = notifyLabel(item.kind) + "：" + item.title;
            body = hostName.isEmpty() ? "点击打开会话"
                                      : hostName + " · 点击打开会话";
        } else {
            title = QString("Runner：%1 个会话有更新").arg(items.size());
            QStringList lines;
            for (int i = 0; i < items.size() && i < 5; ++i) {
                QString hostName = hostDisplayName(items[i].host);
                lines.append("· " + notifyLabel(items[i].kind) + "：" +
                             items[i].title +
                             (hostName.isEmpty() ? "" : "（" + hostName + "）"));
            }
            if (items.size() > 5)
                lines.append(QString("…等 %1 个会话").arg(items.size()));
            body = lines.join('\n');
        }
        QStringList tagKeys;
        for (const auto &item : items)
            tagKeys.append(item.session + QLatin1Char('.') +
                           QString::number(int(item.kind)));
        if (showWinToast(title, body, items.first().host,
                         items.first().session,
                         win_toast::toastTag(tagKeys)))
            return;
    }
    // WinRT is the only system notification path (the
    // daemon tray icon does not notify); fallback is
    // an in-app toast.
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
    if (downloading_) {
        // A fresh check would overwrite update_ mid-download.
        if (manual) showToast("正在下载更新 v" + update_.version + "…");
        return;
    }
    updateCheckInFlight_ = true;
    if (settingsCheckBtn_) settingsCheckBtn_->setEnabled(false);
    checkForUpdatesAttempt(manual, 0, QString());
}

void MainWindow::checkForUpdatesAttempt(bool manual, int attempt,
                                        const QString &firstFailure) {
    QString source = QString::fromStdString(
        update_logic::checkAttemptLabel(attempt));
    updateCheckStatusText_ =
        attempt == 0 ? QString("正在检查更新…")
                     : "正在经 " + source + " 检查更新…";
    if (settingsUpdateStatus_)
        settingsUpdateStatus_->setText(updateCheckStatusText_);
    QNetworkRequest req(QUrl(QString::fromStdString(
        update_logic::checkUrl(attempt))));
    req.setRawHeader("Accept", "application/vnd.github+json");
    req.setRawHeader("X-GitHub-Api-Version", "2022-11-28");
    req.setHeader(QNetworkRequest::UserAgentHeader,
                  "RunnerQt/" + currentVersion());
    req.setAttribute(QNetworkRequest::RedirectPolicyAttribute,
                     QNetworkRequest::NoLessSafeRedirectPolicy);
    req.setTransferTimeout(15000);
    QNetworkReply *reply = ensureNet()->get(req);
    connect(reply, &QNetworkReply::finished, this,
            [this, reply, manual, attempt, firstFailure] {
        int status = reply->attribute(
            QNetworkRequest::HttpStatusCodeAttribute).toInt();
        QByteArray body = reply->readAll();
        reply->deleteLater();
        QJsonObject rel = QJsonDocument::fromJson(body).object();
        QString tag = rel["tag_name"].toString();
        bool parseOk = status == 200 && !tag.isEmpty() &&
                       !update_logic::parseVersion(
                            tag.toStdString())
                            .empty();
        auto reason = [status, parseOk] {
            if (status == 403 || status == 429)
                return QString("GitHub API 限流");
            if (status != 200)
                return status
                           ? QString("GitHub 返回 HTTP %1").arg(status)
                           : QString("网络不可用");
            return QString("响应无法解析");
        };
        // Rate limit / network / bad body: switch check source
        // (direct -> gh-proxy.com -> gh-proxy.org -> ghfast.top)
        // instead of failing the check outright (boss
        // 2026-12-29).
        if (update_logic::shouldFallbackCheck(status, parseOk) &&
            attempt + 1 < update_logic::checkAttemptCount()) {
            QString why = firstFailure.isEmpty() ? reason()
                                                 : firstFailure;
            updateCheckStatusText_ =
                why + "，切换 " +
                QString::fromStdString(
                    update_logic::checkAttemptLabel(attempt + 1)) +
                " 检查…";
            if (settingsUpdateStatus_)
                settingsUpdateStatus_->setText(updateCheckStatusText_);
            checkForUpdatesAttempt(manual, attempt + 1, why);
            return;
        }
        updateCheckInFlight_ = false;
        updateCheckStatusText_.clear();
        refreshUpdateUi();
        auto fail = [this, manual](const QString &why) {
            // Auto check fails silently (offline, rate limit).
            if (settingsUpdateStatus_)
                settingsUpdateStatus_->setText("检查失败：" + why);
            if (manual && !settingsUpdateStatus_)
                framelessMessage(this, "检查更新",
                                 "检查失败：" + why, {"确定"});
        };
        if (update_logic::shouldFallbackCheck(status, parseOk)) {
            fail(firstFailure.isEmpty()
                     ? reason() + "，稍后再试"
                     : firstFailure + "，镜像检查也失败（" + reason() +
                           "），稍后再试");
            return;
        }
        QSettings s;
        s.setValue("update/lastCheck",
                   QDateTime::currentSecsSinceEpoch());
        s.sync();
        if (!update_logic::isNewer(tag.toStdString(),
                                   currentVersion().toStdString())) {
            updateAvailable_ = false;
            if (!downloading_) {
                downloadStatusText_.clear();
                downloadPercent_ = -1;
            }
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
        if (!update_logic::isDirectCheckAttempt(attempt)) {
            // Mirror discovery is untrusted: asset URLs must be
            // the canonical official ones, and the hash is not
            // taken from the mirror response — it is fetched
            // from the published .sha256 asset instead (direct
            // first, see fetchChecksum), so a bad mirror cannot
            // pair fake bytes with a matching fake hash while
            // direct GitHub is reachable.
            if (!update_logic::isCanonicalAssetUrl(
                    info.assetUrl.toStdString(), tag.toStdString(),
                    "runner-qt-windows.zip")) {
                if (attempt + 1 < update_logic::checkAttemptCount()) {
                    updateCheckInFlight_ = true;
                    if (settingsCheckBtn_)
                        settingsCheckBtn_->setEnabled(false);
                    checkForUpdatesAttempt(
                        manual, attempt + 1,
                        firstFailure.isEmpty()
                            ? QString("镜像响应不可信")
                            : firstFailure);
                    return;
                }
                fail("镜像返回的下载地址不可信，稍后再试");
                return;
            }
            info.notesUrl =
                "https://github.com/syrr/runner-qt/releases/tag/" + tag;
            info.sha256.clear();
            info.sha256Url = QString::fromStdString(
                update_logic::canonicalAssetUrl(
                    tag.toStdString(),
                    "runner-qt-windows.zip.sha256"));
        }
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
        // Boss 2026-12-28: no download button — a check that
        // finds a newer release downloads it right away
        // (progress inline in Settings → 关于）; a dismissed
        // version is skipped by the startup check only.
        bool autoDownload = update_logic::shouldAutoDownload(
            manual, dismissed, updateDownloaded(), downloading_);
        if (manual || !dismissed) {
            if (updateBanner_) updateBanner_->show();
            showToast(updateDownloaded()
                          ? "新版本 v" + info.version +
                                " 已下载，可重启更新"
                          : autoDownload
                                ? "发现新版本 v" + info.version +
                                      "，正在下载…"
                                : "发现新版本 v" + info.version);
        }
        if (autoDownload) downloadOrRestartUpdate();
    });
}

bool MainWindow::updateDownloaded() const {
    return updateAvailable_ &&
           downloadedVersion_ == update_.version &&
           QFile::exists(downloadZipPath_);
}

void MainWindow::refreshUpdateUi() {
    using update_logic::UpdatePhase;
    UpdatePhase phase = update_logic::updatePhase(
        updateAvailable_, downloading_, updateDownloaded());
    if (settingsButton_)
        settingsButton_->setToolTip(
            phase == UpdatePhase::Downloaded
                ? "设置（新版本 v" + update_.version +
                      " 已下载，可重启更新）"
                : updateAvailable_
                      ? "设置（有新版本 v" + update_.version + "）"
                      : "设置 (Ctrl+,)");
    if (updateBannerLabel_ && updateAvailable_)
        updateBannerLabel_->setText(
            phase == UpdatePhase::Downloading
                ? "正在下载 RunnerQt v" + update_.version + "…" +
                      (downloadPercent_ >= 0
                           ? " " +
                                 QString::number(downloadPercent_) +
                                 "%"
                           : QString())
                : phase == UpdatePhase::Downloaded
                      ? "RunnerQt v" + update_.version +
                            " 已下载（当前 v" + currentVersion() +
                            "），重启后更新"
                      : "RunnerQt v" + update_.version +
                            " 已发布（当前 v" + currentVersion() +
                            "）");
    if (updateBannerBtn_) {
        updateBannerBtn_->setText(
            phase == UpdatePhase::Downloaded
                ? "重启更新"
                : phase == UpdatePhase::Downloading ? "正在下载…"
                                                    : "下载更新");
        updateBannerBtn_->setEnabled(
            phase != UpdatePhase::Downloading);
    }
    // Settings → 关于: status line precedence is downloading >
    // checking > downloaded > failure/cancel > available; with
    // none of those the page's own last-check line stays.
    if (settingsUpdateStatus_) {
        if (phase == UpdatePhase::Downloading)
            settingsUpdateStatus_->setText(downloadStatusText_);
        else if (updateCheckInFlight_)
            settingsUpdateStatus_->setText(
                updateCheckStatusText_.isEmpty()
                    ? QString("正在检查更新…")
                    : updateCheckStatusText_);
        else if (phase == UpdatePhase::Downloaded)
            settingsUpdateStatus_->setText(
                "新版本 v" + update_.version +
                " 已下载并通过 SHA-256 校验，点击「重启」更新（当前 v" +
                currentVersion() + "）");
        else if (updateAvailable_ && !downloadStatusText_.isEmpty())
            settingsUpdateStatus_->setText(downloadStatusText_);
        else if (updateAvailable_)
            settingsUpdateStatus_->setText(
                "发现新版本 v" + update_.version + "（当前 v" +
                currentVersion() + "）");
    }
    if (settingsUpdateProgress_)
        settingsUpdateProgress_->setVisible(
            phase == UpdatePhase::Downloading);
    if (settingsUpdateBar_) {
        if (downloadPercent_ >= 0) {
            settingsUpdateBar_->setRange(0, 100);
            settingsUpdateBar_->setValue(downloadPercent_);
            settingsUpdateBar_->setTextVisible(true);
        } else {
            settingsUpdateBar_->setRange(0, 0); // busy bar
            settingsUpdateBar_->setTextVisible(false);
        }
    }
    if (settingsRestartBtn_) {
        settingsRestartBtn_->setVisible(
            phase == UpdatePhase::Downloaded);
        settingsRestartBtn_->setToolTip(
            "替换当前程序为 v" + update_.version +
            " 并重启（会话仅分离，不会结束）；旧版保留为 "
            "runner-qt.exe.old-v" +
            currentVersion() + "，出问题可手动改名回滚");
    }
    if (settingsNotesBtn_)
        settingsNotesBtn_->setVisible(updateAvailable_ &&
                                      !update_.notesUrl.isEmpty());
    if (settingsCheckBtn_)
        settingsCheckBtn_->setEnabled(!updateCheckInFlight_ &&
                                      !downloading_);
}

void MainWindow::downloadOrRestartUpdate() {
    if (!updateAvailable_ || downloading_) return;
    if (updateDownloaded()) {
        extractAndApply(); // already downloaded + verified
        return;
    }
    downloading_ = true;
    downloadCancelled_ = false;
    updateDismissedThisDownload_ = false;
    downloadPercent_ = -1;
    downloadStatusText_ = "准备下载 v" + update_.version + "…";
    refreshUpdateUi();
    if (!update_.sha256.isEmpty() || update_.sha256Url.isEmpty()) {
        startDownloadAttempt(0);
        return;
    }
    // No digest/notes hash: fetch the published .sha256 asset
    // first (direct, then mirrors — direct first so a
    // mirror-discovered update still anchors its hash on
    // GitHub when reachable); without a hash we refuse to
    // download at all rather than apply unverified bytes.
    setDownloadStatus("正在获取 SHA-256 校验文件…");
    fetchChecksum(0);
}

void MainWindow::fetchChecksum(int attempt) {
    // attempt 0 = direct, 1.. = mirrors (check-source order).
    QString url =
        attempt == 0
            ? update_.sha256Url
            : QString::fromStdString(update_logic::mirrorUrl(
                  update_.sha256Url.toStdString(), attempt - 1));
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
                   update_logic::checkAttemptCount()) {
            fetchChecksum(attempt + 1);
        } else {
            downloading_ = false;
            reportDownloadFailure(
                "无法获取 v" + update_.version +
                " 的 SHA-256 校验值，已停止下载（不应用未校验的"
                "文件）。再次检查更新可重试，或打开发行说明手动下载。");
        }
    });
}

void MainWindow::setDownloadStatus(const QString &text) {
    downloadStatusText_ = text;
    refreshUpdateUi();
}

void MainWindow::setDownloadPercent(int percent) {
    downloadPercent_ = percent;
    refreshUpdateUi();
}

void MainWindow::reportDownloadFailure(const QString &text) {
    downloadPercent_ = -1;
    downloadStatusText_ = text;
    refreshUpdateUi();
    // Inline in Settings -> About when it is open; otherwise a
    // dialog, so a background auto-download failure is not lost.
    if (!settingsUpdateStatus_)
        framelessMessage(this, "更新", text, {"确定"});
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
    downloadPercent_ = -1;
    downloadStatusText_ =
        "已取消下载 v" + update_.version + "，再次检查更新可重试";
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
        reportDownloadFailure("无法写入临时目录：" + dir);
        return;
    }
    QString url = QString::fromStdString(update_logic::mirrorUrl(
        update_.assetUrl.toStdString(), attempt));
    setDownloadStatus("正在经 " +
                      QString::fromStdString(
                          update_logic::attemptLabel(attempt)) +
                      " 下载 v" + update_.version + "…");
    setDownloadPercent(0);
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
        downloadPercent_ =
            total > 0
                ? qBound(0, int(received * 100 / total), 100)
                : -1;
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
            reportDownloadFailure(
                "下载失败（全部镜像与直连均失败）：" + errorText +
                "\n再次检查更新可重试，或打开发行说明手动下载。");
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
            reportDownloadFailure("下载文件落盘失败，已停止。");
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
    downloadPercent_ = 100;
    setDownloadStatus("下载完成，正在校验 SHA-256…");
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
        reportDownloadFailure(
            update_.sha256.isEmpty()
                ? "该版本未发布 SHA-256 校验值，已删除下载文件，"
                  "不应用未校验的更新。"
                : "SHA-256 校验不符，已删除下载文件，不应用该更新。\n"
                  "期望：" + update_.sha256 + "\n实际：" + actual);
        return;
    }
    downloading_ = false;
    downloadedVersion_ = update_.version;
    downloadStatusText_.clear();
    refreshUpdateUi();
    // Boss 2026-12-28: no completion dialog — explicit apply
    // step only. Boss 2027-01-01: that step is the top banner
    // with its 「重启更新」 button (like 接管尺寸), not only
    // Settings → 关于 — closing Settings mid-download still
    // lands on the banner when the download finishes. A
    // dismissal from before a manual check does not suppress
    // it; 忽略此版本 during this download does.
    bool showBanner = update_logic::showDownloadedBanner(
        updateDismissedThisDownload_);
    if (updateBanner_ && showBanner) updateBanner_->show();
    if (!settingsUpdateStatus_)
        showToast("新版本 v" + update_.version + " 已下载，" +
                  (showBanner
                       ? "点顶部横幅「重启更新」或设置 → 关于的"
                         "「重启」更新"
                       : "在设置 → 关于点「重启」更新"));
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
        if (!host["route"].toString().isEmpty() &&
            hostStates_.value(id) != "connected")
            hostRoutes_[id] = host["route"].toString();
        bool isSelf = host["self"].toBool() || id == selfId_;
        // Self is the 本机 node while local is enabled: never
        // follow it as a remote (second overview/notification
        // source). With 本机 off it may connect as remote.
        if (host["online"].toBool() && paired.contains(id) &&
            (!isSelf || !localEnabled_)) {
            sendCommand({{"cmd", "connect"}, {"host", id},
                         {"name", host["name"].toString()}});
            // Host catalog for picker narrowing, at most
            // once a minute per host (nodes events repeat).
            qint64 now = QDateTime::currentMSecsSinceEpoch();
            if (now - hostCatalogFetchedAt_.value(id, 0) > 60000) {
                hostCatalogFetchedAt_[id] = now;
                sendCommand({{"cmd", "fetchCatalog"},
                             {"host", id}});
            }
        }
    }
    // Legacy tabs saved under the self-node id retarget to
    // 本机 (unless that session already has a local pane, in
    // which case the duplicate stays unattached and prunes).
    if (localEnabled_ && !selfId_.isEmpty()) {
        for (auto *tab : tabPages_)
            for (auto *pane : tab->panes)
                if (pane->host == selfId_ &&
                    !paneFor("local", pane->session)) {
                    pane->host = "local";
                    pane->attached = false;
                    pane->snapshotSeen = false;
                }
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
        chat.unreadSince = info["unreadSince"].toVariant().toLongLong();
        if (info["forkable"].isBool())
            chat.forkable = info["forkable"].toBool();
        if (info["resumable"].isBool()) {
            chat.resumableKnown = true;
            chat.resumable = info["resumable"].toBool();
        }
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
    // Archived direct sessions (local daemon only; remote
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
        if (obj["resumable"].isBool()) {
            chat.resumableKnown = true;
            chat.resumable = obj["resumable"].toBool();
        }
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
    if (host == pendingOpenHost_ ||
        (pendingOpenHost_ == "local" &&
         hostStates_.value("local") == "disconnected" &&
         hostIdIsLocalDuplicate(host, pendingOpenSession_))) {
        for (const auto &chat : chats) {
            if (chat.session == pendingOpenSession_) {
                pendingOpenHost_.clear();
                pendingOpenSession_.clear();
                ChatInfo copy = chat;
                if (pendingOpenStarting_ && copy.status == "stopped")
                    copy.status = "starting";
                pendingOpenStarting_ = false;
                if (pendingOpenSplit_ &&
                    QDateTime::currentMSecsSinceEpoch() <
                        pendingOpenSplitExpiry_)
                    openInSplitTab(copy,
                                   pendingOpenSplitOrientation_,
                                   pendingOpenSplitTargetTabId_);
                else
                    openChat(copy);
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
    // Hub path to this machine displays as 本机， never the
    // node/machine name, matching the local identity.
    if (hostIdIsLocalDuplicate(host, QString()))
        return QStringLiteral("本机");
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
    if (pickerCwdStep_) {
        int h = 2;
        if (pickerCwdLabel_)
            h += pickerCwdLabel_->sizeHint().height();
        if (pickerCwdEdit_)
            h += pickerCwdEdit_->sizeHint().height();
        if (pickerFooter_)
            h += pickerFooter_->sizeHint().height();
        return h;
    }
    int rows = 0;
    if (pickerModel_)
        for (int r = 0; r < pickerModel_->rowCount(); ++r) {
            QString kind = pickerModel_->item(r)
                               ->data(kPickerKindRole)
                               .toString();
            rows += kind == "node" || kind == "group" ? 30
                    : kind == "ask" ? 38
                    : kind == "section" || kind == "subsection" ? 22
                                        : 30;
        }
    int edit = pickerEdit_ ? pickerEdit_->sizeHint().height() : 40;
    int footer =
        pickerFooter_ ? pickerFooter_->sizeHint().height() : 24;
    int maxH = qMax(200, height() - 70);
    return qMin(edit + rows + footer + 2, maxH);
}

bool MainWindow::ensureConnected(const QString &host) {
    if (hostStates_.value(host) == "connected") return true;
    if (localEnabled_ && hostIdIsSelf(host)) {
        // Self node == 本机 while local is on.
        if (hostStates_.value("local") == "connected")
            return true;
        showToast(backend_ == "own"
            ? "自有 daemon 未运行，正在启动，请稍后重试"
            : "本地 Runner 未运行，请打开官方 Runner 后重试");
        return false;
    }
    if (host == "local") {
        showToast(backend_ == "own"
            ? "自有 daemon 未运行，正在启动，请稍后重试"
            : "本地 Runner 未运行，请打开官方 Runner 后重试");
        return false;
    }
    if (hostOnline_.value(host)) {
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
                                   int splitOrientation,
                                   const QString &cwdOverride) {
    create_log::write(QStringLiteral(
        "createCustomAgent host=%1 name=%2").arg(host, agent.name));
    QJsonObject extra;
    // cwdOverride is explicit (cwd step auto-fills the preset;
    // clearing it means host default, not preset again).
    if (!cwdOverride.isEmpty()) extra["cwd"] = cwdOverride;
    if (!agent.model.isEmpty()) extra["model"] = agent.model;
    createAgent(host, agent.runtime, extra, splitOrientation);
}

void MainWindow::createTerminal(const QString &host,
                                const QString &command,
                                int splitOrientation,
                                const QString &cwd,
                                const QString &args,
                                const QString &label) {
    // 本机 + own daemon launches natively via structured
    // program/args/label (cmd /k init.bat); official and
    // remote hosts keep the joined-command injection below
    // exactly (terminal_launch_logic.h).
    const terminal_launch_logic::Plan plan =
        terminal_launch_logic::plan(
            host.toStdString(), backend_.toStdString(),
            command.toStdString(), args.toStdString(),
            label.toStdString());
    create_log::write(QStringLiteral(
        "createTerminal host=%1 command=%2 args=%3 label=%4 "
        "native=%5")
                          .arg(host,
                               command.isEmpty()
                                   ? QStringLiteral("(default)")
                                   : command,
                               args, label,
                               plan.native ? "1" : "0"));
    if (!ensureConnected(host)) {
        create_log::write(QStringLiteral(
            "createTerminal aborted: not connected host=%1")
                              .arg(host));
        return;
    }
    if (plan.native) {
        // No injection for this session. Clear the single
        // pending slot so a stale command from an earlier
        // create cannot be bound to this session when its
        // startShell result lands (same overwrite the
        // default-shell path always did).
        pendingShellCommand_.clear();
        pendingShellSession_.clear();
        pendingShellHost_.clear();
        pendingShellExpiry_ = 0;
    } else {
        // StartShell cannot pick a shell; run the joined
        // command in the new default shell once it opens
        // (cmd/custom script path).
        pendingShellCommand_ =
            QString::fromStdString(plan.pendingCommand);
        pendingShellSession_.clear();
        pendingShellHost_ = host;
        pendingShellExpiry_ =
            QDateTime::currentMSecsSinceEpoch() + 30000;
    }
    create_log::write(QStringLiteral("send createShell host=%1").arg(host));
    queuePendingCreate(host, "startShell", splitOrientation);
    QJsonObject cmd{{"cmd", "createShell"}, {"host", host},
                    {"cols", newSessionCols()},
                    {"rows", newSessionRows()}};
    if (!cwd.isEmpty()) cmd["cwd"] = cwd;
    if (plan.native) {
        cmd["program"] = QString::fromStdString(plan.program);
        if (!plan.args.empty())
            cmd["args"] = QString::fromStdString(plan.args);
        if (!plan.label.empty())
            cmd["label"] = QString::fromStdString(plan.label);
    }
    sendCommand(cmd);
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
        // The 本机 node replaces the delegate self node while
        // local is on: one machine, one group. The account
        // page keeps the self row visible.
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
    // Delegate directory: id is the computer fingerprint and
    // selfId_ is remote_status.fingerprint.
    return host["id"].toString() == selfId_ ||
           host["fingerprint"].toString() == selfId_;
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

bool MainWindow::hostIdIsSelf(const QString &id) const {
    if (id.isEmpty() || id == "local") return false;
    if (!selfId_.isEmpty() && id == selfId_) return true;
    for (const auto &value : hosts_) {
        QJsonObject host = value.toObject();
        if (!hostIsSelf(host)) continue;
        if (host["id"].toString() == id ||
            host["fingerprint"].toString() == id)
            return true;
    }
    return false;
}

bool MainWindow::hostIdIsLocalDuplicate(
        const QString &id, const QString &session) const {
    bool sessionKnownLocally = false;
    if (!session.isEmpty()) {
        // Archived counts too: during an archive race the
        // session may only be in the local archived list
        // while another path still reports it live.
        for (const ChatInfo &chat : chatsByHost_.value("local"))
            if (chat.session == session) {
                sessionKnownLocally = true;
                break;
            }
        if (!sessionKnownLocally)
            for (const ChatInfo &chat :
                 archivedByHost_.value("local"))
                if (chat.session == session) {
                    sessionKnownLocally = true;
                    break;
                }
    }
    bool shares = false;
    for (const auto &value : hosts_) {
        QJsonObject host = value.toObject();
        if (host["id"].toString() == id) {
            shares = hostIsLocalDuplicate(host);
            break;
        }
    }
    return palette_logic::isLocalDuplicateHost(
        localEnabled_, id == "local", hostIdIsSelf(id),
        sessionKnownLocally, shares);
}

QString MainWindow::canonicalHostId(const QString &id,
                                    const QString &session) const {
    return QString::fromStdString(palette_logic::canonicalHostId(
        id.toStdString(),
        hostIdIsLocalDuplicate(id, session)));
}

SessionPane *MainWindow::paneForCanonical(const QString &host,
                                          const QString &session) {
    if (SessionPane *pane = paneFor(host, session)) return pane;
    if (hostIdIsLocalDuplicate(host, session))
        return paneFor("local", session);
    if (host == "local")
        for (auto *tab : tabPages_)
            for (auto *pane : tab->panes)
                if (pane->session == session &&
                    hostIdIsLocalDuplicate(pane->host, session))
                    return pane;
    return nullptr;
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
    // Alt+1..9 jumps tabs and Alt+W closes the tab (boss
    // ruling, so Ctrl+W returns to the VT for delete-word;
    // Alt+W reserved knowingly for close-tab.)
    // Alt alone only: Ctrl+Alt is AltGr on Windows and must
    // reach the terminal/IME untouched, Alt+Shift+digit
    // types symbols, and every other Alt combo (Alt+Enter
    // follow-up in pi, other Alt+letter) still passes
    // through. Only Alt+digit and Alt+W are reserved.
    if ((mods & Qt::AltModifier) &&
        !(mods & (Qt::ControlModifier | Qt::MetaModifier |
                  Qt::ShiftModifier))) {
        if (key->key() >= Qt::Key_1 && key->key() <= Qt::Key_9)
            return Shortcut(ShortcutJumpTab +
                            (key->key() - Qt::Key_1) + 1);
        if (key->key() == Qt::Key_W) return ShortcutCloseTab;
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
    // Ctrl+Shift+Z: restore recently closed tab (boss
    // 2026-12-28). Plain Ctrl+Z still reaches the VT (suspend).
    case Qt::Key_Z: return shift ? ShortcutRestoreTab : ShortcutNone;
    // Ctrl+Shift+X stop / Ctrl+Shift+R resume focused session
    // (official Runner parity, boss 2026-12-29). Plain
    // Ctrl+X / Ctrl+R still reach the VT.
    case Qt::Key_X: return shift ? ShortcutStopSession : ShortcutNone;
    case Qt::Key_R: return shift ? ShortcutResumeSession : ShortcutNone;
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
    case ShortcutRestoreTab:
        if (!key->isAutoRepeat()) restoreClosedTab();
        break;
    case ShortcutStopSession:
        if (!key->isAutoRepeat()) stopFocusedSession();
        break;
    case ShortcutResumeSession:
        if (!key->isAutoRepeat()) resumeFocusedSession();
        break;
    case ShortcutClosePane:
        if (SessionPane *pane = focusedPane())
            if (confirmClosePanes({pane})) {
                recordClosedPane(pane);
                closePane(pane);
            }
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

void MainWindow::selectNode(const QString &hostIn) {
    // Self computer == 本机 while local is on.
    QString host = localEnabled_ && hostIdIsSelf(hostIn)
                       ? QStringLiteral("local") : hostIn;
    QString name = hostNames_.value(host);
    if (!hostOnline_.value(host)) {
        showToast(host == "local"
                      ? (backend_ == "own"
                             ? "自有 daemon 未运行，正在启动"
                             : "本地 Runner 未运行，请打开官方 Runner")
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
    notifyTracker_.markHandled(pane->session.toStdString());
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
            [this, pane] {
                recordClosedPane(pane);
                closePane(pane);
            });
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
            [this, guard](const QByteArray &data,
                          bool userInitiated) {
                if (data.isEmpty() || !guard) return;
                // Stopped session: no live terminal, and its
                // stale controller makes the daemon reject
                // input as controlled elsewhere. User typing
                // resumes it (attach takes control per path)
                // and queues for replay after the snapshot;
                // automatic replies are dropped, never resume.
                // While starting (resume in flight, no
                // snapshot yet) user bytes queue the same way.
                if (guard->status == "stopped" ||
                    (guard->status == "starting" &&
                     !guard->snapshotSeen)) {
                    if (!userInitiated) return;
                    if (guard->pendingResumeInput.size() < 65536)
                        guard->pendingResumeInput += data;
                    if (controller_logic::shouldAutoResumeOnInput(
                            guard->status.toStdString(), true)) {
                        const ChatInfo *found =
                            findChat(guard->host, guard->session);
                        ChatInfo chat = found ? *found : ChatInfo{};
                        if (!found) {
                            chat.host = guard->host;
                            chat.session = guard->session;
                            chat.title = guard->title;
                            chat.status = guard->status;
                            chat.kind =
                                guard->isShell ? "shell" : "chat";
                        }
                        showToast("正在恢复「" + chat.title + "」…");
                        resumeSession(chat);
                        if (guard->status == "stopped")
                            guard->pendingResumeInput.clear();
                    }
                    return;
                }
                sendInput(guard->host, guard->session, data);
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

QString MainWindow::stoppedPlaceholderNote(
        const SessionPane *pane) {
    const auto note = lazy_attach::stoppedNote(
        pane && pane->isShell, pane && pane->resumableKnown,
        pane && pane->resumable);
    if (note == lazy_attach::StoppedNote::Fresh)
        return QStringLiteral(
            "会话已停止，无已保存对话；按任意键将启动全新 "
            "agent 进程，旧内容不会回来。");
    if (note == lazy_attach::StoppedNote::Preserved)
        return QStringLiteral(
            "会话已停止，已保存对话仍在；按任意键恢复并继续。");
    return QStringLiteral("会话已停止，按任意键恢复。");
}

void MainWindow::showPanePlaceholder(SessionPane *pane) {
    switch (lazy_attach::placeholderFor(
                paneInCurrentTab(pane),
                pane->status.toStdString(),
                pane->hadSnapshot)) {
    case lazy_attach::Placeholder::Stopped:
        pane->showPlaceholder(stoppedPlaceholderNote(pane));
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

void MainWindow::maybeAutoTakeControl(SessionPane *pane) {
    if (!pane) return;
    const qint64 now = QDateTime::currentMSecsSinceEpoch();
    if (!controller_logic::shouldAutoTakeControl(
            pane->controllerKind.toStdString(),
            paneInCurrentTab(pane), now, pane->lastAutoTakeMs))
        return;
    pane->lastAutoTakeMs = now;
    sendCommand({{"cmd", "takeControl"},
                 {"host", pane->host},
                 {"session", pane->session},
                 {"cols", pane->term->desiredCols()},
                 {"rows", pane->term->desiredRows()}});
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
        pane->resumableKnown = chat->resumableKnown;
        pane->resumable = chat->resumable;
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

void MainWindow::openChat(const ChatInfo &chatIn) {
    ChatInfo chat = chatIn;
    chat.host = canonicalHostId(chat.host, chat.session);
    create_log::write(QStringLiteral(
        "openChat host=%1 session=%2 status=%3")
                          .arg(chat.host, chat.session.left(8),
                               chat.status));
    if (SessionPane *pane =
            paneForCanonical(chat.host, chat.session)) {
        pane->attachErrorRetries = 0; // manual reopen: fresh budget
        pane->attachRetryAfterMs = 0;
        pane->agentTitle = chat.title;
        pane->title =
            displayTitle(chat.host, chat.session, chat.title);
        pane->status = chat.status;
        pane->resumableKnown = chat.resumableKnown;
        pane->resumable = chat.resumable;
        // Activation attaches (lazy placeholder -> snapshot);
        // attaching before focusing would be refused as a
        // background pane.
        focusPane(pane, true);
        if (chat.status == "stopped")
            showToast("会话已停止，按任意键恢复");
        return;
    }
    if (int(tabPages_.size()) >= tabs_logic::kMaxTabs) {
        showToast(QString("标签已达上限 %1，先关闭一些标签")
                      .arg(tabs_logic::kMaxTabs));
        return;
    }
    SessionPane *pane = makePane(chat.host, chat.session, chat.title);
    pane->status = chat.status;
    pane->resumableKnown = chat.resumableKnown;
    pane->resumable = chat.resumable;
    pane->unread = chat.unread;
    pane->isShell = chat.isShell();
    pane->term->setSuppressBold(pane->isShell);
    pane->term->setPathContext(pane->host == "local", chat.cwd,
                               chat.title, chat.runtime,
                               chat.isShell());
    addTab(pane);
    focusPane(pane, true); // attaches, or stopped placeholder
    if (chat.status == "stopped")
        showToast("会话已停止，按任意键恢复");
}

void MainWindow::openInSplit(const ChatInfo &chatIn, Qt::Orientation orientation) {
    ChatInfo chat = chatIn;
    chat.host = canonicalHostId(chat.host, chat.session);
    TabPage *tab = activeTab();
    if (!tab) { openChat(chat); return; }
    if (SessionPane *pane =
            paneForCanonical(chat.host, chat.session)) {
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
    pane->resumableKnown = chat.resumableKnown;
    pane->resumable = chat.resumable;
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
        pane->resumableKnown = chat->resumableKnown;
        pane->resumable = chat->resumable;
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
    // Name the fork for the agent (pi / Codex / ...), not
    // the daemon/agent default "<source title> (copy)"
    // (boss 2026-12-29). Title travels both paths: local
    // session_fork.title and remote fork.title.
    QString agentName =
        agent_discovery::labelForRuntime(chat.runtime);
    if (agentName.isEmpty()) agentName = chat.title;
    sendCommand({{"cmd", "forkSession"}, {"host", chat.host},
                 {"session", chat.session},
                 {"title", agentName},
                 {"cols", newSessionCols()},
                 {"rows", newSessionRows()}});
    showToast("正在派生「" + chat.title + "」为 " + agentName + "…");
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
    // Boss 2027-01-01: stopping removes the tab item (the
    // session itself is kept and can be reopened/resumed
    // from the session list; Ctrl+Shift+Z restores the tab).
    // In a split only this pane is removed.
    const bool hadPane =
        paneFor(chat.host, chat.session) != nullptr;
    QString text = "停止「" + chat.title +
                   "」？当前运行将被终止" +
                   (hadPane ? "，并关闭其标签" : "") +
                   "；会话保留，可之后恢复。";
    if (chat.isMissionMember())
        text += "\n这是 Mission「" + chat.missionTitle +
                "」的成员，停止可能影响该 Mission。";
    if (!confirmStopArchive(this, "停止会话", text, "停止"))
        return;
    sendCommand({{"cmd", "stopSession"}, {"host", chat.host},
                 {"session", chat.session}});
    // Re-lookup: the confirmation modal pumps events and
    // an overview prune may have removed the pane meanwhile.
    if (SessionPane *pane = paneFor(chat.host, chat.session)) {
        recordClosedPane(pane);
        closePane(pane);
    }
}

void MainWindow::resumeSession(const ChatInfo &chat) {
    if (!ensureConnected(chat.host)) return;
    if (SessionPane *pane = paneFor(chat.host, chat.session)) {
        pane->status = "starting";
        pane->resumeInFlight = true;
        pane->resumableKnown = chat.resumableKnown;
        pane->resumable = chat.resumable;
        pane->clearPlaceholder();
        refreshSessionUi();
    }
    sendCommand({{"cmd", "resumeSession"}, {"host", chat.host},
                 {"session", chat.session},
                 {"cols", newSessionCols()},
                 {"rows", newSessionRows()}});
}

void MainWindow::stopFocusedSession() {
    SessionPane *pane = focusedPane();
    if (!pane) {
        showToast("没有当前会话");
        return;
    }
    const ChatInfo *found = findChat(pane->host, pane->session);
    ChatInfo chat = found ? *found : ChatInfo{};
    if (!found) {
        chat.host = pane->host;
        chat.session = pane->session;
        chat.title = pane->title;
        chat.status = pane->status;
        chat.kind = pane->isShell ? "shell" : "chat";
    }
    if (!actionsFor(chat).stop) {
        showToast("「" + chat.title + "」已停止");
        return;
    }
    stopSession(chat);
}

void MainWindow::resumeFocusedSession() {
    SessionPane *pane = focusedPane();
    if (!pane) {
        showToast("没有当前会话");
        return;
    }
    const ChatInfo *found = findChat(pane->host, pane->session);
    ChatInfo chat = found ? *found : ChatInfo{};
    if (!found) {
        chat.host = pane->host;
        chat.session = pane->session;
        chat.title = pane->title;
        chat.status = pane->status;
        chat.kind = pane->isShell ? "shell" : "chat";
    }
    if (!actionsFor(chat).resume) {
        showToast("「" + chat.title + "」未停止，无需恢复");
        return;
    }
    resumeSession(chat);
}

void MainWindow::restoreArchived(const ChatInfo &chat,
                                 int splitOrientation) {
    if (!ensureConnected(chat.host)) return;
    // Opening an archived session (K panel, palette, context
    // menu, split -- all funnel here) auto-restores it:
    // unarchive, then resume, then open (boss 2026-12-29).
    pendingArchivedHost_ = chat.host;
    pendingArchivedSession_ = chat.session;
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
    // Shortcut hints (boss 2026-12-29): tab-separated, Qt
    // renders them right-aligned like the terminal menu.
    // Ctrl+Shift+X/R act on the FOCUSED session only, so the
    // hint shows only when this chat is the focused pane --
    // a picker/background-tab row must not promise it.
    const bool focusedChat =
        paneFor(chat.host, chat.session) != nullptr &&
        paneFor(chat.host, chat.session) == focusedPane();
    if (actions.resume)
        addDeferredAction(menu, runnerIcon("play.svg"),
                       focusedChat ? "恢复会话\tCtrl+Shift+R"
                                   : "恢复会话",
                       [this, chat] {
            closePicker(false);
            resumeSession(chat);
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
        addDeferredAction(menu,
                       focusedChat ? "停止会话…\tCtrl+Shift+X"
                                   : "停止会话…",
                       [this, chat] {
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
            // Archive shares the stop/archive confirm
            // property (boss 2027-01-02); closing a shell
            // terminal is irreversible (no restore), so it
            // always confirms regardless of that setting.
            const bool confirmed = shell
                ? framelessMessage(this, "关闭终端",
                        "关闭终端「" + chat.title +
                            "」？终端不支持归档，关闭后"
                            "会话结束且不可恢复。",
                        {"关闭终端", "取消"}) == 0
                : confirmStopArchive(this, "归档会话",
                        "归档会话「" + chat.title +
                            "」？归档不是删除，会话将"
                            "移入已归档。",
                        "归档");
            if (confirmed && ensureConnected(chat.host))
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
    for (int i = 1; i < argc; ++i) {
        if (qstrcmp(argv[i], "--daemon") == 0)
            return rq_daemon_main();
        if (qstrcmp(argv[i], "--daemon-stop") == 0)
            return rq_daemon_stop();
    }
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
    // duplicate session fight). The update-restart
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
            // window is worse than a missed focus.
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
    // Delegate-only: no enrollment gate. Local + remote both
    // ride the runnerd pipe. Boss 2026-12-31: if the pipe
    // does not answer, start runnerd from the exe directory /
    // official copy (download is a settings action only).
    window.ensureRunnerdAtStartup();
    window.show();
    rq_init(eventCallback, &window);
    return app.exec();
}
