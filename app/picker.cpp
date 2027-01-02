// MainWindow picker surface (split from main.cpp v0.23.31).
#include "main_window.h"
#include "cwd_logic.h"
#include <algorithm>

void MainWindow::showPicker(bool split, Qt::Orientation orientation,
                            PickerMode mode) {
    if (picker_) {
        bool same = pickerSplit_ == split && pickerMode_ == mode;
        closePicker(true);
        if (same) return; // toggle same panel
    }
    pickerMode_ = mode;
    pickerSplit_ = split;
    // Opening H/K/+ re-fetches the delegate directory, like
    // the official refresh button: a first fetch that landed
    // while the hub list was transiently self-only otherwise
    // sticks until a remote/status change (boss 2026-12-31).
    // Daemon caches the hub list 5s, bounding the cost.
    sendCommand({{"cmd", "refreshNodes"}});
    pickerSplitOrientation_ = orientation;
    if (overlay_) closeOverlay(false);
    // Child overlay, not Qt::Popup: a popup top-level kept
    // the Windows IME context on the main window, so
    // composition/commit went to the terminal underneath
    // while the search box had keyboard focus.
    auto *frame = new QFrame(this);
    picker_ = frame;
    frame->setObjectName("pickerPopup");
    frame->setAttribute(Qt::WA_DeleteOnClose);
    frame->setFocusPolicy(Qt::NoFocus);
    auto *layout = new QVBoxLayout(frame);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    pickerEdit_ = new QLineEdit(frame);
    pickerEdit_->setObjectName("pickerEdit");
    pickerEdit_->setAttribute(Qt::WA_InputMethodEnabled,
                              true);
    pickerEdit_->setPlaceholderText(
        mode == PickerNew ? "搜索要新建的智能体 / 终端…"
        : split           ? "搜索会话（分屏，@节点 过滤）…"
                          : "搜索会话（@节点 过滤，+节点 新建，如 pi @HP / +HP pi）…");
    pickerEdit_->setClearButtonEnabled(true);
    layout->addWidget(pickerEdit_);
    // Step-2 cwd row, hidden until an agent/terminal is
    // chosen (compact picker, boss 2026-12-29). Built always:
    // the node-row + menu in the sessions picker lands here too.
    pickerCwdStep_ = false;
    pickerCwdLabel_ = new QLabel(frame);
    pickerCwdLabel_->setObjectName("pickerFooter");
    pickerCwdLabel_->hide();
    layout->addWidget(pickerCwdLabel_);
    pickerCwdEdit_ = new QLineEdit(frame);
    pickerCwdEdit_->setObjectName("pickerEdit");
    pickerCwdEdit_->setAttribute(
        Qt::WA_InputMethodEnabled, true);
    pickerCwdEdit_->setPlaceholderText(
        "工作目录（目标节点上的路径，留空默认）");
    pickerCwdEdit_->setClearButtonEnabled(true);
    pickerCwdEdit_->hide();
    layout->addWidget(pickerCwdEdit_);
    pickerModel_ = new QStandardItemModel(frame);
    pickerList_ = new QListView(frame);
    pickerList_->setObjectName("pickerList");
    pickerList_->setModel(pickerModel_);
    auto *delegate = new PickerDelegate(pickerList_);
    delegate->flashOn = flashOn_;
    pickerList_->setItemDelegate(delegate);
    pickerList_->setFocusPolicy(Qt::NoFocus);
    pickerList_->setMouseTracking(true);
    pickerList_->setSelectionMode(
        QAbstractItemView::SingleSelection);
    pickerList_->setHorizontalScrollBarPolicy(
        Qt::ScrollBarAlwaysOff);
    pickerList_->setContextMenuPolicy(Qt::CustomContextMenu);
    layout->addWidget(pickerList_);
    pickerFooter_ = new QLabel(frame);
    pickerFooter_->setObjectName("pickerFooter");
    pickerFooter_->setText(
        mode == PickerNew
            ? "↑↓ 选择 · Enter 下一步（目录）· Esc 关闭"
        : split ? "↑↓ 选择 · Enter 移入分屏 · 节点行 + 新建并分屏 · Esc 关闭"
                : "↑↓ 选择 · Enter 打开 · 右键会话操作 · 节点行 + 新建 · Esc 关闭");
    layout->addWidget(pickerFooter_);
    connect(pickerEdit_, &QLineEdit::textChanged, this,
            [this] { refreshPicker(); });
    connect(pickerList_, &QListView::clicked, this,
            [this](const QModelIndex &idx) {
                QRect row = pickerList_->visualRect(idx);
                QPoint pos = pickerList_->viewport()->mapFromGlobal(
                    QCursor::pos());
                bool plus = idx.data(kPickerKindRole).toString() ==
                                "node" &&
                            PickerDelegate::plusRect(row).contains(pos);
                activatePickerRow(idx, plus);
            });
    connect(pickerList_, &QAbstractItemView::entered, this,
            [this](const QModelIndex &idx) {
                pickerList_->setCurrentIndex(idx);
                pickerList_->viewport()->update();
            });
    connect(pickerList_, &QWidget::customContextMenuRequested,
            this, [this](const QPoint &pos) {
                QModelIndex idx = pickerList_->indexAt(pos);
                if (!idx.isValid()) return;
                QString kind =
                    idx.data(kPickerKindRole).toString();
                QString host =
                    idx.data(kPickerHostRole).toString();
                const ChatInfo *chat = nullptr;
                if (kind == "chat") {
                    chat = findChat(
                        host,
                        idx.data(kPickerSessionRole).toString());
                    if (!chat)
                        chat = findArchived(
                            host,
                            idx.data(kPickerSessionRole).toString());
                } else if (kind == "mission" || kind == "ask") {
                    chat = missionOpenTarget(
                        host,
                        idx.data(kPickerMissionRole).toString(),
                        idx.data(kPickerAskRole).toString());
                }
                if (chat) {
                    ChatInfo copy = *chat;
                    QPoint global =
                        pickerList_->viewport()->mapToGlobal(pos);
                    // Defer past this signal stack: the menu's
                    // nested loop must not run under the list.
                    QTimer::singleShot(0, this, [this, copy, global] {
                        showSessionContextMenu(copy, global);
                    });
                }
            });
    connect(frame, &QObject::destroyed, this, [this, frame] {
        if (picker_ != frame) return;
        picker_ = nullptr;
        pickerEdit_ = nullptr;
        pickerCwdLabel_ = nullptr;
        pickerCwdEdit_ = nullptr;
        pickerCwdStep_ = false;
        pickerList_ = nullptr;
        pickerModel_ = nullptr;
        pickerFooter_ = nullptr;
        QTimer::singleShot(0, this, [this] {
            if (picker_ || overlay_ ||
                QApplication::activeModalWidget())
                return;
            QWidget *focus = QApplication::focusWidget();
            if ((!focus || focus == this) && focusedPane())
                focusedPane()->term->setFocus();
        });
    });
    refreshPicker();
    // K shares H/P panel geometry (640 wide, centred,
    // top 56; boss 2026-12-29); new-session (+ / Ctrl+N)
    // and split pickers stay compact/anchored.
    bool centred = mode == PickerSessions && !split;
    int width = centred
        ? palette_logic::panelWidthFor(this->width())
        : qBound(340, mode == PickerNew ? 380 : 430,
                 qMax(340, this->width() - 24));
    frame->resize(width, pickerHeight());
    QPoint anchor = plusButton_
        ? plusButton_->mapTo(
              this, QPoint(plusButton_->width(),
                           plusButton_->height()))
        : QPoint(this->width(), 38);
    int x = centred ? palette_logic::panelXFor(this->width())
                    : qMax(0, anchor.x() - width);
    frame->move(x, centred ? palette_logic::kPanelTop
                           : anchor.y());
    setTerminalImeSuspended(true);
    frame->show();
    frame->raise();
    pickerEdit_->setFocus(Qt::OtherFocusReason);
    QGuiApplication::inputMethod()->update(
        Qt::ImCursorRectangle);
}

void MainWindow::closePicker(bool restoreFocus) {
    pickerSplit_ = false;
    if (!picker_) return;
    if (!overlay_) setTerminalImeSuspended(false);
    QFrame *frame = picker_;
    picker_ = nullptr;
    pickerEdit_ = nullptr;
    pickerCwdLabel_ = nullptr;
    pickerCwdEdit_ = nullptr;
    pickerCwdStep_ = false;
    pickerList_ = nullptr;
    pickerModel_ = nullptr;
    pickerFooter_ = nullptr;
    frame->close();
    if (restoreFocus && focusedPane() &&
        !QApplication::activeModalWidget())
        focusedPane()->term->setFocus();
}

void MainWindow::refreshPicker() {
    if (!pickerModel_ || !pickerList_) return;
    if (pickerCwdStep_) return; // overview ticks keep step 2
    if (pickerMode_ == PickerNew) {
        refreshNewPicker();
        return;
    }
    QString query = pickerEdit_ ? pickerEdit_->text().trimmed()
                                : QString();
    // Preserve selection across rebuilds (status ticks).
    QString selKey;
    QModelIndex cur = pickerList_->currentIndex();
    if (cur.isValid())
        selKey = cur.data(kPickerKindRole).toString() + "|" +
                 cur.data(kPickerHostRole).toString() + "|" +
                 cur.data(kPickerSessionRole).toString() + "|" +
                 cur.data(kPickerMissionRole).toString() + "|" +
                 cur.data(kPickerAskRole).toString() + "|" +
                 QString::number(cur.data(kPickerOpenGroupRole).toBool()) +
                 "|" + cur.data(kPickerSectionRole).toString();
    pickerModel_->clear();
    // @node terms filter by node, other terms by session
    // text, any order (boss 2027-01-01).
    picker_logic::Filter filter =
        picker_logic::parseFilter(query.toStdString());
    auto termsMatch = [](const std::vector<std::string> &terms,
                         const QString &hay) {
        for (const std::string &t : terms)
            if (!hay.contains(QString::fromStdString(t),
                              Qt::CaseInsensitive))
                return false;
        return true;
    };
    auto nodeOk = [&](const QString &node) {
        return termsMatch(filter.nodeTerms, node);
    };
    auto matches = [&](const QString &hay) {
        return termsMatch(filter.textTerms, hay);
    };
    auto chatHay = [this](const ChatInfo &chat, const QString &node) {
        // Stopped rows fold away by default, so the status
        // word itself must be searchable (like 已归档 below).
        return chat.title + " " +
               displayTitle(chat.host, chat.session, chat.title) +
               " " + chat.project + " " + chat.cwd +
               " " + chat.runtime + " " + chat.missionTitle +
               " @" + chat.handle + " " + node +
               (chat.status == "stopped"
                    ? QStringLiteral(" 已停止 stopped")
                    : QString());
    };
    int sessionCount = 0;
    bool firstNode = true;
    // +node syntax (boss 2027-01-01): create rows for the
    // named node(s) at the top of the K panel; text terms
    // filter agent/terminal, e.g. "+HP pi", "cmd +HP".
    if (!filter.createTerms.empty()) {
        struct CreateRow { QString host, name, type, payload, label, icon; };
        QVector<CreateRow> rows;
        for (const QJsonObject &host : orderedHosts()) {
            QString id = host["id"].toString();
            QString name = host["name"].toString();
            bool self = hostIsSelf(host);
            if (self && id != "local") continue;
            if (!(host["online"].toBool() || self)) continue;
            if (!termsMatch(filter.createTerms, name)) continue;
            if (!nodeOk(name)) continue;
            for (const auto &d : agentsForHost(id))
                rows.append({id, name, "agent", d.spec.runtime,
                             d.spec.label, "bot.svg"});
            rows.append({id, name, "terminal", "",
                         QStringLiteral("主机默认 shell"),
                         "terminal.svg"});
            rows.append({id, name, "terminal", "cmd", "cmd",
                         "terminal.svg"});
        }
        QVector<CreateRow> shown;
        for (const auto &r : rows)
            if (matches(r.label + " " + r.payload + " 新建 new"))
                shown.append(r);
        if (!shown.isEmpty()) {
            auto *header = new QStandardItem(QStringLiteral("新建"));
            header->setData("group", kPickerKindRole);
            header->setData(true, kPickerOnlineRole);
            header->setData(int(shown.size()), kPickerCountRole);
            header->setData(true, kPickerFirstNodeRole);
            header->setEditable(false);
            pickerModel_->appendRow(header);
            firstNode = false;
            for (const auto &r : shown) {
                auto *row = new QStandardItem(
                    QIcon(tintedPixmap(r.icon.toUtf8().constData(),
                                       uitheme::amber(), 36, 2.75)),
                    r.label);
                row->setData("new", kPickerKindRole);
                row->setData(r.host, kPickerHostRole);
                row->setData(r.payload, kPickerSessionRole);
                row->setData(r.type, kPickerMissionRole);
                row->setData(r.name, kPickerHintRole);
                row->setToolTip(QStringLiteral("在 %1 新建 %2")
                                    .arg(r.name, r.label));
                row->setEditable(false);
                pickerModel_->appendRow(row);
            }
        }
    }
    auto addChatRow = [&](const ChatInfo &chat, const QString &nodeName,
                          const QString &hintOverride = QString(),
                          bool inOpenGroup = false) {
        ++sessionCount;
        bool open = paneFor(chat.host, chat.session) != nullptr;
        QColor color =
            statusColor(chat.status, chat.unread, flashOn_);
        QString label = displayTitle(chat.host, chat.session,
                                     chat.title);
        if (chat.isMissionMember() && !chat.handle.isEmpty() &&
            !label.contains(chat.handle))
            label = "@" + chat.handle + " · " + label;
        auto *row = new QStandardItem(
            QIcon(tintedPixmap(
                chat.isShell() ? "terminal.svg" : "bot.svg",
                color, 36, 2.75)),
            label);
        row->setData("chat", kPickerKindRole);
        row->setData(chat.host, kPickerHostRole);
        row->setData(chat.session, kPickerSessionRole);
        row->setData(chat.missionId, kPickerMissionRole);
        row->setData(open, kPickerOpenRole);
        row->setData(inOpenGroup, kPickerOpenGroupRole);
        row->setData(sessionPinned(chat.host, chat.session),
                     kPickerPinnedRole);
        if (!hintOverride.isEmpty())
            row->setData(hintOverride, kPickerHintRole);
        else if (chat.archived)
            row->setData(QStringLiteral("已归档"),
                         kPickerHintRole);
        QStringList tipParts{nodeName,
                             statusLabel(chat.status,
                                         chat.unread)};
        if (chat.isMissionMember())
            tipParts << "Mission：" + chat.missionTitle +
                            (chat.handle.isEmpty()
                                 ? QString()
                                 : " · @" + chat.handle);
        if (!chat.project.isEmpty()) tipParts << chat.project;
        if (!chat.cwd.isEmpty()) tipParts << chat.cwd;
        row->setToolTip(tipParts.join(" · "));
        row->setEditable(false);
        pickerModel_->appendRow(row);
    };
    // Collapsed section under a node （已停止 / 已归档）: the
    // header row toggles expansion per host, and searching
    // always shows matching rows (collapsedRowsVisible).
    auto addCollapsedSection =
        [&](const QString &id, const QString &nodeName,
            const QString &section, const QString &label,
            const QVector<ChatInfo> &rows,
            const QSet<QString> &expandedHosts,
            const QString &tip) {
            if (rows.isEmpty()) return;
            bool searching = !query.isEmpty();
            bool expanded = picker_logic::collapsedRowsVisible(
                expandedHosts.contains(id), searching);
            auto *header = new QStandardItem(
                QStringLiteral("%1 %2（%3）")
                    .arg(expanded ? QStringLiteral("▾")
                                  : QStringLiteral("▸"),
                         label)
                    .arg(rows.size()));
            header->setData("section", kPickerKindRole);
            header->setData(id, kPickerHostRole);
            header->setData(section, kPickerSectionRole);
            header->setData(searching
                                ? QStringLiteral("搜索结果")
                                : expanded
                                      ? QStringLiteral("点击折叠")
                                      : QStringLiteral("点击展开"),
                            kPickerHintRole);
            header->setToolTip(tip);
            header->setEditable(false);
            pickerModel_->appendRow(header);
            if (expanded)
                for (const ChatInfo &chat : rows)
                    addChatRow(chat, nodeName);
        };
    // 已打开 group (boss 2026-12-26): every open pane, tab
    // order, above the node groups; rows repeat under their
    // node below. Hint carries the node name here.
    {
        QVector<QPair<ChatInfo, QString>> openRows;
        QSet<QString> seen;
        for (auto *tab : tabPages_)
            for (auto *pane : tab->panes) {
                QString key = pane->host + "|" + pane->session;
                if (seen.contains(key)) continue;
                seen.insert(key);
                QString nodeName = hostDisplayName(pane->host);
                ChatInfo chat;
                if (const ChatInfo *found =
                        findChat(pane->host, pane->session))
                    chat = *found;
                else {
                    chat.host = pane->host;
                    chat.session = pane->session;
                    chat.title = pane->title;
                    chat.status = pane->status;
                    chat.kind = pane->isShell ? "shell" : "agent";
                    chat.unread = pane->unread;
                }
                if (nodeOk(nodeName) &&
                    matches(chatHay(chat, nodeName) + " 已打开"))
                    openRows.append({chat, nodeName});
            }
        if (!openRows.isEmpty()) {
            auto *header = new QStandardItem(QStringLiteral("已打开"));
            header->setData("group", kPickerKindRole);
            header->setData(true, kPickerOnlineRole);
            header->setData(int(openRows.size()), kPickerCountRole);
            header->setData(true, kPickerFirstNodeRole);
            header->setEditable(false);
            pickerModel_->appendRow(header);
            firstNode = false;
            for (const auto &entry : openRows)
                addChatRow(entry.first, entry.second, entry.second, true);
        }
    }
    for (const QJsonObject &host : orderedHosts()) {
        QString id = host["id"].toString();
        QString name = host["name"].toString();
        bool self = hostIsSelf(host);
        bool online = host["online"].toBool() || self;
        QVector<ChatInfo> sessions = sessionsOf(id);
        QVector<MissionInfo> missions = missionsByHost_.value(id);
        QVector<ChatInfo> archived = archivedByHost_.value(id);
        // Node passes @terms; with no text terms every
        // session of a passing node shows (plain node search
        // and "@node" alone behave the same).
        bool nodeMatches = nodeOk(name) && filter.textTerms.empty();
        // Decide visibility per group first so an empty node
        // header never appears under a search.
        QVector<ChatInfo> direct;
        for (const ChatInfo &chat : sessions)
            if (!chat.isMissionMember() &&
                nodeOk(name) && (nodeMatches || matches(chatHay(chat, name))))
                direct.append(chat);
        struct MissionRows {
            MissionInfo mission;
            QVector<ChatInfo> members;
            QVector<AskInfo> asks;
        };
        QVector<MissionRows> missionRows;
        for (const MissionInfo &mission : missions) {
            MissionRows rows;
            rows.mission = mission;
            bool missionMatches =
                nodeOk(name) && (nodeMatches || matches(mission.title + " " +
                                       mission.crew + " " + name));
            for (const QString &sid : mission.memberSessions)
                for (const ChatInfo &chat : sessions)
                    if (chat.session == sid && nodeOk(name) &&
                        (missionMatches ||
                         matches(chatHay(chat, name))))
                        rows.members.append(chat);
            for (const AskInfo &ask : mission.asks)
                if (nodeOk(name) && (missionMatches ||
                    matches(ask.prompt + " @" + ask.from + " " +
                            mission.title)))
                    rows.asks.append(ask);
            if (!rows.members.isEmpty() || !rows.asks.isEmpty() ||
                (query.isEmpty() && !mission.memberSessions.isEmpty()))
                missionRows.append(rows);
        }
        QVector<ChatInfo> shownArchived;
        for (const ChatInfo &chat : archived)
            if (nodeOk(name) && (nodeMatches || matches(chatHay(chat, name) +
                                       " 已归档 archived"))) 
                shownArchived.append(chat);
        if (!query.isEmpty() && direct.isEmpty() &&
            missionRows.isEmpty() && shownArchived.isEmpty() &&
            !nodeMatches)
            continue;
        QString route = routeShortLabel(hostRoutes_.value(id));
        if (id == "local" && !online)
            route = QStringLiteral("未运行");
        if (route.isEmpty())
            route = !online ? QStringLiteral("离线")
                    : self  ? QStringLiteral("本机")
                    : !pairedIds_.contains(id)
                        ? QStringLiteral("未配对")
                        : QStringLiteral("在线");
        auto *nodeRow = new QStandardItem(name);
        nodeRow->setData("node", kPickerKindRole);
        nodeRow->setData(id, kPickerHostRole);
        nodeRow->setData(online, kPickerPlusRole);
        nodeRow->setData(route, kPickerRouteRole);
        nodeRow->setData(online, kPickerOnlineRole);
        nodeRow->setData(int(direct.size()), kPickerCountRole);
        nodeRow->setData(firstNode, kPickerFirstNodeRole);
        firstNode = false;
        QString tip = routeTooltip(hostRoutes_.value(id),
                                   hostRouteEndpoints_.value(id));
        if (!tip.isEmpty()) nodeRow->setToolTip(tip);
        nodeRow->setEditable(false);
        pickerModel_->appendRow(nodeRow);
        // Node group order (boss 2026-12-26): 已打开 first,
        // then status order (idle etc.); unopened stopped
        // sessions fold into a collapsed 已停止 section below
        // the missions, archived collapsed below that.
        // stable_sort keeps status order inside bands.
        std::stable_sort(direct.begin(), direct.end(),
                         [this](const ChatInfo &a, const ChatInfo &b) {
                             return paneFor(a.host, a.session) &&
                                    !paneFor(b.host, b.session);
                         });
        QVector<ChatInfo> listedDirect, stoppedDirect;
        for (const ChatInfo &chat : direct)
            if (picker_logic::foldsIntoStoppedSection(
                    chat.status.toStdString(),
                    paneFor(chat.host, chat.session) != nullptr,
                    chat.isMissionMember()))
                stoppedDirect.append(chat);
            else
                listedDirect.append(chat);
        for (const ChatInfo &chat : listedDirect)
            addChatRow(chat, name);
        for (const MissionRows &rows : missionRows) {
            const MissionInfo &mission = rows.mission;
            auto *header = new QStandardItem(
                QIcon(tintedPixmap(
                    "message-square.svg",
                    missionPhaseColor(mission.phase, mission.state),
                    36, 2.75)),
                mission.title);
            header->setData("mission", kPickerKindRole);
            header->setData(id, kPickerHostRole);
            header->setData(mission.id, kPickerMissionRole);
            QString hint =
                missionPhaseLabel(mission.phase, mission.state);
            if (!mission.asks.isEmpty())
                hint += QString(" · %1 个问题")
                            .arg(mission.asks.size());
            header->setData(hint, kPickerHintRole);
            header->setData(
                mission.asks.isEmpty()
                    ? missionPhaseColor(mission.phase,
                                        mission.state)
                    : uitheme::needsYou(),
                kPickerHintColorRole);
            QStringList tip{"Mission", name};
            if (!mission.crew.isEmpty()) tip << mission.crew;
            if (!mission.project.isEmpty()) tip << mission.project;
            tip << "点击打开成员会话";
            header->setToolTip(tip.join(" · "));
            header->setEditable(false);
            pickerModel_->appendRow(header);
            for (const AskInfo &ask : rows.asks) {
                auto *row = new QStandardItem(ask.prompt);
                row->setData("ask", kPickerKindRole);
                row->setData(id, kPickerHostRole);
                row->setData(mission.id, kPickerMissionRole);
                row->setData(ask.from, kPickerAskRole);
                QString sub = "@" + ask.from + " 待回答";
                if (!ask.choices.isEmpty())
                    sub += " · " + ask.choices.join(" / ");
                sub += " · 点击打开其会话";
                row->setData(sub, kPickerSubRole);
                row->setToolTip(mission.title + " · " + ask.prompt);
                row->setEditable(false);
                pickerModel_->appendRow(row);
            }
            for (const ChatInfo &chat : rows.members)
                addChatRow(chat, name);
        }
        // 已停止 above 已归档： stopped sessions resume in
        // place, archived ones restore first.
        addCollapsedSection(
            id, name, QStringLiteral("stopped"),
            QStringLiteral("已停止"), stoppedDirect,
            pickerStoppedExpanded_,
            QStringLiteral(
                "已停止默认折叠，搜索可直接找到；"
                "点击已停止会话可打开，打开后按任意键恢复"));
        addCollapsedSection(
            id, name, QStringLiteral("archived"),
            QStringLiteral("已归档"), shownArchived,
            pickerArchivedExpanded_,
            QStringLiteral(
                "已归档默认折叠，搜索可直接找到；"
                "点击已归档会话可恢复并打开（仅本机）"));
    }
    if (pickerModel_->rowCount() == 0) {
        auto *row = new QStandardItem(
            query.isEmpty() ? "暂无节点（列表尚未到达）"
                            : "无匹配会话");
        row->setData("empty", kPickerKindRole);
        row->setEnabled(false);
        row->setEditable(false);
        pickerModel_->appendRow(row);
    }
    // Restore selection, else first session row, else first row.
    int select = -1, firstChat = -1;
    for (int r = 0; r < pickerModel_->rowCount(); ++r) {
        QStandardItem *item = pickerModel_->item(r);
        QString key = item->data(kPickerKindRole).toString() + "|" +
                      item->data(kPickerHostRole).toString() + "|" +
                      item->data(kPickerSessionRole).toString() +
                      "|" +
                      item->data(kPickerMissionRole).toString() +
                      "|" + item->data(kPickerAskRole).toString() + "|" +
                      QString::number(item->data(kPickerOpenGroupRole).toBool()) +
                      "|" + item->data(kPickerSectionRole).toString();
        if (!selKey.isEmpty() && key == selKey) select = r;
        if (firstChat < 0 &&
            item->data(kPickerKindRole).toString() == "chat")
            firstChat = r;
    }
    if (select < 0) select = firstChat >= 0 ? firstChat : 0;
    pickerList_->setCurrentIndex(pickerModel_->index(select, 0));
    if (picker_ && picker_->isVisible())
        picker_->resize(picker_->width(), pickerHeight());
}

// New-session panel (+ button / Ctrl+N, boss 2026-12-26):
// grouped by node （本机 first via orderedHosts), each node
// lists 智能体 (pi, …) then 终端 (pwsh/default shell, cmd, …).
// Row identity: kind=new, mission role = create type
// (agent|customAgent|terminal|customTerminal), session role
// = runtime / command / custom name payload.
void MainWindow::refreshNewPicker() {
    QString query = pickerEdit_ ? pickerEdit_->text().trimmed()
                                : QString();
    QString selKey;
    QModelIndex cur = pickerList_->currentIndex();
    if (cur.isValid())
        selKey = cur.data(kPickerKindRole).toString() + "|" +
                 cur.data(kPickerHostRole).toString() + "|" +
                 cur.data(kPickerSessionRole).toString() + "|" +
                 cur.data(kPickerMissionRole).toString() + "|" +
                 cur.data(kPickerAskRole).toString();
    pickerModel_->clear();
    // +node / @node filter the node, text terms filter
    // agent/terminal, any order (boss 2027-01-01).
    picker_logic::Filter filter =
        picker_logic::parseFilter(query.toStdString());
    auto termsMatch = [](const std::vector<std::string> &terms,
                         const QString &hay) {
        for (const std::string &t : terms)
            if (!hay.contains(QString::fromStdString(t),
                              Qt::CaseInsensitive))
                return false;
        return true;
    };
    auto matches = [&](const QString &hay) {
        return termsMatch(filter.textTerms, hay);
    };
    struct NewRow {
        QString type, payload, label, hint, icon;
    };
    bool firstNode = true;
    for (const QJsonObject &host : orderedHosts()) {
        QString id = host["id"].toString();
        QString name = host["name"].toString();
        bool self = hostIsSelf(host);
        if (self && id != "local") continue; // no sessions there
        bool online = host["online"].toBool() || self;
        bool nodeOk = termsMatch(filter.nodeTerms, name) &&
                      termsMatch(filter.createTerms, name);
        bool nodeMatches = nodeOk && filter.textTerms.empty();
        QVector<NewRow> agents, terminals;
        for (const auto &d : agentsForHost(id))
            agents.append({"agent", d.spec.runtime, d.spec.label,
                           d.spec.runtime, "bot.svg"});
        for (const auto &a : loadCustomAgents())
            agents.append({"customAgent", a.name,
                           a.name + "（自定义）", a.runtime,
                           "bot.svg"});
        terminals.append({"terminal", "",
                          QStringLiteral("主机默认 shell"),
                          QStringLiteral("pwsh / 默认"),
                          "terminal.svg"});
        terminals.append({"terminal", "cmd", "cmd", "cmd",
                          "terminal.svg"});
        for (const auto &t : loadCustomTerminals())
            terminals.append(
                {"customTerminal", t.name,
                 t.name + "（自定义）",
                 t.command + (t.args.isEmpty() ? "" : " " + t.args),
                 "terminal.svg"});
        auto keep = [&](const QVector<NewRow> &rows) {
            QVector<NewRow> out;
            for (const NewRow &r : rows)
                if (nodeOk && (nodeMatches ||
                    matches(r.label + " " + r.hint + " " + name +
                            " 新建 new")))
                    out.append(r);
            return out;
        };
        agents = keep(agents);
        terminals = keep(terminals);
        if (!query.isEmpty() && agents.isEmpty() &&
            terminals.isEmpty() && !nodeMatches)
            continue;
        QString route = routeShortLabel(hostRoutes_.value(id));
        if (id == "local" && !online)
            route = QStringLiteral("未运行");
        if (route.isEmpty())
            route = !online ? QStringLiteral("离线")
                    : self  ? QStringLiteral("本机")
                    : !pairedIds_.contains(id)
                        ? QStringLiteral("未配对")
                        : QStringLiteral("在线");
        auto *nodeRow = new QStandardItem(name);
        nodeRow->setData("node", kPickerKindRole);
        nodeRow->setData(id, kPickerHostRole);
        nodeRow->setData(false, kPickerPlusRole);
        nodeRow->setData(route, kPickerRouteRole);
        nodeRow->setData(online, kPickerOnlineRole);
        nodeRow->setData(firstNode, kPickerFirstNodeRole);
        firstNode = false;
        nodeRow->setEditable(false);
        pickerModel_->appendRow(nodeRow);
        auto addSection = [&](const QString &label,
                              const QVector<NewRow> &rows) {
            if (rows.isEmpty()) return;
            auto *section = new QStandardItem(label);
            section->setData("subsection", kPickerKindRole);
            section->setData(id, kPickerHostRole);
            section->setEditable(false);
            pickerModel_->appendRow(section);
            for (const NewRow &r : rows) {
                auto *row = new QStandardItem(
                    QIcon(tintedPixmap(r.icon.toUtf8().constData(),
                                       uitheme::amber(), 36, 2.75)),
                    r.label);
                row->setData("new", kPickerKindRole);
                row->setData(id, kPickerHostRole);
                row->setData(r.payload, kPickerSessionRole);
                row->setData(r.type, kPickerMissionRole);
                if (r.hint != r.label)
                    row->setData(r.hint, kPickerHintRole);
                row->setToolTip(QStringLiteral("在 %1 新建 %2")
                                    .arg(name, r.label));
                row->setEditable(false);
                pickerModel_->appendRow(row);
            }
        };
        if (online) {
            addSection(QStringLiteral("智能体"), agents);
            addSection(QStringLiteral("终端"), terminals);
        } else {
            auto *row = new QStandardItem(
                id == "local"
                    ? QStringLiteral("本地 Runner 未运行，请打开官方 Runner")
                    : QStringLiteral("节点离线 / 未配对，点击节点连接"));
            row->setData("empty", kPickerKindRole);
            row->setData(id, kPickerHostRole);
            row->setEditable(false);
            pickerModel_->appendRow(row);
        }
    }
    if (pickerModel_->rowCount() == 0) {
        auto *row = new QStandardItem(
            query.isEmpty() ? "暂无节点（列表尚未到达）"
                            : "无匹配项");
        row->setData("empty", kPickerKindRole);
        row->setEnabled(false);
        row->setEditable(false);
        pickerModel_->appendRow(row);
    }
    int select = -1, firstNew = -1;
    for (int r = 0; r < pickerModel_->rowCount(); ++r) {
        QStandardItem *item = pickerModel_->item(r);
        QString key = item->data(kPickerKindRole).toString() + "|" +
                      item->data(kPickerHostRole).toString() + "|" +
                      item->data(kPickerSessionRole).toString() +
                      "|" +
                      item->data(kPickerMissionRole).toString() +
                      "|" + item->data(kPickerAskRole).toString();
        if (!selKey.isEmpty() && key == selKey) select = r;
        if (firstNew < 0 &&
            item->data(kPickerKindRole).toString() == "new")
            firstNew = r;
    }
    if (select < 0) select = firstNew >= 0 ? firstNew : 0;
    pickerList_->setCurrentIndex(pickerModel_->index(select, 0));
    if (picker_ && picker_->isVisible())
        picker_->resize(picker_->width(), pickerHeight());
}

bool MainWindow::handlePickerKey(QKeyEvent *key) {
    if (!picker_ || !pickerList_ || !pickerModel_) return false;
    if (pickerComposing_) return false; // IME owns keys
    if (pickerCwdStep_) {
        switch (key->key()) {
        case Qt::Key_Return:
        case Qt::Key_Enter:
            confirmPickerCwd();
            return true;
        case Qt::Key_Escape:
            leavePickerCwdStep();
            return true;
        case Qt::Key_Tab:
        case Qt::Key_Backtab:
            if (pickerCwdEdit_) pickerCwdEdit_->selectAll();
            return true;
        default:
            return false; // editing + completer keys
        }
    }
    int count = pickerModel_->rowCount();
    auto move = [this, count](int delta) {
        if (count <= 0) return;
        int cur = pickerList_->currentIndex().row();
        int next = cur < 0 ? 0 : (cur + delta) % count;
        if (next < 0) next += count;
        QModelIndex idx = pickerModel_->index(next, 0);
        pickerList_->setCurrentIndex(idx);
        pickerList_->scrollTo(idx);
    };
    bool ctrl = key->modifiers() & Qt::ControlModifier;
    switch (key->key()) {
    case Qt::Key_Tab:
    case Qt::Key_Backtab:
        return false;
    case Qt::Key_Escape: closePicker(true); return true;
    case Qt::Key_Return:
    case Qt::Key_Enter: {
        QModelIndex idx = pickerList_->currentIndex();
        bool plus = idx.data(kPickerKindRole).toString() == "node" &&
                    idx.data(kPickerPlusRole).toBool();
        activatePickerRow(idx, plus);
        return true;
    }
    case Qt::Key_Down: move(1); return true;
    case Qt::Key_Up: move(-1); return true;
    case Qt::Key_N:
        if (ctrl) { move(1); return true; }
        return false;
    case Qt::Key_P:
        if (ctrl && !(key->modifiers() & Qt::ShiftModifier)) {
            move(-1);
            return true;
        }
        return false;
    default: return false;
    }
}

void MainWindow::activatePickerRow(const QModelIndex &idx, bool plusClicked) {
    if (!idx.isValid() || !pickerList_) return;
    QString kind = idx.data(kPickerKindRole).toString();
    QString host = idx.data(kPickerHostRole).toString();
    create_log::write(QStringLiteral(
        "picker activate kind=%1 host=%2 plus=%3")
                          .arg(kind, host)
                          .arg(plusClicked ? 1 : 0));
    // Everything below is deferred past the list's clicked()
    // emission: closing the picker (WA_DeleteOnClose) or
    // opening a menu/dialog from inside that stack lets a
    // nested event loop destroy the list under itself
    // (v0.23.7 crash; see execMenu).
    if (kind == "chat") {
        QString session = idx.data(kPickerSessionRole).toString();
        const ChatInfo *chat = findChat(host, session);
        bool archived = false;
        if (!chat) {
            chat = findArchived(host, session);
            archived = chat != nullptr;
        }
        if (!chat) {
            // Restored tabs render placeholder rows before the
            // host's overview arrives; the pane itself still exists.
            SessionPane *pane = !archived && !pickerSplit_
                                    ? paneFor(host, session) : nullptr;
            QTimer::singleShot(0, this, [this, session, pane] {
                closePicker(false);
                if (pane)
                    focusPane(pane, true);
                else
                    showToast("会话已不在列表中（节点离线或已归档）");
            });
            return;
        }
        ChatInfo copy = *chat;
        bool split = pickerSplit_;
        Qt::Orientation orient = pickerSplitOrientation_;
        QTimer::singleShot(0, this, [this, copy, archived, split, orient] {
            closePicker(false);
            if (archived) {
                // Split intent binds at submit inside
                // restoreArchived (#4); if it aborts (not
                // connected / pairing cancelled) nothing is
                // armed for a later ordinary create.
                restoreArchived(copy, split ? int(orient) : -1);
            } else if (split)
                openInSplit(copy, orient);
            else
                openChat(copy);
        });
    } else if (kind == "mission" || kind == "ask") {
        const ChatInfo *chat = missionOpenTarget(
            host, idx.data(kPickerMissionRole).toString(),
            idx.data(kPickerAskRole).toString());
        if (!chat) {
            showToast("该 Mission 暂无可打开的成员会话");
            return;
        }
        ChatInfo copy = *chat;
        bool split = pickerSplit_;
        Qt::Orientation orient = pickerSplitOrientation_;
        QTimer::singleShot(0, this, [this, copy, split, orient] {
            closePicker(false);
            if (split)
                openInSplit(copy, orient);
            else
                openChat(copy);
        });
    } else if (kind == "new") {
        QString type = idx.data(kPickerMissionRole).toString();
        QString payload = idx.data(kPickerSessionRole).toString();
        QString label = idx.data(Qt::DisplayRole).toString();
        int split = pickerSplit_
                        ? int(pickerSplitOrientation_) : -1;
        QTimer::singleShot(0, this,
            [this, host, type, payload, label, split] {
                enterPickerCwdStep(host, type, payload, label,
                                   split);
            });
    } else if (kind == "section") {
        // Toggle this host's stopped/archived section; during
        // search rows are already visible, so toggling only
        // records the state for when the query clears.
        QSet<QString> &expanded =
            idx.data(kPickerSectionRole).toString() == "stopped"
                ? pickerStoppedExpanded_
                : pickerArchivedExpanded_;
        if (expanded.contains(host))
            expanded.remove(host);
        else
            expanded.insert(host);
        refreshPicker();
    } else if (kind == "node") {
        if (plusClicked && idx.data(kPickerPlusRole).toBool()) {
            QRect row = pickerList_->visualRect(idx);
            QPoint topRight = pickerList_->viewport()->mapToGlobal(
                QPoint(row.left(), row.top()));
            QTimer::singleShot(0, this, [this, host, topRight] {
                showNewPopup(host, topRight);
            });
        } else if (hostStates_.value(host) != "connected") {
            QTimer::singleShot(0, this, [this, host] {
                ensureConnected(host); // connect / PIN / prompt
            });
        }
    }
}

void MainWindow::showNewPopup(const QString &host, const QPoint &rowGlobalTop) {
    // Parent is the main window, never the picker: the picker
    // is WA_DeleteOnClose, so closing it from a menu action
    // deleted this stack QMenu (and its actions) while
    // menu.exec() was still on the stack -- crash on picking
    // an entry (reported: local node + -> cmd).
    create_log::write(QStringLiteral("new popup host=%1").arg(host));
    QMenu menu(this);
    menu.setObjectName("newPopup");
    QAction *header = menu.addAction(
        "在 " + hostNames_.value(host) + " 新建");
    header->setEnabled(false);
    // Custom-shortcut hint (boss 2026-12-29): the binding
    // creates on the current tab's node, so only hint it on
    // that node's popup (no tab = 本机).
    QString currentHost = "local";
    if (SessionPane *pane = focusedPane())
        currentHost = canonicalHostId(pane->host, pane->session);
    auto hintFor = [this, host, currentHost](
                       const QString &type,
                       const QString &payload) -> QString {
        if (host != currentHost) return QString();
        QString id;
        if (type == "terminal" && payload == "cmd")
            id = "newCmdTerminal";
        else if (type == "terminal" && payload.isEmpty())
            id = "newShellTerminal";
        else if (type == "agent" && payload == "pi")
            id = "newAgent";
        QString seq = customShortcuts_.value(id);
        return seq.isEmpty() ? QString() : "\t" + seq;
    };
    auto addItem = [this, &menu, host, hintFor](
                       const QString &text, const char *icon,
                       const QString &type,
                       const QString &payload) {
        // Record-only (execMenu runs it after exec returns):
        // singleShot(0) here was pumped by exec's nested loop
        // and destroyed the picker under its clicked() stack
        // -- the v0.23.6 crash that survived the parent fix.
        addDeferredAction(
            menu,
            QIcon(tintedPixmap(icon, uitheme::amber())),
            text + hintFor(type, payload),
            [this, host, text, type, payload] {
                create_log::write(QStringLiteral(
                    "new popup chosen host=%1 item=%2")
                                      .arg(host, text));
                // No flag armed here (#4): split intent is
                // carried into the cwd step and bound to the
                // request only at submit, so backing out
                // leaves nothing behind.
                int splitOrientation =
                    pickerSplit_
                        ? int(pickerSplitOrientation_) : -1;
                enterPickerCwdStep(host, type, payload, text,
                                   splitOrientation);
            });
    };
    auto agents = agentsForHost(host);
    if (agents.isEmpty()) {
        QAction *none = menu.addAction("本机未检测到 Agent");
        none->setEnabled(false);
    }
    for (const auto &d : agents)
        addItem(d.spec.label, "bot.svg", "agent", d.spec.runtime);
    for (const auto &a : loadCustomAgents())
        addItem(a.name + "（自定义）", "bot.svg",
                "customAgent", a.name);
    menu.addSeparator();
    addItem("主机默认 shell", "terminal.svg", "terminal", "");
    addItem("cmd", "terminal.svg", "terminal", "cmd");
    for (const auto &t : loadCustomTerminals())
        addItem(t.name + "（自定义）", "terminal.svg",
                "customTerminal", t.name);
    QSize hint = menu.sizeHint();
    execMenu(menu, QPoint(qMax(0, rowGlobalTop.x() - hint.width()),
                          rowGlobalTop.y()));
}


QString MainWindow::defaultNewCwd(const QString &host,
                                  const QString &type,
                                  const QString &payload) {
    QString preset;
    if (type == "customAgent")
        for (const auto &a : loadCustomAgents())
            if (a.name == payload) preset = a.workingDir;
    QString focused;
    if (SessionPane *pane = focusedPane()) {
        if (canonicalHostId(pane->host, pane->session) == host) {
            focused = pane->term->reportedDirectory();
            if (focused.isEmpty())
                if (const ChatInfo *chat =
                        findChat(pane->host, pane->session))
                    focused = chat->cwd;
        }
    }
    std::vector<std::string> candidates;
    for (const QString &key : recentSessions_) {
        int sep = key.indexOf('|');
        if (sep < 0 || key.left(sep) != host) continue;
        if (const ChatInfo *chat =
                findChat(host, key.mid(sep + 1)))
            candidates.push_back(chat->cwd.toStdString());
    }
    if (auto it = chatsByHost_.constFind(host);
        it != chatsByHost_.constEnd())
        for (const auto &chat : it.value())
            candidates.push_back(chat.cwd.toStdString());
    if (auto it = archivedByHost_.constFind(host);
        it != archivedByHost_.constEnd())
        for (const auto &chat : it.value())
            candidates.push_back(chat.cwd.toStdString());
    return QString::fromStdString(cwd_logic::defaultForNew(
        preset.toStdString(), focused.toStdString(),
        candidates));
}

void MainWindow::enterPickerCwdStep(const QString &host,
                                    const QString &type,
                                    const QString &payload,
                                    const QString &label,
                                    int splitOrientation) {
    if (!picker_ || !pickerCwdEdit_ || !pickerCwdLabel_) {
        // No picker surface (palette entry): open the compact
        // new picker first, then land on step 2.
        showNewPicker();
        if (!picker_ || !pickerCwdEdit_) return;
    }
    pickerCwdStep_ = true;
    pickerNewHost_ = host;
    pickerNewType_ = type;
    pickerNewPayload_ = payload;
    pickerNewLabel_ = label;
    pickerNewSplit_ = splitOrientation;
    pickerEdit_->hide();
    pickerList_->hide();
    pickerCwdLabel_->setText(
        QStringLiteral("在 %1 新建 %2 · 工作目录")
            .arg(hostDisplayName(host), label));
    pickerCwdLabel_->show();
    // Completer from this node's directories only (paths are
    // on the target node, other nodes' dirs would mislead).
    QStringList dirs;
    if (auto it = chatsByHost_.constFind(host);
        it != chatsByHost_.constEnd())
        for (const auto &c : it.value())
            if (!c.cwd.isEmpty() && !dirs.contains(c.cwd))
                dirs << c.cwd;
    if (auto it = archivedByHost_.constFind(host);
        it != archivedByHost_.constEnd())
        for (const auto &c : it.value())
            if (!c.cwd.isEmpty() && !dirs.contains(c.cwd))
                dirs << c.cwd;
    if (!dirs.isEmpty()) {
        auto *completer = new QCompleter(dirs, pickerCwdEdit_);
        completer->setCaseSensitivity(Qt::CaseInsensitive);
        pickerCwdEdit_->setCompleter(completer);
    } else {
        pickerCwdEdit_->setCompleter(nullptr);
    }
    pickerCwdEdit_->setText(defaultNewCwd(host, type, payload));
    pickerCwdEdit_->show();
    if (pickerFooter_)
        pickerFooter_->setText(
            "Enter 新建 · Esc 返回选择 · 留空 = 节点默认目录");
    picker_->resize(picker_->width(), pickerHeight());
    pickerCwdEdit_->setFocus(Qt::OtherFocusReason);
    pickerCwdEdit_->selectAll();
    QGuiApplication::inputMethod()->update(
        Qt::ImCursorRectangle);
}

void MainWindow::leavePickerCwdStep() {
    if (!picker_ || !pickerCwdStep_) return;
    pickerCwdStep_ = false;
    if (pickerCwdLabel_) pickerCwdLabel_->hide();
    if (pickerCwdEdit_) pickerCwdEdit_->hide();
    if (pickerEdit_) pickerEdit_->show();
    if (pickerList_) pickerList_->show();
    if (pickerFooter_)
        pickerFooter_->setText(
            pickerMode_ == PickerNew
                ? "↑↓ 选择 · Enter 下一步（目录）· Esc 关闭"
            : pickerSplit_
                ? "↑↓ 选择 · Enter 移入分屏 · 节点行 + 新建并分屏 · Esc 关闭"
                : "↑↓ 选择 · Enter 打开 · 右键会话操作 · 节点行 + 新建 · Esc 关闭");
    refreshPicker();
    if (pickerEdit_) pickerEdit_->setFocus(Qt::OtherFocusReason);
}

void MainWindow::confirmPickerCwd() {
    if (!pickerCwdStep_) return;
    QString host = pickerNewHost_, type = pickerNewType_,
            payload = pickerNewPayload_;
    int split = pickerNewSplit_;
    QString cwd = pickerCwdEdit_
                      ? pickerCwdEdit_->text().trimmed()
                      : QString();
    closePicker(false);
    if (type == "agent") {
        QJsonObject extra;
        if (!cwd.isEmpty()) extra["cwd"] = cwd;
        createAgent(host, payload, extra, split);
    } else if (type == "customAgent") {
        for (const auto &a : loadCustomAgents())
            if (a.name == payload) {
                createCustomAgent(host, a, split, cwd);
                break;
            }
    } else if (type == "customTerminal") {
        for (const auto &t : loadCustomTerminals())
            if (t.name == payload) {
                // Structured program/args/label: native on
                // 本机+own daemon, joined injection elsewhere
                // (createTerminal decides).
                createTerminal(host, t.command, split, cwd,
                               t.args, t.name);
                break;
            }
    } else {
        // Built-in terminal: payload "cmd" (native
        // program=cmd on 本机+own) or "" (host default).
        createTerminal(host, payload, split, cwd);
    }
}
