// MainWindow settings surface (split from main.cpp v0.23.31).
#include "main_window.h"

void MainWindow::applyTerminalSettings() {
    for (auto *tab : tabPages_)
        for (auto *pane : tab->panes) {
            pane->term->applySettings(termSettings_);
            pane->term->setPalette(effectivePalette(pane->host));
        }
    rebalanceScrollback();
}

bool MainWindow::saveSettingChecked(const QString &key, const QVariant &value) {
    QSettings s;
    s.setValue(key, value);
    if (syncSettings(s)) return true;
    showError("设置保存失败（" + key + "），重启后可能丢失。");
    return false;
}

void MainWindow::refreshDirectTable() {
    if (!directTable_) return;
    QSignalBlocker blocker(directTable_);
    for (int r = 0; r < directTableHosts_.size(); ++r) {
        QString host = directTableHosts_[r];
        auto setCol = [&](int c, const QString &text) {
            if (auto *item = directTable_->item(r, c))
                item->setText(text);
        };
        if (host == "local") {
            setCol(1, "本机");
            setCol(2, !localEnabled_ ? "已关闭"
                      : hostStates_.value("local") == "connected"
                          ? "本地进程" : "未运行");
            continue;
        }
        if (host == selfId_) {
            setCol(1, "本机");
            setCol(2, "—");
            continue;
        }
        bool online = hostOnline_.value(host);
        bool paired = pairedIds_.contains(host);
        setCol(1, !online ? (paired ? "离线 · 已配对" : "离线 · 未配对")
                 : paired ? "在线 · 已配对" : "在线 · 未配对");
        QString route = hostRoutes_.value(host);
        setCol(2, !online ? "离线"
                 : !paired ? "未配对"
                 : route == "lan" ? "局域网直连"
                 : route == "tailscale" ? "Tailscale 直连"
                 : route == "relay" ? "中继" : "未连接");
        QJsonObject routes = endpoints_[host].toObject();
        const char *fields[2] = {"lan", "tailscale"};
        for (int c = 0; c < 2; ++c) {
            auto *item = directTable_->item(r, 3 + c);
            if (!item) continue;
            if (!paired) {
                item->setText("—");
                item->setFlags(item->flags() & ~Qt::ItemIsEditable);
                item->setForeground(uitheme::muted());
                item->setToolTip("配对后可设置直连地址");
                continue;
            }
            item->setFlags(item->flags() | Qt::ItemIsEditable);
            QJsonObject ep = routes[fields[c]].toObject();
            item->setText(ep["display"].toString());
            bool manual = ep["manual"].toBool();
            item->setForeground(manual || ep.isEmpty()
                                    ? uitheme::fg()
                                    : uitheme::muted());
            item->setToolTip(ep.isEmpty()
                ? "未学习到；可手动填写 IP 或 MagicDNS 主机名"
                : manual ? "手动设置；清空恢复自动学习"
                         : "自动学习（Welcome）；编辑后变为手动设置");
        }
    }
}

void MainWindow::openSettings(int page) {
    if (picker_) closePicker(false);
    frameless::Dialog dialog(this, "设置");
    dialog.resize(820, 600);
    auto *body = new QWidget(&dialog);
    auto *layout = new QHBoxLayout(body);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    auto *nav = new QWidget(body);
    nav->setObjectName("settingsNav");
    nav->setFixedWidth(170);
    auto *navLayout = new QVBoxLayout(nav);
    navLayout->setContentsMargins(0, 8, 0, 8);
    navLayout->setSpacing(0);
    auto *pages = new QStackedWidget(body);
    auto *navGroup = new QButtonGroup(nav);
    navGroup->setExclusive(true);
    // Official Runner shape: Remote access lives inside
    // the account page, not as its own category.
    // v0.21.0: 7 -> 5 pages; v0.23.6: 终端类型 moved from
    // 智能体 to the 终端 page; v0.23.9 nav order 终端/智能体/
    // 账户/通知/关于; v0.23.10 快捷键 own page before 关于.
    // Shape: settings_logic.h. Pages are
    // constructed below in dependency order and inserted at
    // their nav index.
    QStringList categories;
    for (const auto &c : settings_logic::categories())
        categories.append(QString::fromUtf8(c.c_str()));
    if (updateAvailable_)
        categories[settings_logic::kAboutPage] += " ●";
    for (int i = 0; i < categories.size(); ++i) {
        auto *btn = new QPushButton(categories[i], nav);
        btn->setObjectName("settingsNavButton");
        btn->setCheckable(true);
        btn->setFixedHeight(34);
        btn->setFocusPolicy(Qt::NoFocus);
        navGroup->addButton(btn, i);
        navLayout->addWidget(btn);
    }
    navLayout->addStretch(1);
    layout->addWidget(nav);
    layout->addWidget(pages, 1);
    connect(navGroup, &QButtonGroup::idClicked,
            pages, &QStackedWidget::setCurrentIndex);

    QSettings settings;
    // All settings apply + persist instantly (official Runner
    // behaviour); the dialog only has a Close button.
    auto saveSetting = [this](const QString &key,
                              const QVariant &value) {
        saveSettingChecked(key, value);
    };
    // Merged pages can outgrow the dialog: wrap content in a
    // flat scroll area (square corners, no frame).
    auto makeScrollPage = [pages](QWidget *content, int index) {
        auto *scroll = new QScrollArea(pages);
        scroll->setWidgetResizable(true);
        scroll->setFrameShape(QFrame::NoFrame);
        scroll->setHorizontalScrollBarPolicy(
            Qt::ScrollBarAlwaysOff);
        scroll->setWidget(content);
        pages->insertWidget(index, scroll);
        return scroll;
    };
    auto sectionHeading = [](const QString &text, QWidget *parent) {
        auto *label = new QLabel(text, parent);
        QFont f = label->font();
        f.setBold(true);
        label->setFont(f);
        return label;
    };
    QTableWidget *termTable = nullptr;
    auto makeCrudSection = [sectionHeading](
                               QWidget *content,
                               QVBoxLayout *contentLayout,
                               const QString &title,
                               const QStringList &headers,
                               QTableWidget **tableOut) {
        auto *page = new QWidget(content);
        auto *v = new QVBoxLayout(page);
        v->setContentsMargins(0, 0, 0, 0);
        auto *crudHead = sectionHeading(title, page);
        crudHead->setContentsMargins(0, 14, 0, 2);
        v->addWidget(crudHead);
        auto *table = new QTableWidget(0, headers.size(), page);
        table->setMinimumHeight(150);
        table->setHorizontalHeaderLabels(headers);
        table->horizontalHeader()->setSectionResizeMode(QHeaderView::Stretch);
        table->verticalHeader()->hide();
        table->verticalHeader()->setDefaultSectionSize(28);
        table->setSelectionBehavior(QAbstractItemView::SelectRows);
        v->addWidget(table, 1);
        auto *row = new QHBoxLayout;
        auto *add = new QPushButton("添加", page);
        auto *del = new QPushButton("删除选中", page);
        del->setEnabled(false);
        connect(table, &QTableWidget::itemSelectionChanged, del,
                [table, del] {
                    bool deletable = false;
                    for (auto *item : table->selectedItems()) {
                        auto *first = table->item(item->row(), 0);
                        if (first && first->data(Qt::UserRole).toString() != "builtin")
                            deletable = true;
                    }
                    del->setEnabled(deletable);
                });
        connect(add, &QPushButton::clicked, table, [table] {
            int r = table->rowCount();
            table->insertRow(r);
            table->setCurrentCell(r, 0);
            if (auto *item = table->item(r, 0)) table->editItem(item);
            else { table->setItem(r, 0, new QTableWidgetItem); table->editItem(table->item(r, 0)); }
        });
        connect(del, &QPushButton::clicked, table, [table] {
            QList<int> rows;
            for (auto *item : table->selectedItems()) {
                auto *first = table->item(item->row(), 0);
                if (first && first->data(Qt::UserRole).toString() == "builtin")
                    continue; // built-ins are not deletable
                if (!rows.contains(item->row())) rows.append(item->row());
            }
            std::sort(rows.begin(), rows.end(), std::greater<int>());
            for (int r : rows) table->removeRow(r);
        });
        row->addWidget(add);
        row->addWidget(del);
        row->addStretch();
        v->addLayout(row);
        contentLayout->addWidget(page);
        *tableOut = table;
        return page;
    };
    // 终端 page (scheme B, v0.23.9): 终端 groups first
    // （字体与配色 -> 光标 -> 选择与粘贴 -> 其他）, then
    // 终端类型， and 外观与启动 (merged v0.21.0) last.
    // The appearance form is built here but only added to
    // the layout at the bottom, below the terminal types.
    auto *termContent = new QWidget(pages);
    auto *termLayout = new QVBoxLayout(termContent);
    termLayout->setContentsMargins(20, 16, 20, 16);
    auto *aForm = new QFormLayout;
    aForm->setContentsMargins(0, 0, 0, 0);
    aForm->setVerticalSpacing(8);
    auto *uiFamily = new QFontComboBox(termContent);
    uiFamily->setFixedWidth(240);
    uiFamily->setCurrentFont(QFont(settings.value("font/uiFamily", QApplication::font().family()).toString()));
    auto *uiSize = new QSpinBox(termContent);
    uiSize->setFixedWidth(240);
    uiSize->setRange(8, 24);
    uiSize->setValue(settings.value("font/uiSize", QApplication::font().pointSize()).toInt());
    auto applyUiFont = [this, uiFamily, uiSize, saveSetting] {
        QFont font = makeUiFont(uiFamily->currentFont().family(),
                                uiSize->value());
        saveSetting("font/uiFamily", font.family());
        saveSetting("font/uiSize", font.pointSize());
        QApplication::setFont(font);
        refreshTitleTabs();
    };
    connect(uiFamily, &QFontComboBox::currentFontChanged, this,
            [applyUiFont](const QFont &) { applyUiFont(); });
    connect(uiSize, &QSpinBox::valueChanged, this,
            [applyUiFont](int) { applyUiFont(); });
    auto *themeCombo = new QComboBox(termContent);
    themeCombo->setFixedWidth(240);
    themeCombo->addItems({"跟随系统", "浅色", "深色（One Half Dark）"});
    themeCombo->setCurrentIndex(themeMode_);
    connect(themeCombo, &QComboBox::currentIndexChanged, this,
            [this, saveSetting](int v) {
                themeMode_ = v;
                saveSetting("appearance/theme", v);
                applyTheme();
            });
    aForm->addRow("主题", themeCombo);
    auto *themeHint = new QLabel(
        "切换主题会把配色写入本机 Runner（daemon）并持久化，"
        "官方 Runner 与远程查看本机时也会受影响；远程节点的配色改不了。",
        termContent);
    themeHint->setWordWrap(true);
    aForm->addRow(themeHint);
    aForm->addRow("界面字体", uiFamily);
    aForm->addRow("界面字号", uiSize);
    auto *restoreCheck = new QCheckBox("启动时恢复已打开的标签", termContent);
    restoreCheck->setChecked(
        settings.value("window/restoreTabs", true).toBool());
    connect(restoreCheck, &QCheckBox::toggled, this,
            [saveSetting](bool on) {
                saveSetting("window/restoreTabs", on);
            });
    aForm->addRow(restoreCheck);
    termLayout->addWidget(sectionHeading("终端", termContent));
    auto *termPage = termContent;
    auto *tForm = new QFormLayout;
    tForm->setContentsMargins(0, 0, 0, 0);
    tForm->setVerticalSpacing(8);
    termLayout->addLayout(tForm);
    auto groupHeading = [tForm, termPage](const QString &text,
                                          bool first = false) {
        auto *label = new QLabel(text, termPage);
        QFont f = label->font();
        f.setBold(true);
        label->setFont(f);
        // Section hierarchy: clear air above each group title
        // (boss: 配色跟随主机 -> 光标 too close).
        label->setContentsMargins(0, first ? 2 : 18, 0, 2);
        label->setStyleSheet(uitheme::dark() ? "color: #a7adb8;" : "color: #5f616b;");
        tForm->addRow(label);
    };
    auto addTermCheck = [this, tForm, termPage, saveSetting](
                            const QString &label, bool checked,
                            const QString &key,
                            std::function<void(bool)> apply) {
        auto *check = new QCheckBox(label, termPage);
        check->setChecked(checked);
        connect(check, &QCheckBox::toggled, this,
                [this, key, saveSetting, apply](bool on) {
                    apply(on);
                    saveSetting(key, on);
                    applyTerminalSettings();
                });
        tForm->addRow(check);
        return check;
    };
    groupHeading("字体与配色", true);
    auto *termFamily = new QFontComboBox(termPage);
    termFamily->setFixedWidth(240);
    termFamily->setFontFilters(QFontComboBox::MonospacedFonts);
    termFamily->setCurrentFont(QFont(settings.value("font/termFamily", termFont_.family()).toString()));
    auto *termSize = new QSpinBox(termPage);
    termSize->setFixedWidth(240);
    termSize->setRange(8, 32);
    termSize->setValue(settings.value("font/termSize", termFont_.pointSize()).toInt());
    auto applyTermFont = [this, termFamily, termSize, saveSetting] {
        QFont font(termFamily->currentFont().family(), termSize->value());
        saveSetting("font/termFamily", font.family());
        saveSetting("font/termSize", font.pointSize());
        applyTerminalFont(font);
    };
    connect(termFamily, &QFontComboBox::currentFontChanged, this,
            [applyTermFont](const QFont &) { applyTermFont(); });
    connect(termSize, &QSpinBox::valueChanged, this,
            [applyTermFont](int) { applyTermFont(); });
    tForm->addRow("终端字体", termFamily);
    tForm->addRow("终端字号", termSize);
    auto *lineHeight = new QDoubleSpinBox(termPage);
    lineHeight->setFixedWidth(240);
    lineHeight->setRange(1.0, 1.6);
    lineHeight->setSingleStep(0.05);
    lineHeight->setDecimals(2);
    lineHeight->setValue(termSettings_.lineHeight);
    connect(lineHeight, &QDoubleSpinBox::valueChanged, this,
            [this, saveSetting](double v) {
                termSettings_.lineHeight = v;
                saveSetting("terminal/lineHeight", v);
                applyTerminalSettings();
            });
    tForm->addRow("行高", lineHeight);
    auto *followCheck = addTermCheck(
        "配色跟随主机", followHostPalette_,
        "terminal/followHostPalette",
        [this](bool on) { followHostPalette_ = on; });
    followCheck->setToolTip(
        "关闭时所有节点跟随 qt 主题；开启时远程节点用主机配色");
    groupHeading("光标");
    auto *cursorStyle = new QComboBox(termPage);
    cursorStyle->setFixedWidth(240);
    cursorStyle->addItems({"方块", "下划线", "竖线"});
    cursorStyle->setCurrentIndex(termSettings_.cursorStyle);
    connect(cursorStyle, &QComboBox::currentIndexChanged, this,
            [this, saveSetting](int v) {
                termSettings_.cursorStyle = v;
                saveSetting("terminal/cursorStyle", v);
                applyTerminalSettings();
            });
    tForm->addRow("光标样式", cursorStyle);
    addTermCheck("光标闪烁", termSettings_.cursorBlink,
                 "terminal/cursorBlink",
                 [this](bool on) { termSettings_.cursorBlink = on; });
    groupHeading("选择与粘贴");
    auto *delimRow = new QWidget(termPage);
    auto *delimLayout = new QHBoxLayout(delimRow);
    delimLayout->setContentsMargins(0, 0, 0, 0);
    auto *delimiters = new QLineEdit(termPage);
    delimiters->setFixedWidth(240);
    delimiters->setText(termSettings_.wordDelimiters);
    auto *delimReset = new QPushButton("恢复默认", termPage);
    delimLayout->addWidget(delimiters);
    delimLayout->addWidget(delimReset);
    delimLayout->addStretch();
    connect(delimiters, &QLineEdit::textChanged, this,
            [this, saveSetting](const QString &v) {
                termSettings_.wordDelimiters = v;
                saveSetting("terminal/wordDelimiters", v);
                applyTerminalSettings();
            });
    connect(delimReset, &QPushButton::clicked, delimiters,
            [delimiters] {
                delimiters->setText(
                    worddelimiters::defaultDelimiters());
            });
    tForm->addRow("双击选词分词符", delimRow);
    addTermCheck("选中文本后自动复制", termSettings_.copyOnSelect,
                 "terminal/autoCopy",
                 [this](bool on) { termSettings_.copyOnSelect = on; });
    addTermCheck("中键粘贴", termSettings_.middleClickPaste,
                 "terminal/middleClickPaste",
                 [this](bool on) { termSettings_.middleClickPaste = on; });
    addTermCheck("多行粘贴前确认", termSettings_.pasteConfirm,
                 "terminal/pasteConfirm",
                 [this](bool on) { termSettings_.pasteConfirm = on; });
    groupHeading("其他");
    auto *scrollback = new QSpinBox(termPage);
    scrollback->setFixedWidth(240);
    scrollback->setRange(100, 200000);
    scrollback->setSingleStep(1000);
    scrollback->setValue(termSettings_.scrollbackLines);
    connect(scrollback, &QSpinBox::valueChanged, this,
            [this, saveSetting](int v) {
                termSettings_.scrollbackLines = v;
                saveSetting("terminal/scrollbackLines", v);
                applyTerminalSettings();
            });
    tForm->addRow("回溯行数", scrollback);
    addTermCheck("显示滚动条", termSettings_.showScrollbar,
                 "terminal/showScrollbar",
                 [this](bool on) { termSettings_.showScrollbar = on; });
    auto *bell = new QComboBox(termPage);
    bell->setFixedWidth(240);
    bell->addItems({"响铃", "视觉闪烁", "关闭"});
    bell->setCurrentIndex(termSettings_.bell);
    connect(bell, &QComboBox::currentIndexChanged, this,
            [this, saveSetting](int v) {
                termSettings_.bell = v;
                saveSetting("terminal/bell", v);
                applyTerminalSettings();
            });
    tForm->addRow("铃声（BEL）", bell);
    // 终端类型 lives on the 终端 page (v0.23.6, moved from
    // 智能体）: shell definitions are terminal configuration.
    makeCrudSection(termContent, termLayout, "终端类型",
                    {"名称", "路径/脚本/命令", "参数"}, &termTable);
    {
        auto *note = new QLabel(
            "说明：runnerd 的 StartShell 不能选 shell，也没有"
            "“默认终端”设置；主机默认 shell 由 runnerd 决定"
            "（Windows 通常 PowerShell）。cmd/自定义终端是在"
            "默认 shell 打开后运行命令，不是原生切换 shell。",
            termContent);
        note->setWordWrap(true);
        note->setStyleSheet(uitheme::dark() ? "color: #8b919d;" : "color: #8a8d99;");
        termLayout->addWidget(note);
    }
    {
        auto *appearHead =
            sectionHeading("外观与启动", termContent);
        appearHead->setContentsMargins(0, 18, 0, 2);
        termLayout->addWidget(appearHead);
    }
    termLayout->addLayout(aForm);
    termLayout->addStretch(1);
    makeScrollPage(termContent, settings_logic::kTerminalPage);
    // 通知
    auto *notifyPage = new QWidget(pages);
    auto *nLayout = new QVBoxLayout(notifyPage);
    nLayout->setContentsMargins(20, 16, 20, 16);
    auto addNotifyCheck = [this, nLayout, notifyPage, saveSetting](
                              const QString &label, bool checked,
                              const QString &key, bool *member,
                              bool sub = false) {
        auto *check = new QCheckBox(label, notifyPage);
        check->setChecked(checked);
        if (sub) check->setContentsMargins(24, 0, 0, 0);
        connect(check, &QCheckBox::toggled, this,
                [key, saveSetting, member](bool on) {
                    *member = on;
                    saveSetting(key, on);
                });
        nLayout->addWidget(check);
        return check;
    };
    auto *notifyMaster = addNotifyCheck(
        "发送 Windows 通知", notificationsEnabled_,
        "notifications/enabled", &notificationsEnabled_);
    // Event subs indented under the master, urgency order;
    // sound is a modifier, separated below the events.
    QVector<QCheckBox *> notifySubs = {
        addNotifyCheck("需要你的决定", notifyNeedsYou_,
                       "notifications/needsYou", &notifyNeedsYou_,
                       true),
        addNotifyCheck("任务完成", notifyCompleted_,
                       "notifications/completed", &notifyCompleted_,
                       true),
        addNotifyCheck("会话出错", notifyError_,
                       "notifications/error", &notifyError_, true)};
    nLayout->addSpacing(8);
    notifySubs.append(addNotifyCheck(
        "通知声音", notifySound_, "notifications/sound",
        &notifySound_));
    notifySubs.append(addNotifyCheck(
        "需要处理时任务栏闪动", notifyTaskbarFlash_,
        "notifications/taskbarFlash", &notifyTaskbarFlash_));
    auto syncNotifySubs = [notifySubs](bool on) {
        for (auto *sub : notifySubs) sub->setEnabled(on);
    };
    syncNotifySubs(notificationsEnabled_);
    connect(notifyMaster, &QCheckBox::toggled, notifyPage,
            syncNotifySubs);
    auto *testRow = new QHBoxLayout;
    auto *testNotify = new QPushButton("发送测试通知", notifyPage);
    connect(testNotify, &QPushButton::clicked, this,
            [this] { sendTestNotification(); });
    testRow->addWidget(testNotify);
    testRow->addStretch();
    nLayout->addLayout(testRow);
    nLayout->addStretch();
    pages->insertWidget(settings_logic::kNotifyPage, notifyPage);
    // 账户页的节点/远程访问部分（与已配对节点合并为一张
    // 表：本机行置顶，已配对节点一行含线路与手动地址；
    // toggles + manual endpoints instant-save into core
    // state, live channels re-race on change). Embedded into
    // the account page below, not a settings page itself.
    auto *directPage = new QWidget(pages);
    auto *dLayout = new QVBoxLayout(directPage);
    dLayout->setContentsMargins(0, 0, 0, 0);
    auto *localCheck = new QCheckBox(
        "连接本地 Runner 进程（本机节点，connect-only）", directPage);
    localCheck->setChecked(localEnabled_);
    connect(localCheck, &QCheckBox::toggled, this, [this](bool on) {
        localEnabled_ = on;
        sendCommand({{"cmd", "setLocalEnabled"}, {"enabled", on}});
        if (rebuildDirectTable_) rebuildDirectTable_();
        refreshSessionUi();
    });
    dLayout->addWidget(localCheck);
    auto *directCheck = new QCheckBox(
        "优先直连（局域网 / Tailscale），失败自动回退 hub 中继",
        directPage);
    directCheck->setChecked(directEnabled_);
    connect(directCheck, &QCheckBox::toggled, this, [this](bool on) {
        directEnabled_ = on;
        sendCommand({{"cmd", "setDirectEnabled"}, {"enabled", on}});
    });
    dLayout->addWidget(directCheck);
    directCheck->setEnabled(!delegateEnabled_);
    auto *delegateCheck = new QCheckBox(
        "委托本机 Runner 连接远程节点（原型：与官方同一身份，"
        "需重启生效；旧 RunnerQt 设备暂不注销）", directPage);
    delegateCheck->setChecked(delegateEnabled_);
    connect(delegateCheck, &QCheckBox::toggled, this,
            [this](bool on) {
        delegateEnabled_ = on;
        sendCommand({{"cmd", "setDelegateEnabled"},
                     {"enabled", on}});
    });
    dLayout->addWidget(delegateCheck);
    auto *directTable = new QTableWidget(0, 5, directPage);
    directTable->setHorizontalHeaderLabels(
        {"节点", "状态", "当前线路", "局域网地址", "Tailscale 地址"});
    directTable->horizontalHeader()->setSectionResizeMode(
        QHeaderView::Stretch);
    directTable->verticalHeader()->hide();
    directTable->verticalHeader()->setDefaultSectionSize(28);
    directTable->setSelectionBehavior(QAbstractItemView::SelectRows);
    directTable_ = directTable;
    // Same node set and order as the Add Session picker
    // (orderedHosts: 本机 -> 在线已配对 -> 在线未配对 ->
    // 离线), rebuilt live on nodes events while open.
    auto rebuildRows = [this, directTable] {
        // Nodes tick (60 s) must not wipe a manual-address
        // edit in progress: defer until editing ends.
        QWidget *focus = QApplication::focusWidget();
        bool editing = focus && focus != directTable &&
                       directTable->isAncestorOf(focus);
        if (editing) {
            QTimer::singleShot(2000, this, [this] {
                if (rebuildDirectTable_) rebuildDirectTable_();
            });
            return;
        }
        QString selected = directTableHosts_.value(
            directTable->currentRow());
        QSignalBlocker blocker(directTable);
        directTable->setRowCount(0);
        directTableHosts_.clear();
        for (const QJsonObject &h : orderedHosts(true)) {
            QString id = h["id"].toString();
            int r = directTable->rowCount();
            directTable->insertRow(r);
            directTableHosts_.append(id);
            auto *nameItem =
                new QTableWidgetItem(h["name"].toString());
            nameItem->setFlags(nameItem->flags() &
                               ~Qt::ItemIsEditable);
            directTable->setItem(r, 0, nameItem);
            for (int c = 1; c < 5; ++c) {
                auto *item = new QTableWidgetItem(
                    (id == "local" || id == selfId_) && c >= 3
                        ? "—" : "");
                if (c < 3 || id == "local" || id == selfId_)
                    item->setFlags(item->flags() &
                                   ~Qt::ItemIsEditable);
                if (c >= 3)
                    item->setForeground(uitheme::muted());
                directTable->setItem(r, c, item);
            }
            if (id == selected) directTable->setCurrentCell(r, 0);
        }
        refreshDirectTable();
    };
    rebuildDirectTable_ = rebuildRows;
    rebuildRows();
    connect(directTable, &QTableWidget::itemChanged, this,
            [this](QTableWidgetItem *item) {
        if (!directTable_ || item->column() < 3) return;
        QString host = directTableHosts_.value(item->row());
        if (host.isEmpty() || host == "local" ||
            !pairedIds_.contains(host))
            return;
        sendCommand({{"cmd", "setManualEndpoint"}, {"host", host},
                     {"route", item->column() == 3 ? "lan" : "tailscale"},
                     {"address", item->text().trimmed()}});
    });
    dLayout->addWidget(directTable, 1);
    auto *unpairRow = new QHBoxLayout;
    auto *pairBtn = new QPushButton("配对选中节点", directPage);
    pairBtn->setEnabled(false);
    auto *unpair = new QPushButton("解除选中节点配对", directPage);
    unpair->setEnabled(false);
    auto updatePairButtons = [this, directTable, pairBtn, unpair] {
        int r = directTable->currentRow();
        QString host = directTableHosts_.value(r);
        bool remote = r >= 0 && host != "local" && host != selfId_;
        pairBtn->setEnabled(remote && !pairedIds_.contains(host) &&
                            hostOnline_.value(host));
        unpair->setEnabled(remote && !delegateEnabled_ && pairedIds_.contains(host));
    };
    connect(directTable, &QTableWidget::itemSelectionChanged,
            directPage, updatePairButtons);
    connect(pairBtn, &QPushButton::clicked, this,
            [this, directTable] {
                QString host = directTableHosts_.value(
                    directTable->currentRow());
                if (!host.isEmpty()) promptPin(host, QString());
            });
    connect(unpair, &QPushButton::clicked, this,
            [this, directTable, updatePairButtons] {
                int r = directTable->currentRow();
                QString host = directTableHosts_.value(r);
                if (r < 0 || host.isEmpty() || host == "local")
                    return;
                QString name = directTable->item(r, 0)
                                   ? directTable->item(r, 0)->text()
                                   : host;
                if (framelessMessage(directTable, "解除配对",
                        "解除与「" + name + "」的配对？之后连接需要重新输入 PIN。",
                        {"解除配对", "取消"}) != 0)
                    return;
                sendCommand({{"cmd", "unpair"}, {"host", host}});
                pairedIds_.remove(host);
                // Node stays listed (now 未配对), in sync
                // with the picker; only its status changes.
                if (rebuildDirectTable_) rebuildDirectTable_();
                updatePairButtons();
                showToast("已解除配对：" + name);
            });
    unpairRow->addWidget(pairBtn);
    unpairRow->addWidget(unpair);
    unpairRow->addStretch();
    dLayout->addLayout(unpairRow);

    // 智能体 page: detected + custom agents only (terminal
    // types moved to the 终端 page in v0.23.6).
    auto *agentsContent = new QWidget(pages);
    auto *agentsLayout = new QVBoxLayout(agentsContent);
    agentsLayout->setContentsMargins(20, 16, 20, 16);
    QTableWidget *agentTable = nullptr;
    makeCrudSection(agentsContent, agentsLayout, "自定义智能体预设",
                    {"名称", "Runtime", "工作目录", "模型"},
                    &agentTable);
    {
        auto *note = new QLabel(
            "预设只保存 Runtime / 工作目录 / 模型，走 runnerd "
            "原生新建路径；runnerd 不支持自定义命令，未提供命令/参数。",
            agentsContent);
        note->setWordWrap(true);
        note->setForegroundRole(QPalette::Mid);
        agentsLayout->addWidget(note);
    }
    // Detected agents (official catalog, this machine's PATH +
    // known install dirs), refreshed on every Settings open.
    // Enable toggles use official disabled_agents semantics.
    {
        auto *page = agentsContent;
        auto *v = agentsLayout;
        auto *detected = new QTableWidget(0, 4, page);
        detected->setHorizontalHeaderLabels(
            {"智能体", "状态", "路径", "启用"});
        detected->horizontalHeader()->setSectionResizeMode(
            0, QHeaderView::ResizeToContents);
        detected->horizontalHeader()->setSectionResizeMode(
            1, QHeaderView::ResizeToContents);
        detected->horizontalHeader()->setSectionResizeMode(
            2, QHeaderView::Stretch);
        detected->horizontalHeader()->setSectionResizeMode(
            3, QHeaderView::ResizeToContents);
        detected->setMinimumHeight(180);
        detected->verticalHeader()->hide();
        detected->verticalHeader()->setDefaultSectionSize(28);
        detected->setEditTriggers(QAbstractItemView::NoEditTriggers);
        detected->setSelectionMode(QAbstractItemView::NoSelection);
        // Shared ownership: the refresh std::function must
        // outlive this block (checkbox/refresh-button slots
        // call it long after Settings construction returns).
        // Capturing the block-local by reference was a
        // use-after-free on toggle (boss crash v0.23.11).
        auto refreshDetected =
            std::make_shared<std::function<void()>>();
        auto populateDetected = std::make_shared<
            std::function<void(QVector<agent_discovery::Detected>)>>();
        *populateDetected =
            [detected, refreshDetected](
                QVector<agent_discovery::Detected> list) {
            detected->setRowCount(0);
            for (const auto &d : list) {
                int r = detected->rowCount();
                detected->insertRow(r);
                detected->setItem(r, 0,
                                  new QTableWidgetItem(d.spec.label));
                auto *state = new QTableWidgetItem(
                    d.found() ? "已检测到" : "未找到");
                state->setForeground(d.found()
                                         ? uitheme::statusGreen()
                                         : uitheme::muted());
                detected->setItem(r, 1, state);
                auto *path = new QTableWidgetItem(d.path);
                path->setToolTip(d.path);
                detected->setItem(r, 2, path);
                auto *enable = new QCheckBox(detected);
                enable->setChecked(d.enabled);
                QString runtime = d.spec.runtime;
                connect(enable, &QCheckBox::toggled, detected,
                        [detected, runtime, refreshDetected](bool on) {
                            agent_discovery::setAgentEnabled(runtime,
                                                             on);
                            create_log::write(QStringLiteral(
                                "agent toggle runtime=%1 enabled=%2")
                                                  .arg(runtime)
                                                  .arg(on));
                            // Deferred rebuild: rebuilding
                            // synchronously here deletes this
                            // checkbox (setRowCount(0)) while
                            // its toggled() signal is still on
                            // the stack -- the other half of
                            // the toggle crash. Re-sort:
                            // 已启用 -> 已检测到 -> 未找到.
                            QTimer::singleShot(
                                0, detected,
                                [refreshDetected] {
                                    (*refreshDetected)();
                                });
                        });
                detected->setCellWidget(r, 3, enable);
            }
        };
        // Async: a full discovery pass is thousands of stats
        // and used to block the Settings dialog (audit
        // v0.23.30). Old rows stay until the scan lands; a
        // generation counter drops stale results.
        auto detectGen = std::make_shared<int>(0);
        *refreshDetected = [detected, populateDetected, detectGen] {
            int gen = ++(*detectGen);
            QPointer<QTableWidget> guard(detected);
            std::thread([guard, populateDetected, detectGen, gen] {
                auto list = agent_discovery::discover(true);
                // Deliver via qApp: QPointer may only be
                // touched on the UI thread.
                QMetaObject::invokeMethod(
                    qApp,
                    [guard, populateDetected, detectGen, gen, list] {
                        if (guard && gen == *detectGen)
                            (*populateDetected)(list);
                    },
                    Qt::QueuedConnection);
            }).detach();
        };
        (*refreshDetected)();
        auto *headRow = new QHBoxLayout;
        auto *headLabel = new QLabel("已检测的智能体（本机）", page);
        QFont headFont = headLabel->font();
        headFont.setBold(true);
        headLabel->setFont(headFont);
        headRow->addWidget(headLabel);
        headRow->addStretch();
        auto *refreshBtn = new QPushButton("重新检测", page);
        connect(refreshBtn, &QPushButton::clicked, detected,
                [refreshDetected] { (*refreshDetected)(); });
        headRow->addWidget(refreshBtn);
        v->insertLayout(0, headRow);
        v->insertWidget(1, detected);
    }
    auto addBuiltinRow = [](QTableWidget *table, const QStringList &cells) {
        int r = table->rowCount();
        table->insertRow(r);
        for (int c = 0; c < cells.size(); ++c) {
            auto *item = new QTableWidgetItem(cells[c]);
            item->setFlags(item->flags() & ~Qt::ItemIsEditable);
            item->setForeground(uitheme::muted());
            if (c == 0) item->setData(Qt::UserRole, "builtin");
            table->setItem(r, c, item);
        }
    };
    agentsLayout->addStretch(1);
    makeScrollPage(agentsContent, settings_logic::kAgentsPage);
    for (const auto &a : loadCustomAgents()) {
        int r = agentTable->rowCount();
        agentTable->insertRow(r);
        QStringList cells{a.name, a.runtime, a.workingDir, a.model};
        for (int c = 0; c < cells.size(); ++c)
            agentTable->setItem(r, c, new QTableWidgetItem(cells[c]));
    }
    addBuiltinRow(termTable, {"主机默认 shell（内置）", "runnerd 决定，通常 PowerShell", ""});
    addBuiltinRow(termTable, {"cmd（内置）", "在主机默认 shell 内运行 cmd", ""});
    for (const auto &t : loadCustomTerminals()) {
        int r = termTable->rowCount();
        termTable->insertRow(r);
        QStringList cells{t.name, t.command, t.args};
        for (int c = 0; c < cells.size(); ++c)
            termTable->setItem(r, c, new QTableWidgetItem(cells[c]));
    }
    // Custom definitions save immediately on edit/add/delete
    // (Runner-style), not only on OK — closing the dialog with
    // X must not silently drop a definition the popup then
    // cannot show. Built-in rows are skipped.
    auto saveCustomTables = [this, agentTable, termTable] {
        auto cell = [](QTableWidget *t, int r, int c) {
            auto *item = t->item(r, c);
            return item ? item->text().trimmed() : QString();
        };
        auto isBuiltin = [](QTableWidget *t, int r) {
            auto *item = t->item(r, 0);
            return item && item->data(Qt::UserRole).toString() == "builtin";
        };
        QVector<CustomAgent> agents;
        for (int r = 0; r < agentTable->rowCount(); ++r) {
            if (isBuiltin(agentTable, r) || cell(agentTable, r, 0).isEmpty())
                continue;
            agents.append({cell(agentTable, r, 0),
                           cell(agentTable, r, 1).isEmpty() ? "pi" : cell(agentTable, r, 1),
                           cell(agentTable, r, 2), cell(agentTable, r, 3)});
        }
        bool okAgents = saveCustomAgents(agents);
        QVector<CustomTerminal> terminals;
        for (int r = 0; r < termTable->rowCount(); ++r) {
            if (isBuiltin(termTable, r) || cell(termTable, r, 0).isEmpty())
                continue;
            terminals.append({cell(termTable, r, 0), cell(termTable, r, 1),
                              cell(termTable, r, 2)});
        }
        bool okTerminals = saveCustomTerminals(terminals);
        if (!okAgents || !okTerminals)
            showError("自定义定义保存失败，重启后可能丢失。");
    };
    connect(agentTable, &QTableWidget::itemChanged, &dialog,
            [saveCustomTables](QTableWidgetItem *) { saveCustomTables(); });
    connect(termTable, &QTableWidget::itemChanged, &dialog,
            [saveCustomTables](QTableWidgetItem *) { saveCustomTables(); });
    for (QTableWidget *table : {agentTable, termTable}) {
        connect(table->model(), &QAbstractItemModel::rowsInserted, &dialog,
                [saveCustomTables](const QModelIndex &, int, int) {
                    saveCustomTables();
                });
        connect(table->model(), &QAbstractItemModel::rowsRemoved, &dialog,
                [saveCustomTables](const QModelIndex &, int, int) {
                    saveCustomTables();
                });
    }
    // 账户与远程访问：单节。注册状态 + 本地/直连开关 +
    // 节点表（本机置顶，已配对节点含线路与手动地址，
    // 选中行可解除配对）——不再分「已配对节点」与
    // 「Remote access」两节重复列节点。
    auto *account = new QWidget(pages);
    auto *accLayout = new QVBoxLayout(account);
    accLayout->setContentsMargins(20, 16, 20, 16);
    auto *accTitle = new QLabel("账户与远程访问", account);
    QFont accFont = accTitle->font();
    accFont.setBold(true);
    accTitle->setFont(accFont);
    accLayout->addWidget(accTitle);
    accLayout->addWidget(new QLabel(
        delegateEnabled_
            ? ("委托本机 Runner" +
               (accountUser_.isEmpty() ? QString()
                                       : "：" + accountUser_))
            : enrolled_ ? ("已注册" + (accountUser_.isEmpty() ? QString() : "：" + accountUser_))
                  : "未注册", account));
    directPage->setParent(account);
    accLayout->addWidget(directPage, 1);
    pages->insertWidget(settings_logic::kAccountPage, account);
    // 关于 (version + update + 诊断; shortcuts own page)
    auto *about = new QWidget(pages);
    auto *aboutLayout = new QVBoxLayout(about);
    aboutLayout->setContentsMargins(20, 16, 20, 16);
    auto *aboutLogo = new QLabel(about);
    aboutLogo->setPixmap(runnerIcon("app-icon.png").pixmap(48, 48));
    aboutLayout->addWidget(aboutLogo);
    aboutLayout->addWidget(new QLabel(
        QString("RunnerQt v%1\ncore %1 · abi %2\nQt 客户端，协议经 hub 中继连接各节点 Runner。")
            .arg(rq_core_version()).arg(rq_abi_version()), about));
    // 更新：自动检查开关（即时保存）+ 手动检查 + 状态/下载。
    auto *updateTitle = new QLabel("更新", about);
    QFont updateFont = updateTitle->font();
    updateFont.setBold(true);
    updateTitle->setFont(updateFont);
    updateTitle->setContentsMargins(0, 18, 0, 2);
    aboutLayout->addWidget(updateTitle);
    auto *autoCheck = new QCheckBox(
        "启动时自动检查更新（每天最多一次）", about);
    autoCheck->setChecked(
        settings.value("update/autoCheck", true).toBool());
    connect(autoCheck, &QCheckBox::toggled, this, [this](bool on) {
        saveSettingChecked("update/autoCheck", on);
    });
    aboutLayout->addWidget(autoCheck);
    auto *updateRow = new QHBoxLayout;
    settingsCheckBtn_ = new QPushButton("检查更新", about);
    connect(settingsCheckBtn_, &QPushButton::clicked, this,
            [this] { checkForUpdates(true); });
    updateRow->addWidget(settingsCheckBtn_);
    settingsDownloadBtn_ = new QPushButton(about);
    connect(settingsDownloadBtn_, &QPushButton::clicked, this,
            [this, &dialog] {
        // Close Settings first (saving font edits via accept),
        // then download with its own progress dialog.
        settingsDownloadRequested_ = true;
        dialog.accept();
    });
    updateRow->addWidget(settingsDownloadBtn_);
    settingsNotesBtn_ = new QPushButton("发行说明", about);
    connect(settingsNotesBtn_, &QPushButton::clicked, this, [this] {
        if (!update_.notesUrl.isEmpty())
            QDesktopServices::openUrl(QUrl(update_.notesUrl));
    });
    updateRow->addWidget(settingsNotesBtn_);
    updateRow->addStretch();
    aboutLayout->addLayout(updateRow);
    settingsUpdateStatus_ = new QLabel(about);
    settingsUpdateStatus_->setWordWrap(true);
    qint64 lastCheck = settings.value("update/lastCheck", 0).toLongLong();
    settingsUpdateStatus_->setText(
        updateAvailable_
            ? "发现新版本 v" + update_.version + "（当前 v" +
                  currentVersion() + "）"
            : lastCheck > 0
                  ? "上次检查：" +
                        QDateTime::fromSecsSinceEpoch(lastCheck)
                            .toString("yyyy-MM-dd HH:mm")
                  : "尚未检查过更新");
    aboutLayout->addWidget(settingsUpdateStatus_);
    refreshUpdateUi();
    auto *diagTitle = new QLabel("诊断", about);
    QFont diagFont = diagTitle->font();
    diagFont.setBold(true);
    diagTitle->setFont(diagFont);
    diagTitle->setContentsMargins(0, 18, 0, 2);
    aboutLayout->addWidget(diagTitle);
    // Toast identity: the one piece of shell state we write.
    QString shortcutPath;
    bool identityOk = win_toast::identityInstalled(&shortcutPath);
    auto *identityLabel = new QLabel(
        QString("通知身份：%1（开始菜单快捷方式 %2）")
            .arg(QString::fromLatin1(win_toast::appUserModelId()),
                 identityOk ? "已创建" : "未创建"),
        about);
    identityLabel->setToolTip(shortcutPath);
    aboutLayout->addWidget(identityLabel);
    // No repair button (v0.21.0): the shortcut is created /
    // repaired automatically on startup (initNotifications).
    // Hidden perf instrumentation (perf_log.h): off by
    // default, zero overhead while off. Env RUNNER_QT_PERF
    // overrides this checkbox for the current run.
    auto *perfCheck = new QCheckBox(
        "性能日志（诊断，写入 perf.log）", about);
    perfCheck->setChecked(perf_log::settingEnabled());
    perfCheck->setToolTip(
        "记录 feed/paint/overview 耗时与各标签内存估计到\n" +
        perf_log::logPath() +
        "\n（上限 1 MiB，轮转 perf.log.1；环境变量 "
        "RUNNER_QT_PERF=1/0 可覆盖）");
    connect(perfCheck, &QCheckBox::toggled, this,
            [this](bool on) {
                saveSettingChecked("perf/enabled", on);
                perf_log::setEnabled(perf_log::resolveEnabled(
                    perf_log::envOverride(), on));
                applyPerfEnabled();
            });
    aboutLayout->addWidget(perfCheck);
    // Bottom spring: content hugs the top, extra height
    // collects below (boss report v0.23.14: About page had
    // no stretch, widgets spread over the full height).
    // Other pages audited: 终端/智能体/通知 have addStretch,
    // 账户/快捷键 fill via stretch-factor table widgets.
    aboutLayout->addStretch(1);
    // 快捷键 (own page, v0.23.10): full table; About no
    // longer carries a short list or README link.
    auto *shortcutsPage = new QWidget(pages);
    auto *scLayout = new QVBoxLayout(shortcutsPage);
    scLayout->setContentsMargins(20, 16, 20, 16);
    auto *scTitle = new QLabel("快捷键", shortcutsPage);
    QFont scFont = scTitle->font();
    scFont.setBold(true);
    scTitle->setFont(scFont);
    scLayout->addWidget(scTitle);
    // Customizable bindings (boss 2026-12-25): click a field
    // and press the combination; empty = unbound. Conflicts
    // with built-ins or each other are rejected with the
    // reason shown, and the previous binding is restored.
    auto *customTitle = new QLabel("自定义快捷键", shortcutsPage);
    QFont customFont = customTitle->font();
    customFont.setBold(true);
    customTitle->setFont(customFont);
    customTitle->setContentsMargins(0, 10, 0, 2);
    scLayout->addWidget(customTitle);
    auto *customNote = new QLabel(
        "在当前标签所在节点新建（无标签时为本机）。必须带 Ctrl 或 Alt；"
        "清空即禁用。默认 Alt+T 新建 cmd 终端。",
        shortcutsPage);
    customNote->setWordWrap(true);
    scLayout->addWidget(customNote);
    auto *customError = new QLabel(shortcutsPage);
    customError->setWordWrap(true);
    customError->setStyleSheet("color: #c0392b;");
    customError->hide();
    for (const auto &action : shortcut_logic::actions()) {
        auto *row = new QHBoxLayout;
        auto *label = new QLabel(
            QString::fromUtf8(action.label), shortcutsPage);
        label->setMinimumWidth(220);
        row->addWidget(label);
        auto *edit = new QKeySequenceEdit(shortcutsPage);
        edit->setKeySequence(
            QKeySequence(customShortcuts_.value(action.id)));
        edit->setToolTip("点击后按组合键；Backspace 清空");
        row->addWidget(edit, 1);
        auto *clear = new QPushButton("清除", shortcutsPage);
        row->addWidget(clear);
        scLayout->addLayout(row);
        QString id = QString::fromLatin1(action.id);
        connect(clear, &QPushButton::clicked, this,
                [this, edit, id, customError] {
                    edit->clear();
                    customShortcuts_[id] = QString();
                    saveSettingChecked("shortcuts/" + id,
                                       QString());
                    customError->hide();
                });
        connect(edit, &QKeySequenceEdit::editingFinished, this,
                [this, edit, id, customError] {
                    QString seq = edit->keySequence().toString(
                        QKeySequence::PortableText);
                    // Keep a single combination.
                    if (seq.contains(", "))
                        seq = seq.section(", ", 0, 0);
                    std::vector<std::pair<std::string,
                                          std::string>> custom;
                    for (auto it = customShortcuts_.begin();
                         it != customShortcuts_.end(); ++it)
                        custom.push_back(
                            {it.key().toStdString(),
                             it.value().toStdString()});
                    std::string reason = shortcut_logic::validate(
                        seq.toStdString());
                    if (reason.empty())
                        reason = shortcut_logic::conflict(
                            id.toStdString(), seq.toStdString(),
                            custom);
                    if (!reason.empty()) {
                        customError->setText(
                            QString::fromUtf8(reason.c_str()));
                        customError->show();
                        QSignalBlocker blocker(edit);
                        edit->setKeySequence(QKeySequence(
                            customShortcuts_.value(id)));
                        return;
                    }
                    customError->hide();
                    customShortcuts_[id] = seq;
                    saveSettingChecked("shortcuts/" + id, seq);
                    QSignalBlocker blocker(edit);
                    edit->setKeySequence(QKeySequence(seq));
                });
    }
    scLayout->addWidget(customError);
    auto *builtinTitle = new QLabel("内置快捷键", shortcutsPage);
    QFont builtinFont = builtinTitle->font();
    builtinFont.setBold(true);
    builtinTitle->setFont(builtinFont);
    builtinTitle->setContentsMargins(0, 14, 0, 2);
    scLayout->addWidget(builtinTitle);
    QVector<QPair<QString, QString>> shortcuts;
    for (const auto &kv : settings_logic::fullShortcuts())
        shortcuts.append({QString::fromUtf8(kv.first.c_str()),
                          QString::fromUtf8(kv.second.c_str())});
    auto *shortcutTable = new QTableWidget(
        int(shortcuts.size()), 2, shortcutsPage);
    shortcutTable->setHorizontalHeaderLabels({"快捷键", "功能"});
    shortcutTable->horizontalHeader()->setSectionResizeMode(
        0, QHeaderView::ResizeToContents);
    shortcutTable->horizontalHeader()->setSectionResizeMode(
        1, QHeaderView::Stretch);
    shortcutTable->verticalHeader()->hide();
    shortcutTable->verticalHeader()->setDefaultSectionSize(26);
    shortcutTable->setEditTriggers(
        QAbstractItemView::NoEditTriggers);
    shortcutTable->setSelectionMode(QAbstractItemView::NoSelection);
    shortcutTable->setFocusPolicy(Qt::NoFocus);
    for (int r = 0; r < shortcuts.size(); ++r) {
        shortcutTable->setItem(
            r, 0, new QTableWidgetItem(shortcuts[r].first));
        shortcutTable->setItem(
            r, 1, new QTableWidgetItem(shortcuts[r].second));
    }
    scLayout->addWidget(shortcutTable, 1);
    pages->insertWidget(settings_logic::kShortcutsPage,
                        shortcutsPage);
    pages->insertWidget(settings_logic::kAboutPage, about);

    int startPage = settings_logic::resolvePage(page);
    navGroup->button(startPage)->setChecked(true);
    pages->setCurrentIndex(startPage);
    auto *outer = new QVBoxLayout;
    outer->setContentsMargins(0, 0, 0, 0);
    outer->addWidget(body, 1);
    auto *buttons = new QDialogButtonBox(QDialogButtonBox::Close,
                                         &dialog);
    buttons->setContentsMargins(12, 8, 12, 12);
    connect(buttons, &QDialogButtonBox::rejected, &dialog,
            &QDialog::accept);
    outer->addWidget(buttons);
    dialog.contentLayout()->addLayout(outer);
    int dialogResult = dialog.exec();
    directTable_ = nullptr;
    directTableHosts_.clear();
    rebuildDirectTable_ = nullptr;
    settingsUpdateStatus_ = nullptr;
    settingsCheckBtn_ = nullptr;
    settingsDownloadBtn_ = nullptr;
    settingsNotesBtn_ = nullptr;
    Q_UNUSED(dialogResult);

    auto cell = [](QTableWidget *t, int r, int c) {
        auto *item = t->item(r, c);
        return item ? item->text().trimmed() : QString();
    };
    QVector<CustomAgent> agents;
    for (int r = 0; r < agentTable->rowCount(); ++r) {
        auto *first = agentTable->item(r, 0);
        if (first && first->data(Qt::UserRole).toString() == "builtin") continue;
        if (cell(agentTable, r, 0).isEmpty()) continue;
        agents.append({cell(agentTable, r, 0),
                       cell(agentTable, r, 1).isEmpty() ? "pi" : cell(agentTable, r, 1),
                       cell(agentTable, r, 2), cell(agentTable, r, 3)});
    }
    bool okAgents = saveCustomAgents(agents);
    QVector<CustomTerminal> terminals;
    for (int r = 0; r < termTable->rowCount(); ++r) {
        auto *first = termTable->item(r, 0);
        if (first && first->data(Qt::UserRole).toString() == "builtin") continue;
        if (cell(termTable, r, 0).isEmpty()) continue;
        terminals.append({cell(termTable, r, 0), cell(termTable, r, 1),
                          cell(termTable, r, 2)});
    }
    bool okTerminals = saveCustomTerminals(terminals);
    if (!okAgents || !okTerminals)
        showError("自定义定义保存失败，重启后可能丢失。");
    if (SessionPane *pane = focusedPane()) pane->term->setFocus();
    if (settingsDownloadRequested_) {
        settingsDownloadRequested_ = false;
        downloadUpdate();
    }
}
