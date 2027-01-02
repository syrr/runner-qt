// MainWindow palette surface (split from main.cpp v0.23.31).
#include "main_window.h"

session_actions_logic::Palette MainWindow::effectivePalette(
    const QString &host) {
    // Default: qt theme wins on every node (boss remote linux
    // shell bg did not follow qt settings: light theme used to
    // follow the host palette by default, dark pinned). Host
    // palette is opt-in via 配色跟随主机, both themes.
    if (followHostPalette_ && hostPalettes_.contains(host))
        return hostPalettes_.value(host);
    return uitheme::dark()
               ? session_actions_logic::oneHalfDarkPalette()
               : session_actions_logic::lightPalette();
}

void MainWindow::syncDaemonPalette(bool dark) {
    if (daemonPaletteDark_ == (dark ? 1 : 0)) return;
    daemonPaletteDark_ = dark ? 1 : 0;
    auto pal = dark ? session_actions_logic::oneHalfDarkPalette()
                    : session_actions_logic::lightPalette();
    auto rgb = [](session_actions_logic::Rgb c) {
        return QJsonArray{c.r, c.g, c.b};
    };
    QJsonArray ansi;
    for (auto c : pal.ansi) ansi.append(rgb(c));
    sendCommand({{"cmd", "setLocalPalette"},
                 {"host", "local"},
                 {"palette",
                  QJsonObject{{"background", rgb(pal.background)},
                              {"foreground", rgb(pal.foreground)},
                              {"cursor", rgb(pal.cursor)},
                              {"cursor_accent", rgb(pal.cursorAccent)},
                              {"selection", rgb(pal.selection)},
                              {"ansi", ansi}}}});
}

session_actions_logic::Palette MainWindow::parseHostPalette(
        const QJsonValue &value) {
    using namespace session_actions_logic;
    Palette palette;
    QJsonObject obj = value.toObject();
    auto rgb = [&obj](const char *key, Rgb *out) {
        QJsonArray a = obj[QLatin1String(key)].toArray();
        if (a.size() != 3) return false;
        int v[3] = {a[0].toInt(-1), a[1].toInt(-1), a[2].toInt(-1)};
        // toInt(-1) also masks non-numbers as malformed.
        for (int i = 0; i < 3; ++i)
            if (!a[i].isDouble()) return false;
        return parseRgb(v, out);
    };
    if (!rgb("background", &palette.background) ||
        !rgb("foreground", &palette.foreground) ||
        !rgb("cursor", &palette.cursor) ||
        !rgb("cursorAccent", &palette.cursorAccent) ||
        !rgb("selection", &palette.selection))
        return Palette{};
    QJsonArray ansi = obj["ansi"].toArray();
    if (ansi.size() != 16) return Palette{};
    for (int i = 0; i < 16; ++i) {
        QJsonArray a = ansi[i].toArray();
        if (a.size() != 3) return Palette{};
        int v[3] = {a[0].toInt(-1), a[1].toInt(-1), a[2].toInt(-1)};
        for (int k = 0; k < 3; ++k)
            if (!a[k].isDouble()) return Palette{};
        if (!parseRgb(v, &palette.ansi[i])) return Palette{};
    }
    palette.valid = true;
    return palette;
}

void MainWindow::toggleOverlay(const QString &kind) {
    if (overlay_ && overlayKind_ == kind) {
        closeOverlay(true);
        return;
    }
    showOverlay(kind);
}

void MainWindow::showOverlay(const QString &kind) {
    if (picker_) closePicker(false);
    // QPointer local: closeOverlay() below can destroy the
    // captured widget (it may be the closing frame's edit).
    QPointer<QWidget> returnFocus =
        overlay_ ? overlayReturnFocus_.data()
                 : QApplication::focusWidget();
    if (overlay_) closeOverlay(false);
    overlayKind_ = kind;
    overlayRefreshTimer_.restart();
    overlayReturnFocus_ = returnFocus;
    overlayComposing_ = false;
    overlayItems_.clear(); // populated after show (instant)
    // Child overlay, not Qt::Popup (IME context, above).
    auto *frame = new QFrame(this);
    overlay_ = frame;
    frame->setObjectName("paletteOverlay");
    frame->setAttribute(Qt::WA_DeleteOnClose);
    frame->setFocusPolicy(Qt::NoFocus);
    auto *layout = new QVBoxLayout(frame);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    overlayEdit_ = new QLineEdit(frame);
    overlayEdit_->setObjectName("paletteEdit");
    overlayEdit_->setAttribute(Qt::WA_InputMethodEnabled,
                               true);
    overlayEdit_->setPlaceholderText(
        kind == "host"        ? "切换电脑（输入过滤）…"
        : kind == "session"   ? "切换会话（输入过滤）…"
        : kind == "palette-chats" ? "Chats（输入过滤）…"
        : kind == "palette-computers" ? "Computers（输入过滤）…"
        : kind == "palette-settings"  ? "设置（输入过滤）…"
        : kind == "palette-new"       ? "新建（输入过滤）…"
                                      : "搜索会话或操作…");
    overlayEdit_->setClearButtonEnabled(true);
    layout->addWidget(overlayEdit_);
    overlayModel_ = new QStandardItemModel(frame);
    overlayList_ = new QListView(frame);
    overlayList_->setObjectName("paletteList");
    overlayList_->setModel(overlayModel_);
    overlayList_->setItemDelegate(new PaletteDelegate(overlayList_));
    overlayList_->setFocusPolicy(Qt::NoFocus);
    overlayList_->setMouseTracking(true);
    overlayList_->setUniformItemSizes(true);
    overlayList_->setSelectionMode(
        QAbstractItemView::SingleSelection);
    overlayList_->setHorizontalScrollBarPolicy(
        Qt::ScrollBarAlwaysOff);
    layout->addWidget(overlayList_);
    overlayFooter_ = new QLabel(frame);
    overlayFooter_->setObjectName("paletteFooter");
    layout->addWidget(overlayFooter_);
    connect(overlayEdit_, &QLineEdit::textChanged, this,
            [this](const QString &text) { refreshOverlay(text); });
    connect(overlayList_, &QListView::clicked, this,
            [this](const QModelIndex &idx) {
                executeOverlayItem(idx);
            });
    connect(overlayList_, &QAbstractItemView::entered, this,
            [this](const QModelIndex &idx) {
                overlayList_->setCurrentIndex(idx);
            });
    connect(frame, &QObject::destroyed, this, [this, frame] {
        if (overlay_ != frame) return;
        overlay_ = nullptr;
        overlayEdit_ = nullptr;
        overlayList_ = nullptr;
        overlayModel_ = nullptr;
        overlayFooter_ = nullptr;
        overlayKind_.clear();
        overlayReturnFocus_ = nullptr;
        // Click-outside close: do not strand keyboard focus.
        QTimer::singleShot(0, this, [this] {
            if (overlay_ || QApplication::activeModalWidget())
                return;
            QWidget *focus = QApplication::focusWidget();
            if ((!focus || focus == this) && focusedPane())
                focusedPane()->term->setFocus();
        });
    });
    // No per-widget event filter on the input: the application
    // filter already sees its keys (a second filter on the
    // same object would double-handle them).
    int width = palette_logic::panelWidthFor(this->width());
    frame->resize(width, overlayHeight());
    frame->move(palette_logic::panelXFor(this->width()),
                palette_logic::kPanelTop);
    setTerminalImeSuspended(true);
    frame->show();
    frame->raise();
    overlayEdit_->setFocus(Qt::OtherFocusReason);
    QGuiApplication::inputMethod()->update(
        Qt::ImCursorRectangle);
    // Show first, build items next event-loop turn: building
    // used to block the popup (agent discovery + icons).
    QTimer::singleShot(0, this, [this, kind, frame] {
        if (overlay_ != frame || overlayKind_ != kind) return;
        overlayItems_ = buildOverlayItems(kind);
        refreshOverlay(overlayEdit_ ? overlayEdit_->text()
                                    : QString());
        if (overlay_)
            overlay_->resize(overlay_->width(),
                             overlayHeight());
    });
}

QVector<PaletteItem> MainWindow::buildOverlayItems(const QString &kind) {
    if (kind == "host" || kind == "palette-computers")
        return buildHostItems();
    if (kind == "session" || kind == "palette-chats")
        return buildSessionItems();
    if (kind == "palette-settings") return buildSettingsItems();
    if (kind == "palette-new") {
        QVector<PaletteItem> out;
        for (const PaletteItem &item : buildPaletteItems())
            if (item.subtitle.startsWith("操作 · 新建")) out.append(item);
        return out;
    }
    return buildPaletteItems();
}

QVector<PaletteItem> MainWindow::buildSettingsItems() {
    QVector<PaletteItem> items;
    QStringList cats;
    for (const auto &c : settings_logic::categories())
        cats.append(QString::fromUtf8(c.c_str()));
    for (int i = 0; i < cats.size(); ++i) {
        PaletteItem item;
        item.title = "设置：" + cats[i];
        item.subtitle = "设置";
        item.icon = runnerIcon("settings.svg");
        item.search = item.title + " settings 设置 " + cats[i] +
            (i == settings_logic::kGeneralPage
                 ? " 外观 主题 字体 启动 恢复标签 appearance theme font startup"
                 : i == settings_logic::kTerminalPage
                       ? " 终端类型 terminal types shell PowerShell cmd"
                 : i == settings_logic::kAgentsPage
                       ? " agent agents 智能体 检测 自定义"
                       : "");
        item.run = [this, i] { openSettings(i); };
        items.append(item);
    }
    return items;
}

void MainWindow::refreshOverlay(const QString &query) {
    if (!overlayModel_ || !overlayList_) return;
    QString q = query.trimmed();
    QVector<QPair<int, int>> scored; // score, overlayItems_ index
    for (int i = 0; i < overlayItems_.size(); ++i) {
        const PaletteItem &item = overlayItems_[i];
        if (q.isEmpty()) {
            scored.append({0, i});
            continue;
        }
        int title = palette_logic::fuzzyScore(
            q.toStdString(), item.title.toStdString());
        int search = palette_logic::fuzzyScore(
            q.toStdString(), item.search.toStdString());
        if (title < 0 && search < 0) continue;
        int score = search;
        if (title >= 0) score = qMax(score, title + 30);
        scored.append({score, i});
    }
    if (!q.isEmpty())
        std::stable_sort(scored.begin(), scored.end(),
                         [](const QPair<int, int> &a,
                            const QPair<int, int> &b) {
                             return a.first > b.first;
                         });
    overlayModel_->clear();
    for (const auto &entry : scored) {
        const PaletteItem &item = overlayItems_[entry.second];
        auto *row = new QStandardItem(item.icon, item.title);
        row->setData(item.subtitle, kPaletteSubtitleRole);
        row->setData(item.hint, kPaletteHintRole);
        row->setData(entry.second, kPaletteIndexRole);
        row->setEditable(false);
        overlayModel_->appendRow(row);
    }
    if (overlayModel_->rowCount() == 0) {
        auto *row = new QStandardItem("无匹配项");
        row->setData("没有匹配项，换个关键词试试",
                     kPaletteSubtitleRole);
        row->setData(-1, kPaletteIndexRole);
        row->setEnabled(false);
        row->setEditable(false);
        overlayModel_->appendRow(row);
    }
    overlayList_->setCurrentIndex(overlayModel_->index(0, 0));
    if (overlayFooter_)
        overlayFooter_->setText(
            QString("%1 项 · ↑↓ / Ctrl+N/P 选择 · Enter %2 · Esc 关闭")
                .arg(scored.size())
                .arg(overlayKind_ == "palette" ? "执行" : "打开"));
    if (overlay_ && overlay_->isVisible())
        overlay_->resize(overlay_->width(), overlayHeight());
}

bool MainWindow::handleOverlayKey(QKeyEvent *key) {
    if (!overlay_ || !overlayList_ || !overlayModel_) return false;
    // IME composition owns Enter/Esc/arrows (candidate pick).
    if (overlayComposing_) return false;
    Qt::KeyboardModifiers mods = key->modifiers();
    bool ctrl = mods & Qt::ControlModifier;
    int count = overlayModel_->rowCount();
    auto move = [this, count](int delta) {
        if (count <= 0) return;
        int cur = overlayList_->currentIndex().row();
        int next = cur < 0 ? 0 : (cur + delta) % count;
        if (next < 0) next += count;
        QModelIndex idx = overlayModel_->index(next, 0);
        overlayList_->setCurrentIndex(idx);
        overlayList_->scrollTo(idx);
    };
    switch (key->key()) {
    case Qt::Key_Escape:
        if (overlayKind_.startsWith("palette-"))
            showOverlay("palette");
        else
            closeOverlay(true);
        return true;
    case Qt::Key_Backspace:
        if (overlayKind_.startsWith("palette-") && overlayEdit_ &&
            overlayEdit_->text().isEmpty()) {
            showOverlay("palette");
            return true;
        }
        return false;
    case Qt::Key_Return:
    case Qt::Key_Enter:
        executeOverlayItem(overlayList_->currentIndex());
        return true;
    case Qt::Key_Down: move(1); return true;
    case Qt::Key_Up: move(-1); return true;
    case Qt::Key_PageDown: move(8); return true;
    case Qt::Key_PageUp: move(-8); return true;
    case Qt::Key_Home:
        if (overlayEdit_ && overlayEdit_->text().isEmpty()) {
            move(-count);
            return true;
        }
        return false; // cursor to start of the query
    case Qt::Key_End:
        if (overlayEdit_ && overlayEdit_->text().isEmpty()) {
            move(count - 1);
            return true;
        }
        return false;
    case Qt::Key_N:
        if (ctrl) { move(1); return true; }
        return false;
    case Qt::Key_P:
        // Plain Ctrl+P moves up; Ctrl+Shift+P toggles the
        // overlay (handled by handleShortcut).
        if (ctrl && !(mods & Qt::ShiftModifier)) {
            move(-1);
            return true;
        }
        return false;
    case Qt::Key_U:
        if (ctrl && overlayEdit_) {
            overlayEdit_->clear();
            return true;
        }
        return false;
    default:
        return false;
    }
}

void MainWindow::closeOverlay(bool restoreFocus) {
    if (!overlay_) return;
    if (!picker_) setTerminalImeSuspended(false);
    QFrame *frame = overlay_;
    // QPointer local: frame->close() below may destroy the
    // return-focus widget before the isVisible() check.
    QPointer<QWidget> returnFocus = overlayReturnFocus_;
    // Clear first so the destroyed handler does not treat
    // this as a click-outside close.
    overlay_ = nullptr;
    overlayEdit_ = nullptr;
    overlayList_ = nullptr;
    overlayModel_ = nullptr;
    overlayFooter_ = nullptr;
    overlayKind_.clear();
    overlayReturnFocus_ = nullptr;
    frame->close();
    if (restoreFocus) {
        if (returnFocus && returnFocus->isVisible())
            returnFocus->setFocus();
        else if (SessionPane *pane = focusedPane())
            pane->term->setFocus();
    }
}

void MainWindow::executeOverlayItem(const QModelIndex &idx) {
    if (!idx.isValid() || !overlayModel_) return;
    int itemIndex = idx.data(kPaletteIndexRole).toInt();
    if (itemIndex < 0 || itemIndex >= overlayItems_.size()) return;
    PaletteItem item = overlayItems_[itemIndex];
    create_log::write(QStringLiteral("palette execute title=%1")
                          .arg(item.title));
    // Close + run after the list's clicked() stack unwinds:
    // actions may open a modal dialog (Settings), a menu
    // (split chooser), the other overlay, or create a
    // session -- none of that under the list (v0.23.7).
    QTimer::singleShot(0, this, [this, item] {
        closeOverlay(false);
        if (item.run) item.run();
        if (!overlay_ && !QApplication::activeModalWidget()) {
            QWidget *focus = QApplication::focusWidget();
            if ((!focus || focus == this) && focusedPane())
                focusedPane()->term->setFocus();
        }
    });
}

QVector<PaletteItem> MainWindow::buildHostItems() {
    QVector<PaletteItem> items;
    for (const QJsonObject &host : orderedHosts()) {
        QString id = host["id"].toString();
        QString name = host["name"].toString();
        bool self = hostIsSelf(host);
        bool online = host["online"].toBool();
        QStringList parts;
        if (id == "local") {
            parts << (online ? "本地进程" : "未运行，请打开官方 Runner")
                  << QString("%1 个会话").arg(sessionsOf(id).size());
        } else if (self) {
            parts << "本机" << "不作为主机，无会话列表";
        } else {
            parts << (online ? "在线" : "离线")
                  << (pairedIds_.contains(id) ? "已配对" : "未配对");
            QString route = routeShortLabel(hostRoutes_.value(id));
            if (!route.isEmpty()) parts << route;
            parts << QString("%1 个会话")
                         .arg(sessionsOf(id).size());
        }
        PaletteItem item;
        item.title = self && id != "local" ? name + "（本机）" : name;
        item.subtitle = parts.join(" · ");
        item.hint = currentHost_ == id ? "当前" : "";
        item.icon = QIcon(tintedPixmap(
            (self || id == "local") ? "laptop.svg" : "server.svg",
            (self || id == "local") ? uitheme::hostColor(0)
                 : online ? uitheme::fg()
                          : uitheme::faint()));
        item.search = item.title + " " + item.subtitle +
                      " host node switch 切换节点";
        item.run = [this, id] { selectNode(id); };
        items.append(item);
    }
    if (items.isEmpty()) {
        PaletteItem item;
        item.title = "暂无节点";
        item.subtitle = "节点列表尚未到达，稍后再试";
        item.search = item.title;
        item.run = [this] { showToast("暂无节点"); };
        items.append(item);
    }
    return items;
}

QVector<PaletteItem> MainWindow::buildSessionItems() {
    struct Entry {
        PaletteItem item;
        session_sort_logic::SwitchKey key;
        int group = 0; // 0 session, 1 mission ask, 2 archived
        int seq = 0;
    };
    QVector<Entry> entries;
    int seq = 0;
    // Tab order per open pane, recent-use rank per session.
    QMap<QString, int> tabOrder;
    int paneSeq = 0;
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes)
            tabOrder[pane->host + "|" + pane->session] = paneSeq++;
    auto recentRank = [this, &tabOrder](const QString &host,
                                        const QString &session) {
        const QString k = host + "|" + session;
        int i = int(recentSessions_.indexOf(k));
        if (i >= 0) return i;
        // Never focused this run: after every recent one,
        // in tab order.
        return 100000 + tabOrder.value(k, 0);
    };
    int nodeSeq = 0;
    for (const QJsonObject &host : orderedHosts()) {
        QString hostId = host["id"].toString();
        QString hostName = host["name"].toString();
        for (const ChatInfo &chat : sessionsOf(hostId)) {
            PaletteItem item;
            item.title = displayTitle(chat.host, chat.session,
                                      chat.title);
            QStringList parts{"会话", hostName};
            if (chat.isMissionMember())
                parts << "Mission：" + chat.missionTitle +
                             (chat.handle.isEmpty()
                                  ? QString()
                                  : " · @" + chat.handle);
            if (!chat.project.isEmpty()) parts << chat.project;
            if (!chat.cwd.isEmpty()) parts << chat.cwd;
            item.subtitle = parts.join(" · ");
            const bool open = paneFor(chat.host, chat.session);
            item.hint = statusLabel(chat.status, chat.unread) +
                        (open ? " · 已打开" : "") +
                        (sessionPinned(chat.host, chat.session)
                             ? " · 已固定"
                             : "");
            item.icon = QIcon(tintedPixmap(
                chat.isShell() ? "terminal.svg" : "bot.svg",
                statusColor(chat.status, chat.unread, flashOn_)));
            item.search = item.title + " " + item.subtitle + " " +
                          chat.runtime +
                          " session chat agent terminal mission 会话";
            item.run = [this, chat] { openChat(chat); };
            Entry e;
            e.item = item;
            e.key.open = open;
            e.key.recentRank =
                open ? recentRank(chat.host, chat.session) : 0;
            e.key.status = session_sort_logic::statusRank(
                chat.status.toStdString(), chat.unread);
            e.key.nodeRank = nodeSeq;
            e.key.shell = chat.isShell();
            e.seq = seq++;
            entries.append(e);
        }
        // Pending mission asks: open the asker's session.
        for (const MissionInfo &mission :
             missionsByHost_.value(hostId)) {
            for (const AskInfo &ask : mission.asks) {
                const ChatInfo *target = missionOpenTarget(
                    hostId, mission.id, ask.from);
                if (!target) continue;
                ChatInfo chat = *target;
                PaletteItem item;
                item.title = ask.prompt;
                item.subtitle = "Mission 待回答 · " + hostName +
                                " · " + mission.title + " · @" +
                                ask.from;
                item.hint = "需要决定";
                item.icon = QIcon(tintedPixmap(
                    "message-square.svg", uitheme::needsYou()));
                item.search = item.title + " " + item.subtitle +
                              " mission ask question 待回答 问题";
                item.run = [this, chat] { openChat(chat); };
                Entry e;
                e.item = item;
                e.group = 1;
                e.seq = seq++;
                entries.append(e);
            }
        }
        // Archived (local only): restore + open.
        for (const ChatInfo &chat : archivedByHost_.value(hostId)) {
            PaletteItem item;
            item.title = displayTitle(chat.host, chat.session,
                                      chat.title);
            item.subtitle = "已归档会话 · " + hostName +
                            (chat.project.isEmpty()
                                 ? QString()
                                 : " · " + chat.project);
            item.hint = "恢复归档";
            item.icon = QIcon(tintedPixmap(
                "bot.svg", uitheme::faint()));
            item.search = item.title + " " + item.subtitle +
                          " archived restore 已归档 恢复";
            item.run = [this, chat] { restoreArchived(chat); };
            Entry e;
            e.item = item;
            e.group = 2;
            e.seq = seq++;
            entries.append(e);
        }
        ++nodeSeq;
    }
    std::stable_sort(entries.begin(), entries.end(),
                     [](const Entry &a, const Entry &b) {
        // Open sessions, then mission asks, then unopened
        // sessions, then archived.
        auto band = [](const Entry &e) {
            if (e.group == 1) return 1;
            if (e.group == 2) return 3;
            return e.key.open ? 0 : 2;
        };
        if (band(a) != band(b)) return band(a) < band(b);
        if (a.group == 0 && b.group == 0 &&
            session_sort_logic::switchLess(a.key, b.key) !=
                session_sort_logic::switchLess(b.key, a.key))
            return session_sort_logic::switchLess(a.key, b.key);
        return a.seq < b.seq;
    });
    QVector<PaletteItem> items;
    for (const Entry &e : entries) items.append(e.item);
    return items;
}

QVector<PaletteItem> MainWindow::buildPaletteItems() {
    QVector<PaletteItem> items;
    // Hierarchy first (official Runner palette shape):
    // second-level menus for session switch / computers /
    // chats / settings / new, then sessions + actions so
    // typing still finds everything directly.
    auto addMenu = [&items, this](const QString &title,
                                  const QString &subtitle,
                                  const QString &hint,
                                  const char *icon,
                                  const QString &kind,
                                  const QString &keywords) {
        PaletteItem item;
        item.title = title;
        item.subtitle = subtitle;
        item.hint = hint;
        item.icon = runnerIcon(icon);
        item.search = title + " " + subtitle + " " + keywords;
        item.run = [this, kind] { showOverlay(kind); };
        items.append(item);
    };
    // 切换会话 opens the grouped picker panel directly
    // (boss 2026-12-26), not a fuzzy overlay list.
    {
        PaletteItem item;
        item.title = "切换会话…";
        item.subtitle = "菜单 · 已打开 / 本机 / 各节点分组";
        item.hint = "Ctrl+Shift+K";
        item.icon = runnerIcon("message-square.svg");
        item.search = item.title + " " + item.subtitle +
                      " switch session chat 切换会话";
        item.run = [this] { showPicker(); };
        items.append(item);
    }
    addMenu("Computers…", "菜单 · 电脑 / 节点", "Ctrl+Shift+H",
            "server.svg", "palette-computers",
            "computers hosts nodes 电脑 节点");
    addMenu("Chats…", "菜单 · 全部会话", "", "bot.svg",
            "palette-chats", "chats sessions 会话");
    addMenu("设置…", "菜单 · 终端（含终端类型）/ 智能体 / 账户 / 通知",
            "Ctrl+,", "settings.svg", "palette-settings",
            "settings preferences 设置");
    addMenu("新建…", "菜单 · 在各电脑新建 Agent / 终端", "",
            "plus.svg", "palette-new", "new create 新建");
    items += buildSessionItems();
    auto add = [&items](const QString &title,
                        const QString &subtitle,
                        const QString &hint, const QIcon &icon,
                        const QString &keywords,
                        std::function<void()> run) {
        PaletteItem item;
        item.title = title;
        item.subtitle = subtitle;
        item.hint = hint;
        item.icon = icon;
        item.search = title + " " + subtitle + " " + keywords;
        item.run = std::move(run);
        items.append(item);
    };
    QIcon amberBot(tintedPixmap("bot.svg", uitheme::amber()));
    QIcon amberTerm(
        tintedPixmap("terminal.svg", uitheme::amber()));
    add("切换节点…", "操作 · 选择要聚焦的节点", "Ctrl+Shift+H",
        runnerIcon("server.svg"), "switch host node 切换节点",
        [this] { showOverlay("host"); });
    // New agent/terminal per node (same set as the node-row
    // + popup; offline nodes cannot create, so they are out).
    for (const QJsonObject &host : orderedHosts()) {
        QString hostId = host["id"].toString();
        QString hostName = host["name"].toString();
        if (!host["online"].toBool() && !hostIsSelf(host)) continue;
        auto addAgent = [&](const QString &label,
                            std::function<void()> run) {
            add(QString("在 %1 新建 %2 Agent").arg(hostName, label),
                "操作 · 新建 Agent", "", amberBot,
                "new agent create 新建 " + hostName, std::move(run));
        };
        for (const auto &d : agentsForHost(hostId))
            addAgent(d.spec.label,
                     [this, hostId, label = d.spec.label,
                      runtime = d.spec.runtime] {
                         enterPickerCwdStep(hostId, "agent",
                                            runtime, label, -1);
                     });
        for (const CustomAgent &agent : loadCustomAgents())
            addAgent(agent.name + "（自定义）",
                     [this, hostId, agent] {
                         enterPickerCwdStep(
                             hostId, "customAgent", agent.name,
                             agent.name + "（自定义）", -1);
                     });
        auto addTerminal = [&](const QString &label,
                               const QString &type,
                               const QString &payload) {
            add(QString("在 %1 新建 %2 终端").arg(hostName, label),
                "操作 · 新建终端", "", amberTerm,
                "new terminal shell create 新建 " + hostName,
                [this, hostId, label, type, payload] {
                    enterPickerCwdStep(hostId, type, payload,
                                       label, -1);
                });
        };
        addTerminal("主机默认 shell", "terminal", "");
        addTerminal("cmd", "terminal", "cmd");
        for (const CustomTerminal &term : loadCustomTerminals())
            addTerminal(term.name + "（自定义）",
                        "customTerminal", term.name);
    }
    if (!closedTabs_.empty())
        add("恢复最近关闭的标签", "操作 · 连按逐个恢复，含分屏",
            "Ctrl+Shift+Z", QIcon(),
            "restore reopen closed tab 恢复关闭标签",
            [this] { restoreClosedTab(); });
    // Tabs and splits (only what currently applies).
    if (!tabPages_.isEmpty()) {
        add("向右分屏…", "操作 · 选择会话放入右侧分屏",
            "Ctrl+Shift+\\", runnerIcon("split-right.svg"),
            "split right pane 分屏",
            [this] { splitCurrentWithChooser(Qt::Horizontal); });
        add("向下分屏…", "操作 · 选择会话放入下方分屏",
            "Ctrl+Shift+-", runnerIcon("split-down.svg"),
            "split down pane 分屏",
            [this] { splitCurrentWithChooser(Qt::Vertical); });
        add("关闭当前标签", "操作 · 仅分离，不结束会话", "Alt+W",
            QIcon(), "close tab 关闭标签", [this] {
                if (tabs_->currentIndex() >= 0)
                    closeTab(tabs_->currentIndex());
            });
        if (tabPages_.size() > 1) {
            add("关闭其他标签", "操作 · 仅分离，不结束会话", "",
                QIcon(), "close other tabs 关闭其他标签", [this] {
                    closeOtherTabs(tabs_->currentIndex());
                });
            add("下一个标签", "操作", "Ctrl+Tab", QIcon(),
                "next tab 下一个标签", [this] { cycleTab(1); });
            add("上一个标签", "操作", "Ctrl+Shift+Tab", QIcon(),
                "previous tab 上一个标签",
                [this] { cycleTab(-1); });
        }
        TabPage *tab = activeTab();
        if (tab && tab->panes.size() == 2) {
            add("关闭当前分屏", "操作 · 仅分离，不结束会话",
                "Ctrl+Shift+W", QIcon(), "close pane 关闭分屏",
                [this] {
                    if (SessionPane *pane = focusedPane())
                        if (confirmClosePanes({pane})) {
                            recordClosedPane(pane);
                            closePane(pane);
                        }
                });
            add("取消分屏", "操作 · 保留聚焦分屏", "", QIcon(),
                "unsplit pane 取消分屏", [this] {
                    unsplitTab(tabs_->currentIndex());
                });
            add("切换分屏焦点", "操作", "Ctrl+Shift+[ / ]", QIcon(),
                "focus pane 分屏焦点", [this] { cyclePane(1); });
        }
        add("停止当前会话…", "操作 · 停止并关闭其标签（确认可在设置关闭）", "Ctrl+Shift+X",
            QIcon(), "stop session 停止会话",
            [this] { stopFocusedSession(); });
        add("恢复当前会话", "操作 · 已停止时恢复", "Ctrl+Shift+R",
            runnerIcon("play.svg"), "resume session 恢复会话",
            [this] { resumeFocusedSession(); });
        add("终端查找", "操作 · 在当前终端中查找", "Ctrl+Shift+F",
            runnerIcon("terminal.svg"), "find search 查找",
            [this] {
                if (SessionPane *pane = focusedPane()) {
                    pane->term->setFocus();
                    pane->term->openFind();
                }
            });
    }
    add("打开会话…", "操作 · 分组会话面板", "Ctrl+Shift+K",
        runnerIcon("plus.svg"), "open session picker 打开会话",
        [this] { showPicker(); });
    add("新建会话…", "操作 · 新建会话面板（按节点分组）", "Ctrl+N",
        runnerIcon("plus.svg"), "new session create 新建会话",
        [this] { showNewPicker(); });
    add("打开设置", "操作", "Ctrl+,", runnerIcon("settings.svg"),
        "settings preferences 设置", [this] { openSettings(); });
    add("查看快捷键一览", "操作 · 设置 → 快捷键", "",
        runnerIcon("settings.svg"), "shortcuts keys 快捷键",
        [this] { openSettings(settings_logic::kShortcutsPage); });
    add("发送测试通知", "操作 · Windows 通知", "",
        runnerIcon("message-square.svg"),
        "test notification 通知",
        [this] { sendTestNotification(); });
    add(downloading_
            ? "正在下载更新 v" + update_.version + "…"
            : updateDownloaded()
                  ? "重启更新到 v" + update_.version
                  : updateAvailable_
                        ? "下载更新 v" + update_.version
                        : "检查更新",
        downloading_ ? "操作 · 设置 → 关于查看进度"
                     : "操作 · GitHub Releases",
        "", runnerIcon("refresh-cw.svg"),
        "update check download restart 更新 检查 下载 重启",
        [this] {
            if (downloading_)
                openSettings(settings_logic::kAboutPage);
            else if (updateAvailable_)
                downloadOrRestartUpdate();
            else
                checkForUpdates(true);
        });
    add("刷新节点列表", "操作", "", runnerIcon("refresh-cw.svg"),
        "refresh nodes 刷新节点", [this] {
            sendCommand({{"cmd", "refreshNodes"}});
            showToast("已请求刷新节点列表");
        });
    return items;
}
