// MainWindow tabs surface (split from main.cpp v0.23.31).
#include "main_window.h"

void MainWindow::buildTitleBar(QWidget *center) {
    auto *central = new QWidget(this);
    // 1px amber frame around the whole window (brand
    // colour): the central widget paints #d97706 and the
    // layout inset leaves it visible on all four edges.
    // Maximized/fullscreen drops the inset (changeEvent).
    central->setObjectName("mainFrame");
    auto *layout = new QVBoxLayout(central);
    centralLayout_ = layout;
    layout->setContentsMargins(1, 1, 1, 1);
    layout->setSpacing(0);
    auto *bar = new QWidget(central);
    bar->setObjectName("titleBar");
    bar->setFixedHeight(38);
    titleBar_ = bar;
    auto *row = new QHBoxLayout(bar);
    row->setContentsMargins(10, 0, 0, 0);
    row->setSpacing(2);
    auto *brand = new QLabel(bar);
    brand->setPixmap(runnerIcon("brand-mark.svg").pixmap(20, 20));
    brand->setToolTip("Runner");
    row->addWidget(brand);
    row->addSpacing(4);
    titleTabBar_ = new TitleTabBar(bar);
    titleTabBar_->setFixedHeight(38);
    titleTabBar_->activated = [this](int index) {
        if (index >= 0 && index < tabPages_.size())
            tabs_->setCurrentIndex(index);
    };
    titleTabBar_->closeRequested = [this](int index) {
        closeTab(index); // detach only, session keeps running
    };
    titleTabBar_->moved = [this](int from, int to) {
        if (from < 0 || from >= tabPages_.size() || to < 0 ||
            to >= tabPages_.size() || from == to)
            return;
        std::vector<bool> pinned;
        for (auto *t : tabPages_) pinned.push_back(t->pinned);
        to = tab_prefs_logic::clampDropIndex(from, to, pinned);
        if (to == from) return;
        tabPages_.move(from, to);
        QWidget *page = tabs_->widget(from);
        QString text = tabs_->tabText(from);
        QSignalBlocker blocker(tabs_);
        tabs_->removeTab(from);
        tabs_->insertTab(to, page, text);
        tabs_->setCurrentIndex(to);
        refreshTitleTabs();
        saveLayout();
    };
    titleTabBar_->contextMenu = [this](int index,
                                       const QPoint &global) {
        QTimer::singleShot(0, this, [this, index, global] {
            onTabContextMenu(index, global);
        });
    };
    row->addWidget(titleTabBar_, 1);
    // + is fixed here, left of settings, however many tabs
    // overflow the scrolling strip.
    plusButton_ = new TitleBarButton(TitleBarButton::Kind::Tool, bar);
    plusButton_->setObjectName("titlePlusButton");
    plusButton_->setIcon(runnerIcon("plus.svg"));
    plusButton_->setIconSize(QSize(16, 16));
    plusButton_->setFixedSize(36, 38);
    plusButton_->setToolTip("新建会话 (Ctrl+N)");
    plusButton_->setFocusPolicy(Qt::NoFocus);
    connect(plusButton_, &QAbstractButton::clicked, this,
            [this] { showNewPicker(); });
    row->addWidget(plusButton_);
    settingsButton_ =
        new TitleBarButton(TitleBarButton::Kind::Tool, bar);
    settingsButton_->setIcon(runnerIcon("settings.svg"));
    settingsButton_->setIconSize(QSize(16, 16));
    settingsButton_->setFixedSize(36, 38);
    settingsButton_->setToolTip("设置 (Ctrl+,)");
    connect(settingsButton_, &QAbstractButton::clicked, this,
            [this] { openSettings(); });
    row->addWidget(settingsButton_);
    // Ctrl+, via handleShortcut.

    // Windows caption metrics: 46px cells, Segoe MDL2 glyphs.
    auto caption = [bar, row](const QString &glyph,
                              TitleBarButton::Kind kind) {
        auto *btn = new TitleBarButton(kind, bar);
        btn->setGlyph(glyph);
        btn->setFixedSize(46, 38);
        row->addWidget(btn);
        return btn;
    };
    connect(caption(QStringLiteral("\uE921"),
                    TitleBarButton::Kind::Caption),
            &QAbstractButton::clicked, this,
            [this] { showMinimized(); });
    maxButton_ = caption(QStringLiteral("\uE922"),
                         TitleBarButton::Kind::Caption);
    connect(maxButton_, &QAbstractButton::clicked, this, [this] {
        if (isMaximized()) showNormal(); else showMaximized();
    });
    connect(caption(QStringLiteral("\uE8BB"),
                    TitleBarButton::Kind::Close),
            &QAbstractButton::clicked, this, [this] { close(); });

    layout->addWidget(bar);
    // Update banner (hidden until a newer release is found and
    // not dismissed for that version).
    updateBanner_ = new QWidget(central);
    updateBanner_->setObjectName("updateBanner");
    auto *bannerRow = new QHBoxLayout(updateBanner_);
    bannerRow->setContentsMargins(12, 5, 8, 5);
    bannerRow->setSpacing(8);
    updateBannerLabel_ = new QLabel(updateBanner_);
    bannerRow->addWidget(updateBannerLabel_, 1);
    // Label follows the phase (refreshUpdateUi): 下载更新 while
    // merely available, 正在下载… (disabled) during the
    // auto-download, 重启更新 once downloaded + verified.
    updateBannerBtn_ = new QPushButton("下载更新", updateBanner_);
    updateBannerBtn_->setFocusPolicy(Qt::NoFocus);
    connect(updateBannerBtn_, &QPushButton::clicked, this,
            [this] { downloadOrRestartUpdate(); });
    bannerRow->addWidget(updateBannerBtn_);
    auto *bannerNotes = new QPushButton("发行说明", updateBanner_);
    bannerNotes->setFocusPolicy(Qt::NoFocus);
    connect(bannerNotes, &QPushButton::clicked, this, [this] {
        if (!update_.notesUrl.isEmpty())
            QDesktopServices::openUrl(QUrl(update_.notesUrl));
    });
    bannerRow->addWidget(bannerNotes);
    auto *bannerDismiss = new QPushButton("忽略此版本", updateBanner_);
    bannerDismiss->setFocusPolicy(Qt::NoFocus);
    connect(bannerDismiss, &QPushButton::clicked, this, [this] {
        saveSettingChecked("update/dismissedVersion",
                           update_.version);
        // Respect this dismissal for the in-flight/finished
        // download too: completion must not re-show the banner.
        updateDismissedThisDownload_ = true;
        updateBanner_->hide();
    });
    bannerRow->addWidget(bannerDismiss);
    auto *bannerClose = new QPushButton("✕", updateBanner_);
    bannerClose->setFocusPolicy(Qt::NoFocus);
    bannerClose->setToolTip("本次隐藏（下次启动仍会提示）");
    connect(bannerClose, &QPushButton::clicked, updateBanner_,
            &QWidget::hide);
    bannerRow->addWidget(bannerClose);
    updateBanner_->hide();
    layout->addWidget(updateBanner_);
    layout->addWidget(center, 1);
    setCentralWidget(central);
    frameOverlay_ = new FrameOverlay(central);
    frameOverlay_->setGeometry(central->rect());
    frameOverlay_->raise();
    frameOverlay_->show();
}

void MainWindow::restoreLayout() {
    QByteArray geometry =
        QSettings().value("window/geometry").toByteArray();
    if (!geometry.isEmpty()) restoreGeometry(geometry);
}

void MainWindow::saveLayout() {
    if (!layoutRestored_) return; // startup: don't clobber tabs
    QSettings settings;
    settings.setValue("tabs/layout", tabsLayoutJson());
    settings.setValue("window/geometry", saveGeometry());
    if (!syncSettings(settings) && !layoutSaveErrorShown_) {
        layoutSaveErrorShown_ = true;
        showError("窗口/标签布局保存失败，重启后可能丢失。");
    }
}

QColor MainWindow::hostColorFor(const QString &host) {
    if (!hostColorOrderLoaded_) {
        hostColorOrderLoaded_ = true;
        QSettings s;
        for (const QString &id :
             s.value("hosts/colorOrder").toStringList())
            if (!id.isEmpty() && id != "local")
                hostColorOrder_.push_back(id.toStdString());
    }
    size_t before = hostColorOrder_.size();
    for (const auto &value : hosts_) {
        QString id = value.toObject()["id"].toString();
        if (!id.isEmpty())
            title_tabs_logic::assignHostColorIndex(
                hostColorOrder_, id.toStdString());
    }
    int index = title_tabs_logic::assignHostColorIndex(
        hostColorOrder_, host.toStdString());
    if (hostColorOrder_.size() != before) {
        QStringList ids;
        for (const std::string &id : hostColorOrder_)
            ids << QString::fromStdString(id);
        QSettings s;
        s.setValue("hosts/colorOrder", ids);
    }
    return uitheme::hostColor(index);
}

void MainWindow::refreshTitleTabs() {
    if (!titleTabBar_) return;
    QVector<TitleTabInfo> infos;
    for (int i = 0; i < tabPages_.size(); ++i) {
        TabPage *tab = tabPages_[i];
        if (tab->panes.isEmpty()) continue;
        SessionPane *worst = tab->panes.first();
        for (auto *pane : tab->panes)
            if (tabs_logic::statusPriority(
                    pane->status.toStdString(), pane->unread) >
                tabs_logic::statusPriority(
                    worst->status.toStdString(), worst->unread))
                worst = pane;
        SessionPane *focused =
            tab->panes.value(qBound(0, tab->focused,
                                    int(tab->panes.size()) - 1));
        TitleTabInfo info;
        info.title = focused->title;
        if (tab->panes.size() == 2)
            info.title += " | " + tab->panes[1 - tab->focused]->title;
        info.node = hostDisplayName(focused->host);
        info.nodeColor = hostColorFor(focused->host);
        info.color = statusColor(worst->status, worst->unread,
                                 flashOn_);
        info.isShell = focused->isShell;
        info.active = i == tabs_->currentIndex();
        info.bold = worst->unread || worst->status == "needsYou";
        info.pinned = tab->pinned;
        QStringList tips;
        for (auto *pane : tab->panes) {
            // Tooltip carries the full info the tab may
            // elide: full title, type, node, status.
            QString tip = pane->title + "\n" +
                          (pane->isShell ? "终端" : "Agent") +
                          " · " + hostDisplayName(pane->host) +
                          " · " +
                          statusLabel(pane->status, pane->unread);
            if (const ChatInfo *chat =
                    findChat(pane->host, pane->session)) {
                if (chat->isMissionMember()) {
                    tip += "\nMission：" + chat->missionTitle;
                    if (!chat->handle.isEmpty())
                        tip += " · @" + chat->handle;
                    for (const MissionInfo &mission :
                         missionsByHost_.value(pane->host))
                        if (mission.id == chat->missionId)
                            for (const AskInfo &ask : mission.asks)
                                if (ask.from == chat->handle)
                                    tip += "\n待回答：" + ask.prompt;
                }
            }
            if (tab->pinned) tip += "\n已固定";
            QString route = routeTooltip(
                hostRoutes_.value(pane->host),
                hostRouteEndpoints_.value(pane->host));
            if (!route.isEmpty()) tip += "\n" + route;
            tips.append(tip);
        }
        info.tooltip = tips.join("\n");
        infos.append(info);
    }
    titleTabBar_->setTabs(infos);
}

TabPage *MainWindow::activeTab() {
    int i = tabs_ ? tabs_->currentIndex() : -1;
    return i >= 0 && i < tabPages_.size() ? tabPages_[i] : nullptr;
}

void MainWindow::markActiveTabViewed() {
    TabPage *tab = activeTab();
    if (!tab) return;
    for (auto *pane : tab->panes) markPaneViewed(pane, true);
}

bool MainWindow::paneInCurrentTab(SessionPane *pane) {
    return pane && tabs_ &&
           tabIndexOfPane(pane) == tabs_->currentIndex() &&
           tabs_->currentIndex() >= 0;
}

void MainWindow::rebuildTabPage(TabPage *tab, const QList<int> &sizes) {
    auto *layout = static_cast<QVBoxLayout *>(tab->page->layout());
    if (!layout) {
        layout = new QVBoxLayout(tab->page);
        layout->setContentsMargins(0, 0, 0, 0);
        layout->setSpacing(0);
    }
    for (auto *pane : tab->panes) {
        pane->setParent(tab->page);
        pane->show();
    }
    if (tab->splitter) {
        tab->splitter->hide();
        tab->splitter->deleteLater();
        tab->splitter = nullptr;
    }
    while (layout->count() > 0) layout->takeAt(0);
    if (tab->panes.size() == 2) {
        tab->splitter = new QSplitter(tab->orientation, tab->page);
        tab->splitter->setHandleWidth(1);
        tab->splitter->setChildrenCollapsible(false);
        for (auto *pane : tab->panes) tab->splitter->addWidget(pane);
        tab->splitter->setStretchFactor(0, 1);
        tab->splitter->setStretchFactor(1, 1);
        if (sizes.size() == 2 && sizes[0] > 0 && sizes[1] > 0)
            tab->splitter->setSizes(sizes);
        connect(tab->splitter, &QSplitter::splitterMoved, this,
                [this](int, int) { saveLayout(); });
        layout->addWidget(tab->splitter);
    } else if (!tab->panes.isEmpty()) {
        layout->addWidget(tab->panes.first());
    }
    refreshTab(tabPages_.indexOf(tab));
}

void MainWindow::refreshTab(int index) {
    if (index < 0 || index >= tabPages_.size()) return;
    TabPage *tab = tabPages_[index];
    for (auto *pane : tab->panes) {
        pane->refreshHeader(flashOn_);
        pane->setVisualState(tab->panes.size() == 2,
                             tab->panes.indexOf(pane) == tab->focused);
    }
    refreshTitleTabs();
}

void MainWindow::refreshAllTabs() {
    for (int i = 0; i < tabPages_.size(); ++i) refreshTab(i);
}

TabPage *MainWindow::addTab(SessionPane *pane) {
    auto *tab = new TabPage;
    tab->id = nextTabId_++;
    tab->page = new QWidget(tabs_);
    tab->panes.append(pane);
    tab->pinned = sessionPinned(pane->host, pane->session);
    std::vector<bool> existing;
    for (auto *t : tabPages_) existing.push_back(t->pinned);
    int at = tab_prefs_logic::insertIndex(tab->pinned, existing);
    tabPages_.insert(at, tab);
    rebuildTabPage(tab);
    tabs_->insertTab(at, tab->page, pane->title);
    refreshTab(at);
    centerStack_->setCurrentWidget(tabs_);
    return tab;
}

bool MainWindow::sessionPinned(const QString &host,
                   const QString &session) const {
    return tabPrefs_.value(prefKey(host, session))
        .toObject()["pinned"]
        .toBool();
}

QString MainWindow::manualTitle(const QString &host,
                    const QString &session) const {
    return tabPrefs_.value(prefKey(host, session))
        .toObject()["title"]
        .toString();
}

void MainWindow::setManualTitle(const QString &host, const QString &session,
                    const QString &manual) {
    QString value = QString::fromUtf8(
        session_title_logic::manualFromRenameInput(
            manual.toStdString())
            .c_str());
    updatePref(host, session, [value](QJsonObject &pref) {
        if (value.isEmpty())
            pref.remove("title");
        else
            pref["title"] = value;
    });
    if (SessionPane *pane = paneFor(host, session)) {
        pane->title =
            displayTitle(host, session, pane->agentTitle);
        pane->refreshHeader(flashOn_);
        if (!pane->attached) showPanePlaceholder(pane);
    }
    refreshTitleTabs();
    if (picker_) refreshPicker();
    saveLayout();
}

void MainWindow::saveTabPrefs() {
    QSettings settings;
    settings.setValue(
        "tabs/prefs",
        QString::fromUtf8(QJsonDocument(tabPrefs_).toJson(
            QJsonDocument::Compact)));
    if (!syncSettings(settings))
        showError("标签偏好保存失败，重启后可能丢失。");
}

void MainWindow::updatePref(const QString &host, const QString &session,
                const std::function<void(QJsonObject &)> &fn) {
    QJsonObject pref =
        tabPrefs_.value(prefKey(host, session)).toObject();
    fn(pref);
    if (pref.isEmpty())
        tabPrefs_.remove(prefKey(host, session));
    else
        tabPrefs_[prefKey(host, session)] = pref;
    saveTabPrefs();
}

void MainWindow::enforcePinOrder() {
    std::vector<bool> pinned;
    for (auto *t : tabPages_) pinned.push_back(t->pinned);
    auto order = tab_prefs_logic::pinOrder(pinned);
    bool sorted = true;
    for (int i = 0; i < int(order.size()); ++i)
        if (order[i] != i) sorted = false;
    if (sorted) return;
    TabPage *current = activeTab();
    QVector<TabPage *> reordered;
    for (int i : order) reordered.append(tabPages_[i]);
    tabPages_ = reordered;
    QSignalBlocker blocker(tabs_);
    while (tabs_->count() > 0) tabs_->removeTab(0);
    for (auto *t : tabPages_)
        tabs_->addTab(t->page,
                      t->panes.isEmpty() ? QString()
                                         : t->panes.first()->title);
    int at = tabPages_.indexOf(current);
    if (at >= 0) tabs_->setCurrentIndex(at);
    refreshTitleTabs();
}

void MainWindow::setSessionPinned(const QString &host,
                      const QString &session, bool pinned) {
    SessionPane *pane = paneFor(host, session);
    TabPage *tab = nullptr;
    if (pane) {
        int idx = tabIndexOfPane(pane);
        if (idx >= 0) tab = tabPages_[idx];
    }
    if (tab) {
        tab->pinned = pinned;
        for (auto *p : tab->panes)
            updatePref(p->host, p->session,
                       [pinned](QJsonObject &pref) {
                           if (pinned)
                               pref["pinned"] = true;
                           else
                               pref.remove("pinned");
                       });
    } else {
        updatePref(host, session, [pinned](QJsonObject &pref) {
            if (pinned)
                pref["pinned"] = true;
            else
                pref.remove("pinned");
        });
    }
    enforcePinOrder();
    refreshTitleTabs();
    if (picker_) refreshPicker();
    saveLayout();
}

void MainWindow::onTabChanged(int index) {
    if (switchingTabs_ || index < 0 || index >= tabPages_.size())
        return;
    // Coalesce rapid Alt+1/2/3/4 switching (boss crash):
    // defer attach/detach churn one event-loop turn; only
    // the latest switch in a burst runs focusPane, earlier
    // ones are dropped by generation. The tab strip itself
    // already switched visually.
    const int gen = ++tabSwitchGen_;
    create_log::write(QStringLiteral("tabChanged tab=%1 gen=%2")
                          .arg(index)
                          .arg(gen));
    QTimer::singleShot(0, this, [this, index, gen] {
        if (gen != tabSwitchGen_ ||
            index != tabs_->currentIndex() || index < 0 ||
            index >= tabPages_.size())
            return;
        TabPage *tab = tabPages_[index];
        if (!tab->panes.isEmpty())
            focusPane(tab->panes.value(
                          qBound(0, tab->focused,
                                 int(tab->panes.size()) - 1)),
                      true);
    });
}

void MainWindow::cycleTab(int direction) {
    int next = tabs_logic::cycleIndex(tabs_->currentIndex(),
                                      int(tabPages_.size()), direction);
    if (next >= 0) tabs_->setCurrentIndex(next);
}

void MainWindow::cyclePane(int direction) {
    TabPage *tab = activeTab();
    if (!tab || tab->panes.size() < 2) return;
    int next = tabs_logic::cycleIndex(tab->focused,
                                      int(tab->panes.size()), direction);
    focusPane(tab->panes[next], true);
}

void MainWindow::removePaneFromTab(SessionPane *pane, bool deletePane) {
    int index = tabIndexOfPane(pane);
    if (index < 0) return;
    TabPage *tab = tabPages_[index];
    bool wasActive = index == tabs_->currentIndex();
    // Keyboard focus follows to the surviving pane only if it
    // was inside the removed one (closing must not strand it,
    // background pruning must not steal it).
    QWidget *focus = QApplication::focusWidget();
    bool hadFocus = focus && pane->isAncestorOf(focus);
    tab->panes.removeOne(pane);
    if (deletePane) pane->deleteLater();
    if (tab->panes.isEmpty()) {
        int neighbor = tabs_logic::neighborAfterClose(
            index, int(tabPages_.size()));
        tabPages_.removeAt(index);
        tabs_->removeTab(index);
        tab->page->deleteLater();
        delete tab;
        if (tabPages_.isEmpty()) {
            currentHost_.clear();
            currentSession_.clear();
            centerStack_->setCurrentIndex(0);
            refreshTitleTabs();
        } else if (wasActive && neighbor >= 0) {
            // removeTab may already have switched; focusPane
            // re-syncs current session either way.
            TabPage *next = tabPages_[qMin(neighbor,
                                           int(tabPages_.size()) - 1)];
            focusPane(next->panes.value(
                          qBound(0, next->focused,
                                 int(next->panes.size()) - 1)),
                      hadFocus);
        }
    } else {
        tab->focused = qBound(0, tab->focused,
                              int(tab->panes.size()) - 1);
        rebuildTabPage(tab);
        if (wasActive)
            focusPane(tab->panes[tab->focused], hadFocus);
    }
    refreshTitleTabs();
    rebalanceScrollback();
    saveLayout();
}

bool MainWindow::confirmClosePanes(
        const QVector<SessionPane *> &panes) {
    if (!QSettings()
             .value("window/confirmCloseRunning", true)
             .toBool())
        return true;
    QStringList running;
    for (auto *pane : panes)
        if (pane && tabs_logic::needsCloseConfirm(
                        pane->status.toStdString(),
                        pane->isShell))
            running << pane->title;
    if (running.isEmpty()) return true;
    QMessageBox box(this);
    box.setIcon(QMessageBox::Question);
    box.setWindowTitle("关闭标签");
    box.setText(running.size() == 1
                    ? QStringLiteral("「%1」仍在运行，确定关闭标签？")
                          .arg(running.first())
                    : QStringLiteral("%1 个会话仍在运行，确定关闭？")
                          .arg(running.size()));
    box.setInformativeText(
        "关闭仅分离标签，会话在主机上继续运行，可用 Ctrl+Shift+Z 恢复或从会话列表重新打开。");
    if (running.size() > 1)
        box.setDetailedText(running.join("\n"));
    auto *dontAsk = new QCheckBox("不再询问", &box);
    box.setCheckBox(dontAsk);
    QPushButton *closeBtn =
        box.addButton("关闭标签", QMessageBox::AcceptRole);
    box.addButton("取消", QMessageBox::RejectRole);
    box.setDefaultButton(closeBtn);
    box.exec();
    if (box.clickedButton() != closeBtn) return false;
    if (dontAsk->isChecked()) {
        QSettings settings;
        settings.setValue("window/confirmCloseRunning", false);
        syncSettings(settings);
    }
    return true;
}

static tabs_logic::ClosedPane closedPaneOf(SessionPane *pane) {
    tabs_logic::ClosedPane out;
    out.host = pane->host.toStdString();
    out.session = pane->session.toStdString();
    out.title = pane->agentTitle.toStdString();
    out.status = pane->status.toStdString();
    out.isShell = pane->isShell;
    out.unread = pane->unread;
    return out;
}

void MainWindow::recordClosedTab(TabPage *tab, int index) {
    tabs_logic::ClosedTab closed;
    for (auto *pane : tab->panes)
        closed.panes.push_back(closedPaneOf(pane));
    closed.vertical = tab->orientation == Qt::Vertical;
    closed.focused = tab->focused;
    closed.pinned = tab->pinned;
    closed.index = index;
    if (tab->splitter)
        for (int s : tab->splitter->sizes())
            closed.sizes.push_back(s);
    tabs_logic::pushClosedTab(closedTabs_, std::move(closed));
}

void MainWindow::recordClosedPane(SessionPane *pane) {
    if (!pane) return;
    tabs_logic::ClosedTab closed;
    closed.panes.push_back(closedPaneOf(pane));
    closed.index = qMax(0, tabIndexOfPane(pane));
    tabs_logic::pushClosedTab(closedTabs_, std::move(closed));
}

void MainWindow::restoreClosedTab() {
    if (closedTabs_.empty()) {
        showToast("没有最近关闭的标签");
        return;
    }
    if (int(tabPages_.size()) >= tabs_logic::kMaxTabs) {
        showToast(QString("标签已达上限 %1，先关闭一些标签")
                      .arg(tabs_logic::kMaxTabs));
        return; // entry kept for a later press
    }
    tabs_logic::ClosedTab closed = closedTabs_.back();
    std::vector<tabs_logic::PaneRef> open;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            open.push_back({pane->host.toStdString(),
                            pane->session.toStdString()});
    auto panes = tabs_logic::restorablePanes(closed, open);
    closedTabs_.pop_back();
    if (panes.empty()) {
        // Reopened by hand meanwhile: just focus it.
        if (!closed.panes.empty())
            if (SessionPane *pane = paneFor(
                    QString::fromStdString(closed.panes[0].host),
                    QString::fromStdString(
                        closed.panes[0].session)))
                focusPane(pane, true);
        return;
    }
    TabPage *tab = nullptr;
    QVector<SessionPane *> made;
    for (const auto &ref : panes) {
        QString host = QString::fromStdString(ref.host);
        QString session = QString::fromStdString(ref.session);
        // Fresh overview data wins over the close-time copy
        // (title/status/cwd may have moved on); the copy is
        // the fallback for offline / not-yet-synced hosts.
        ChatInfo chat;
        bool known = false;
        if (const ChatInfo *found = findChat(host, session)) {
            chat = *found; // copy before any event-loop turn
            known = true;
        }
        QString title = known ? chat.title
                              : QString::fromStdString(ref.title);
        if (title.isEmpty()) title = session.left(8);
        SessionPane *pane = makePane(host, session, title);
        pane->status = known ? chat.status
                             : QString::fromStdString(ref.status);
        pane->unread = known ? chat.unread : ref.unread;
        pane->isShell = known ? chat.isShell() : ref.isShell;
        pane->term->setSuppressBold(pane->isShell);
        if (known)
            pane->term->setPathContext(host == "local", chat.cwd,
                                       chat.title, chat.runtime,
                                       chat.isShell());
        pane->showPlaceholder(lazyPlaceholderNote());
        made.append(pane);
        if (!tab)
            tab = addTab(pane);
        else
            tab->panes.append(pane);
    }
    tab->pinned = closed.pinned;
    tab->orientation =
        closed.vertical ? Qt::Vertical : Qt::Horizontal;
    tab->focused = tabs_logic::clampIndex(
        closed.focused, int(made.size()));
    QList<int> sizes;
    for (int s : closed.sizes) sizes.append(s);
    rebuildTabPage(tab, sizes);
    // Back to its old position, inside its pin partition.
    int pinnedCount = 0;
    for (auto *t : tabPages_)
        if (t->pinned) ++pinnedCount;
    int lo = tab->pinned ? 0 : pinnedCount;
    int hi = tab->pinned ? pinnedCount - 1
                         : int(tabPages_.size()) - 1;
    int at = qBound(lo, closed.index, qMax(lo, hi));
    int from = int(tabPages_.indexOf(tab));
    if (from >= 0 && at != from) {
        tabPages_.move(from, at);
        QWidget *page = tabs_->widget(from);
        QString text = tabs_->tabText(from);
        QSignalBlocker blocker(tabs_);
        tabs_->removeTab(from);
        tabs_->insertTab(at, page, text);
    }
    refreshTitleTabs();
    focusPane(made[tab->focused], true); // attaches snapshot
    if (made[tab->focused]->status == "stopped")
        showToast("会话已停止，按任意键恢复");
    saveLayout();
}

void MainWindow::closeTab(int index) {
    if (index < 0 || index >= tabPages_.size()) return;
    // Copy: closePane mutates tabPages_ and may delete the tab.
    QVector<SessionPane *> panes = tabPages_[index]->panes;
    if (!confirmClosePanes(panes)) return;
    recordClosedTab(tabPages_[index], index);
    for (auto *pane : panes) closePane(pane);
}

void MainWindow::closeOtherTabs(int keep) {
    QVector<SessionPane *> panes;
    for (int i = 0; i < tabPages_.size(); ++i)
        if (i != keep) panes += tabPages_[i]->panes;
    if (!confirmClosePanes(panes)) return;
    // Record in tab order: Ctrl+Shift+Z then restores the
    // rightmost closed tab first, walking left per press.
    for (int i = 0; i < tabPages_.size(); ++i)
        if (i != keep) recordClosedTab(tabPages_[i], i);
    for (auto *pane : panes) closePane(pane);
}

void MainWindow::unsplitTab(int index) {
    if (index < 0 || index >= tabPages_.size()) return;
    TabPage *tab = tabPages_[index];
    if (tab->panes.size() < 2) return;
    SessionPane *pane = tab->panes[1 - tab->focused];
    if (!confirmClosePanes({pane})) return;
    recordClosedPane(pane); // restores as its own tab
    closePane(pane);
}

void MainWindow::onTabContextMenu(int index, const QPoint &global) {
    if (index < 0 || index >= tabPages_.size()) return;
    // No setCurrentIndex: right-clicking a background tab
    // must not switch to it (that cleared its unread).
    // Split actions act on the current tab, so only offer
    // them when the menu tab IS current (below).
    QMenu menu(this);
    TabPage *tab = tabPages_[index];
    SessionPane *pane = tab->panes.value(
        qBound(0, tab->focused, int(tab->panes.size()) - 1));
    const ChatInfo *found =
        pane ? findChat(pane->host, pane->session) : nullptr;
    if (found) {
        addSessionActions(menu, *found, false);
        menu.addSeparator();
    }
    if (index == tabs_->currentIndex()) {
        addDeferredAction(menu, "向右分屏…\tCtrl+Shift+\\",
                       [this] { splitCurrentWithChooser(Qt::Horizontal); });
        addDeferredAction(menu, "向下分屏…\tCtrl+Shift+-",
                       [this] { splitCurrentWithChooser(Qt::Vertical); });
    }
    if (tab->panes.size() == 2)
        addDeferredAction(menu, "取消分屏（保留聚焦分屏）",
                       [this, index] { unsplitTab(index); });
    menu.addSeparator();
    addDeferredAction(menu, "关闭标签\tAlt+W",
                   [this, index] { closeTab(index); });
    if (tabPages_.size() > 1)
        addDeferredAction(menu, "关闭其他标签",
                          [this, index] { closeOtherTabs(index); });
    if (!closedTabs_.empty())
        addDeferredAction(menu, "恢复最近关闭的标签\tCtrl+Shift+Z",
                          [this] { restoreClosedTab(); });
    execMenu(menu, global);
}

QString MainWindow::tabsLayoutJson() {
    QJsonArray tabs;
    for (auto *tab : tabPages_) {
        QJsonArray panes;
        for (auto *pane : tab->panes)
            panes.append(QJsonObject{{"host", pane->host},
                                     {"session", pane->session},
                                     {"title", pane->title}});
        QJsonObject entry{{"vertical",
                           tab->orientation == Qt::Vertical},
                          {"focused", tab->focused},
                          {"pinned", tab->pinned},
                          {"panes", panes}};
        if (tab->splitter) {
            QJsonArray sizes;
            for (int s : tab->splitter->sizes()) sizes.append(s);
            entry["sizes"] = sizes;
        }
        tabs.append(entry);
    }
    QJsonObject root{{"version", 1},
                     {"active", tabs_ ? tabs_->currentIndex() : -1},
                     {"tabs", tabs}};
    return QString::fromUtf8(
        QJsonDocument(root).toJson(QJsonDocument::Compact));
}

void MainWindow::restoreTabs() {
    if (!QSettings().value("window/restoreTabs", true).toBool())
        return;
    QJsonObject root = QJsonDocument::fromJson(
        QSettings().value("tabs/layout").toString().toUtf8()).object();
    std::vector<tabs_logic::TabLayout> wanted;
    QVector<QList<int>> wantedSizes;
    for (const auto &v : root["tabs"].toArray()) {
        QJsonObject entry = v.toObject();
        tabs_logic::TabLayout layout;
        layout.vertical = entry["vertical"].toBool();
        layout.focused = entry["focused"].toInt();
        for (const auto &p : entry["panes"].toArray()) {
            QJsonObject pane = p.toObject();
            layout.panes.push_back(
                {pane["host"].toString().toStdString(),
                 pane["session"].toString().toStdString()});
        }
        wanted.push_back(layout);
        QList<int> sizes;
        for (const auto &s : entry["sizes"].toArray())
            sizes.append(s.toInt());
        wantedSizes.append(sizes);
    }
    // Titles are cosmetic until the overview lands; keep the
    // persisted ones by (host, session).
    QMap<QString, QString> titles;
    for (const auto &v : root["tabs"].toArray())
        for (const auto &p : v.toObject()["panes"].toArray()) {
            QJsonObject pane = p.toObject();
            titles[pane["host"].toString() + "|" +
                   pane["session"].toString()] =
                pane["title"].toString();
        }
    auto clean = tabs_logic::sanitize(wanted);
    for (int i = 0; i < int(clean.size()); ++i) {
        TabPage *tab = nullptr;
        for (const auto &ref : clean[i].panes) {
            QString host = QString::fromStdString(ref.host);
            QString session = QString::fromStdString(ref.session);
            QString title = titles.value(host + "|" + session);
            if (title.isEmpty()) title = session.left(8);
            SessionPane *pane = makePane(host, session, title);
            pane->showPlaceholder(lazyPlaceholderNote());
            if (!tab) {
                tab = addTab(pane);
            } else {
                tab->panes.append(pane);
            }
        }
        if (!tab) continue;
        // Layout carries pin as a fallback; prefs
        // (tabs/prefs) win when present.
        QJsonArray layoutTabs = root["tabs"].toArray();
        QJsonObject entry = i < layoutTabs.size()
                                ? layoutTabs.at(i).toObject()
                                : QJsonObject();
        if (entry["pinned"].toBool() && !tab->pinned) {
            tab->pinned = true;
            for (auto *pane : tab->panes)
                if (!sessionPinned(pane->host, pane->session))
                    updatePref(pane->host, pane->session,
                               [](QJsonObject &pref) {
                                   pref["pinned"] = true;
                               });
        }
        tab->orientation = clean[i].vertical ? Qt::Vertical
                                             : Qt::Horizontal;
        tab->focused = clean[i].focused;
        rebuildTabPage(tab, wantedSizes.value(i));
    }
    if (tabPages_.isEmpty()) return;
    enforcePinOrder();
    int active = tabs_logic::clampIndex(root["active"].toInt(),
                                        int(tabPages_.size()));
    TabPage *tab = tabPages_[active];
    // layoutRestored_ is still false: focusPane's saveLayout
    // is a no-op here, so restore never rewrites itself.
    focusPane(tab->panes.value(qBound(0, tab->focused,
                                      int(tab->panes.size()) - 1)),
              false);
}
