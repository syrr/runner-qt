// MainWindow settings surface (split from main.cpp v0.23.31).
#include "main_window.h"
#include "settings_layout.h"
#include "settings_table.h"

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
                          ? QString::fromStdString(
                                settings_logic::localBackendText(
                                    backend_.toStdString()))
                          : "未运行");
            continue;
        }
        if (host == selfId_) {
            setCol(1, localEnabled_ ? "本机（同一节点）"
                                    : "本机（远程）");
            setCol(2, localEnabled_
                          ? QString::fromStdString(
                                settings_logic::localBackendText(
                                    backend_.toStdString()))
                          : "委托");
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
    pages->setObjectName("settingsContent");
    auto *navGroup = new QButtonGroup(nav);
    navGroup->setExclusive(true);
    // Official Runner shape: Remote access lives inside
    // the account page, not as its own category.
    // v0.21.0: 7 -> 5 pages; v0.23.6: 终端类型 moved from
    // 智能体 to the 终端 page; v0.23.9 nav order 终端/智能体/
    // 账户/通知/关于; v0.23.10 快捷键 own page before 关于;
    // 2026-12-27 通用 page first, holding 外观 + 启动 (boss:
    // they did not belong on the Terminal page).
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
        table->setHorizontalHeaderLabels(headers);
        table->horizontalHeader()->setSectionResizeMode(QHeaderView::Stretch);
        table->verticalHeader()->hide();
        table->verticalHeader()->setDefaultSectionSize(28);
        table->setSelectionBehavior(QAbstractItemView::SelectRows);
        // No inner scrollbar: height fits content, the page
        // frame scrolls (boss 2026-12-29 double scrollbar).
        settings_table::fitToContent(table, 150);
        v->addWidget(table);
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
    // 通用 page (2026-12-27): 外观 (theme + UI font) and 启动
    // (restore tabs), moved off the Terminal page. Built first
    // (nav index 0); the Terminal page follows below.
    auto *generalContent = new QWidget(pages);
    auto *generalLayout = new QVBoxLayout(generalContent);
    generalLayout->setContentsMargins(20, 16, 20, 16);
    generalLayout->addWidget(sectionHeading("外观", generalContent));
    auto *aForm = new QFormLayout;
    aForm->setContentsMargins(0, 0, 0, 0);
    aForm->setVerticalSpacing(8);
    auto *uiFamily = new QFontComboBox(generalContent);
    uiFamily->setFixedWidth(settings_logic::kInputWidth);
    uiFamily->setCurrentFont(QFont(settings.value("font/uiFamily", QApplication::font().family()).toString()));
    auto *uiSize = new QSpinBox(generalContent);
    uiSize->setFixedWidth(settings_logic::kInputWidth);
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
    auto *themeCombo = new QComboBox(generalContent);
    themeCombo->setFixedWidth(settings_logic::kInputWidth);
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
        generalContent);
    themeHint->setWordWrap(true);
    aForm->addRow(themeHint);
    aForm->addRow("界面字体", uiFamily);
    aForm->addRow("界面字号", uiSize);
    auto *restoreCheck = new QCheckBox("启动时恢复已打开的标签", generalContent);
    restoreCheck->setChecked(
        settings.value("window/restoreTabs", true).toBool());
    connect(restoreCheck, &QCheckBox::toggled, this,
            [saveSetting](bool on) {
                saveSetting("window/restoreTabs", on);
            });
    generalLayout->addLayout(aForm);
    {
        auto *startHead = sectionHeading("启动", generalContent);
        startHead->setContentsMargins(0, 18, 0, 2);
        generalLayout->addWidget(startHead);
    }
    generalLayout->addWidget(restoreCheck);
    {
        auto *confirmHead = sectionHeading("操作确认", generalContent);
        confirmHead->setContentsMargins(0, 18, 0, 2);
        generalLayout->addWidget(confirmHead);
    }
    // Same property as the stop/archive dialogs' 不再询问
    // checkbox (boss 2027-01-02): one key for both actions
    // and both surfaces, default on.
    auto *confirmStopArchiveCheck = new QCheckBox(
        "停止/归档会话前确认", generalContent);
    confirmStopArchiveCheck->setChecked(
        settings.value(settings_logic::kConfirmStopArchiveKey,
                       settings_logic::kConfirmStopArchiveDefault)
            .toBool());
    confirmStopArchiveCheck->setToolTip(
        "关闭后停止、归档会话直接执行，不再弹出确认对话框；"
        "确认对话框中勾选「不再询问」也会关闭此项");
    connect(confirmStopArchiveCheck, &QCheckBox::toggled, this,
            [saveSetting](bool on) {
                saveSetting(settings_logic::kConfirmStopArchiveKey,
                            on);
            });
    generalLayout->addWidget(confirmStopArchiveCheck);
    generalLayout->addStretch(1);
    makeScrollPage(generalContent, settings_logic::kGeneralPage);
    // 终端 page (scheme B, v0.23.9): 终端 groups first
    // （字体与配色 -> 光标 -> 选择与粘贴 -> 其他）, then 终端类型.
    auto *termContent = new QWidget(pages);
    auto *termLayout = new QVBoxLayout(termContent);
    termLayout->setContentsMargins(20, 16, 20, 16);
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
    termFamily->setFixedWidth(settings_logic::kInputWidth);
    termFamily->setFontFilters(QFontComboBox::MonospacedFonts);
    termFamily->setCurrentFont(QFont(settings.value("font/termFamily", termFont_.family()).toString()));
    auto *termSize = new QSpinBox(termPage);
    termSize->setFixedWidth(settings_logic::kInputWidth);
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
    lineHeight->setFixedWidth(settings_logic::kInputWidth);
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
    cursorStyle->setFixedWidth(settings_logic::kInputWidth);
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
    delimiters->setFixedWidth(settings_logic::kInputWidth);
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
    scrollback->setFixedWidth(settings_logic::kInputWidth);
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
    bell->setFixedWidth(settings_logic::kInputWidth);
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
    makeScrollPage(notifyPage, settings_logic::kNotifyPage);
    // 账户页节点部分：本机开关 + 委托节点表（状态/线路）。
    // Remote access is delegated to the local official
    // runnerd; qt holds no account credential of its own.
    auto *directPage = new QWidget(pages);
    auto *dLayout = new QVBoxLayout(directPage);
    dLayout->setContentsMargins(0, 0, 0, 0);
    auto *localCheck = new QCheckBox(
        "连接本地 Runner 进程（本机节点）", directPage);
    localCheck->setChecked(localEnabled_);
    connect(localCheck, &QCheckBox::toggled, this, [this](bool on) {
        localEnabled_ = on;
        sendCommand({{"cmd", "setLocalEnabled"}, {"enabled", on}});
        if (rebuildDirectTable_) rebuildDirectTable_();
        refreshSessionUi();
    });
    dLayout->addWidget(localCheck);
    // 本机 backend switch (own-daemon P3): official
    // delegate (default, unchanged) vs runner-qt's own
    // --daemon for host "local". Remote nodes delegate
    // through the official Runner either way until the
    // companion driver lands. Persisted in core state +
    // QSettings backend/mode; neither daemon is stopped
    // by switching, sessions on both keep running.
    {
        auto *heading = sectionHeading("本机后端", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *backendCombo = new QComboBox(directPage);
        backendCombo->setFixedWidth(settings_logic::kInputWidth);
        backendCombo->addItems(
            {"官方 Runner（委托，默认）", "自有 daemon（runner-qt --daemon）"});
        backendCombo->setCurrentIndex(settings_logic::backendIndex(
            backend_.toStdString()));
        connect(backendCombo, &QComboBox::currentIndexChanged,
                this, [this](int index) {
            backend_ = QString::fromStdString(
                settings_logic::backendName(index));
            saveSettingChecked("backend/mode", backend_);
            sendCommand({{"cmd", "setBackend"},
                         {"backend", backend_}});
            if (rebuildDirectTable_) rebuildDirectTable_();
            refreshSessionUi();
            showToast(backend_ == "own"
                ? "本机已切换到自有 daemon（远程仍委托官方 Runner）"
                : "本机已切换到官方 Runner");
        });
        dLayout->addWidget(backendCombo);
        auto *note = settings_layout::wrapLabel(
            "自有 daemon 随切换自动启动（同一 exe 的 --daemon），"
            "GUI 退出或切回官方后会话仍保留，切换后本机会话列表以新后端为准、切回可见原会话；远程节点在 companion "
            "驱动完成前仍经官方 Runner 委托。停止自有 daemon 会结束"
            "其全部会话；当前后端为自有 daemon 时停止后会自动重启"
            "（可用于更新 daemon 版本）。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
        auto *row = new QHBoxLayout;
        auto *stopBtn = new QPushButton("停止自有 daemon", directPage);
        connect(stopBtn, &QPushButton::clicked, this, [this] {
            auto answer = QMessageBox::question(
                this, "停止自有 daemon",
                "停止会结束自有 daemon 的全部会话。\n\n确定停止？",
                QMessageBox::Yes | QMessageBox::No,
                QMessageBox::No);
            if (answer != QMessageBox::Yes) return;
            // rq_daemon_stop blocks on the pipe; keep the
            // UI thread out of it.
            std::thread([this, self = QPointer<MainWindow>(this)] {
                int rc = rq_daemon_stop();
                QMetaObject::invokeMethod(
                    this,
                    [this, rc, self] {
                        if (!self) return;
                        showToast(rc == 0
                            ? "自有 daemon 已停止"
                            : "自有 daemon 未运行或停止失败");
                    },
                    Qt::QueuedConnection);
            }).detach();
        });
        row->addWidget(stopBtn);
        row->addStretch();
        dLayout->addLayout(row);
    }
    {
        auto *heading = sectionHeading("远程后端", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *remoteCombo = new QComboBox(directPage);
        remoteCombo->setFixedWidth(settings_logic::kInputWidth);
        remoteCombo->addItems(
            {"官方 Runner（委托，默认）", "自有 companion client"});
        remoteCombo->setCurrentIndex(settings_logic::backendIndex(
            remoteBackend_.toStdString()));
        connect(remoteCombo, &QComboBox::currentIndexChanged,
                this, [this](int index) {
            remoteBackend_ = QString::fromStdString(
                settings_logic::backendName(index));
            saveSettingChecked("backend/remoteMode", remoteBackend_);
            sendCommand({{"cmd", "setRemoteBackend"},
                         {"backend", remoteBackend_}});
            if (rebuildDirectTable_) rebuildDirectTable_();
            refreshSessionUi();
            showToast(remoteBackend_ == "own"
                ? "远程已切换到自有 companion client（需自有身份配对）"
                : "远程已切换到官方 Runner 委托");
        });
        dLayout->addWidget(remoteCombo);
        auto *note = settings_layout::wrapLabel(
            "自有 client 在自有 daemon 内运行，复用其身份与配对；"
            "同一节点只走一条路。切回委托不删除自有配对。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
    }
    // Companion host (own-daemon P1): the own daemon can
    // serve this machine to other devices directly and/or
    // via relay. Persisted in core state (authoritative
    // for the daemon, read in own_host::maybe_start) +
    // QSettings companion/* mirror read back here at
    // settings build (the core settings event also carries
    // companionEnabled/companionDirect). Default off = no
    // listener; changes apply on daemon restart.
    {
        auto *heading = sectionHeading("companion host", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *companionCheck = new QCheckBox(
            "启用自有 companion host（直连/relay）", directPage);
        companionCheck->setChecked(
            settings.value("companion/enabled", false).toBool());
        auto *directRow = new QHBoxLayout;
        auto *directLabel = new QLabel("直连地址", directPage);
        auto *companionDirect = new QLineEdit(directPage);
        companionDirect->setFixedWidth(
            settings_logic::kInputWidth);
        companionDirect->setPlaceholderText(
            "0.0.0.0:41920（留空 = 仅 relay）");
        companionDirect->setText(
            settings.value("companion/direct", "").toString());
        directRow->addWidget(directLabel);
        directRow->addWidget(companionDirect);
        directRow->addStretch();
        // Loose ip:port check (empty = relay only): IPv4
        // literal or [IPv6], port 1-65535. The daemon
        // parses it as a socket address and logs/skips a
        // malformed value rather than failing relay.
        auto validDirect = [](const QString &text) {
            QString v = text.trimmed();
            if (v.isEmpty()) return true;
            int colon = v.lastIndexOf(':');
            if (colon <= 0 || colon == v.size() - 1)
                return false;
            QString host = v.left(colon);
            bool ok = false;
            int port = v.mid(colon + 1).toInt(&ok);
            if (!ok || port < 1 || port > 65535) return false;
            if (host.startsWith('[') && host.endsWith(']'))
                return host.contains(':');
            for (QChar c : host)
                if (!c.isDigit() && c != '.') return false;
            return host.contains('.');
        };
        auto saveCompanion = [this, companionCheck,
                              companionDirect, validDirect] {
            bool on = companionCheck->isChecked();
            QString direct = companionDirect->text().trimmed();
            // Never persist a half-typed invalid address
            // (e.g. toggling the checkbox mid-edit).
            if (!validDirect(direct))
                direct = QSettings()
                             .value("companion/direct", "")
                             .toString();
            saveSettingChecked("companion/enabled", on);
            saveSettingChecked("companion/direct", direct);
            sendCommand({{"cmd", "setCompanion"},
                         {"enabled", on},
                         {"direct", direct}});
        };
        connect(companionCheck, &QCheckBox::toggled, this,
                [saveCompanion](bool) { saveCompanion(); });
        connect(companionDirect, &QLineEdit::editingFinished,
                this,
                [this, companionDirect, validDirect,
                 saveCompanion] {
                    if (!validDirect(companionDirect->text())) {
                        showError(
                            "直连地址格式应为 ip:port"
                            "（如 0.0.0.0:41920），"
                            "留空表示仅 relay。");
                        QSignalBlocker blocker(companionDirect);
                        companionDirect->setText(
                            QSettings()
                                .value("companion/direct", "")
                                .toString());
                        return;
                    }
                    {
                        QSignalBlocker blocker(companionDirect);
                        companionDirect->setText(
                            companionDirect->text().trimmed());
                    }
                    saveCompanion();
                });
        dLayout->addWidget(companionCheck);
        dLayout->addLayout(directRow);
        auto *note = settings_layout::wrapLabel(
            "默认关闭，不监听任何端口。修改在自有 daemon 重启后"
            "生效（用上方「停止自有 daemon」停止；当前后端为自有 "
            "daemon 时停止后会自动重启并应用新设置）。直连地址"
            "留空 = 仅 relay，不开直连监听。环境变量 "
            "RQ_COMPANION=1/0、RQ_COMPANION_DIRECT 可覆盖此设置。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
    }
    // Own enrollment (P1): register the own daemon's
    // identity with the hub via device code. Default
    // not enrolled; nothing starts until 开始注册 is
    // clicked. The daemon owns the flow + credential;
    // this section only renders `enrollment` events and
    // sends enrollment* commands. Status is queried
    // when the account page is shown (connect-or-spawn
    // the own daemon; companion host itself stays
    // default off and is toggled above).
    {
        auto *heading = sectionHeading("自有身份注册", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *status = settings_layout::wrapLabel(
            "尚未查询注册状态", directPage);
        dLayout->addWidget(status);
        auto *detail =
            settings_layout::wrapLabel(QString(), directPage);
        detail->setTextInteractionFlags(
            Qt::TextSelectableByMouse);
        detail->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(detail);
        auto *startBtn = new QPushButton("开始注册", directPage);
        auto *openBtn =
            new QPushButton("打开授权页面", directPage);
        auto *cancelBtn = new QPushButton("取消", directPage);
        auto *confirmBtn =
            new QPushButton("确认账号", directPage);
        auto *rejectBtn = new QPushButton("拒绝", directPage);
        auto *pauseBtn =
            new QPushButton("暂停 relay", directPage);
        auto *resumeBtn =
            new QPushButton("恢复 relay", directPage);
        auto *signOutBtn =
            new QPushButton("注销自有身份", directPage);
        auto *refreshBtn =
            new QPushButton("刷新状态", directPage);
        // Two rows (5 + 4): all 9 in one row need ~768px,
        // wider than the 650px content area, and the right
        // buttons were clipped (boss 2027-01-02).
        dLayout->addLayout(settings_layout::buttonRow(
            {startBtn, openBtn, cancelBtn, confirmBtn,
             rejectBtn}));
        dLayout->addLayout(settings_layout::buttonRow(
            {pauseBtn, resumeBtn, signOutBtn, refreshBtn}));
        connect(startBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentStart"},
                         {"host", ""}});
        });
        connect(openBtn, &QPushButton::clicked, this, [this] {
            QString url =
                enrollment_["verificationUriComplete"].toString();
            if (url.isEmpty())
                url = enrollment_["verificationUri"].toString();
            // Daemon already validated same-origin with
            // the hub; re-check the scheme before handing
            // it to the shell.
            if (url.startsWith("https://") ||
                url.startsWith("http://"))
                QDesktopServices::openUrl(QUrl(url));
        });
        connect(cancelBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentCancel"},
                         {"host", ""}});
        });
        connect(confirmBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentConfirm"},
                         {"host", ""}, {"accept", true}});
        });
        connect(rejectBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentConfirm"},
                         {"host", ""}, {"accept", false}});
        });
        connect(pauseBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentPause"},
                         {"host", ""}, {"paused", true}});
        });
        connect(resumeBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentPause"},
                         {"host", ""}, {"paused", false}});
        });
        connect(signOutBtn, &QPushButton::clicked, this, [this] {
            auto answer = QMessageBox::question(
                this, "注销自有身份",
                "注销会删除本机保存的自有注册凭据，并向 hub "
                "注销这台电脑（不影响官方 Runner 的登录）。\n"
                "本机身份与配对保留，重新注册后指纹不变。\n\n"
                "确定注销？",
                QMessageBox::Yes | QMessageBox::No,
                QMessageBox::No);
            if (answer != QMessageBox::Yes) return;
            sendCommand({{"cmd", "enrollmentSignOut"},
                         {"host", ""}});
        });
        connect(refreshBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "enrollmentStatus"},
                         {"host", ""}});
        });
        auto refreshUi = [this, status, detail, startBtn,
                          openBtn, cancelBtn, confirmBtn,
                          rejectBtn, pauseBtn, resumeBtn,
                          signOutBtn, refreshBtn] {
            QString state = enrollment_["state"].toString();
            bool paused = enrollment_["paused"].toBool();
            bool activated = enrollment_["activated"].toBool();
            QString text = QString::fromStdString(
                settings_logic::enrollmentStatusText(
                    state.toStdString(), paused, activated));
            QString error = enrollment_["error"].toString();
            if (!error.isEmpty()) text += "\n" + error;
            status->setText(text);
            QStringList lines;
            QString userCode =
                enrollment_["userCode"].toString();
            if (!userCode.isEmpty())
                lines.append("用户码：" + userCode);
            QString uri =
                enrollment_["verificationUriComplete"].toString();
            if (uri.isEmpty())
                uri = enrollment_["verificationUri"].toString();
            if (!uri.isEmpty())
                lines.append("授权页面：" + uri);
            qint64 expiresAt =
                enrollment_["expiresAtSecs"].toVariant()
                    .toLongLong();
            if (expiresAt > 0)
                lines.append(
                    "授权过期：" +
                    QDateTime::fromSecsSinceEpoch(expiresAt)
                        .toString("yyyy-MM-dd HH:mm:ss"));
            QJsonObject account =
                enrollment_["account"].toObject();
            QString user = QString::fromStdString(
                settings_logic::accountUserText(
                    account["displayName"].toString()
                        .toStdString(),
                    account["username"].toString()
                        .toStdString()));
            if (!user.isEmpty())
                lines.append("账号：" + user);
            QString hostName =
                enrollment_["hostName"].toString();
            if (!hostName.isEmpty())
                lines.append("本机名称：" + hostName);
            QString origin = enrollment_["origin"].toString();
            if (!origin.isEmpty())
                lines.append("服务：" + origin);
            QString fingerprint =
                enrollment_["fingerprint"].toString();
            if (!fingerprint.isEmpty())
                lines.append("指纹：" + fingerprint);
            detail->setText(lines.join("\n"));
            detail->setVisible(!lines.isEmpty());
            auto buttons = settings_logic::enrollmentButtons(
                state.toStdString(), paused, !uri.isEmpty());
            startBtn->setEnabled(buttons.start);
            openBtn->setEnabled(buttons.openUrl);
            cancelBtn->setEnabled(buttons.cancel);
            confirmBtn->setEnabled(buttons.confirm);
            rejectBtn->setEnabled(buttons.reject);
            pauseBtn->setEnabled(buttons.pause);
            resumeBtn->setEnabled(buttons.resume);
            signOutBtn->setEnabled(buttons.signOut);
            refreshBtn->setEnabled(buttons.refresh);
        };
        refreshEnrollmentUi_ = refreshUi;
        refreshUi();
        // Query on first show of the account page (and
        // every return to it): spawns/connects the own
        // daemon only then, never at app startup.
        connect(navGroup, &QButtonGroup::idClicked, this,
                [this](int id) {
                    if (id == settings_logic::kAccountPage) {
                        sendCommand(
                            {{"cmd", "enrollmentStatus"},
                             {"host", ""}});
                        sendCommand(
                            {{"cmd", "pairingLinkStatus"},
                             {"host", ""}});
                    }
                });
        auto *note = settings_layout::wrapLabel(
            "默认未注册，不会自动注册。点击「开始注册」后，"
            "自有 daemon 会生成本机身份并向 hub 申请用户码；"
            "在浏览器打开授权页面、登录并批准这台电脑后，"
            "回到这里确认账号。注册凭据只保存在自有 daemon "
            "的身份库中，界面不显示、日志不记录。注册后账号"
            "目录里会多一台自有电脑，与官方 Runner 的登录"
            "互不影响；relay 上线还需上方 companion host "
            "启用（默认关闭）。暂停 relay 只断开 relay "
            "上线，不注销、不影响直连与远程 client。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
    }
    // Link pairing (P1): one-time runner://pair link
    // for a new device (Runner15 / another runner-qt).
    // The daemon owns the window (300 s, single use);
    // this section only renders `pairingLink` events
    // and sends pairingLink* commands. Requires the
    // companion host above to be running.
    {
        auto *heading = sectionHeading("设备配对链接", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *status = settings_layout::wrapLabel(
            "配对窗口未打开", directPage);
        dLayout->addWidget(status);
        auto *linkLabel =
            settings_layout::wrapLabel(QString(), directPage);
        linkLabel->setTextInteractionFlags(
            Qt::TextSelectableByMouse);
        linkLabel->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(linkLabel);
        auto *row = new QHBoxLayout;
        auto *openBtn =
            new QPushButton("生成配对链接", directPage);
        auto *copyBtn =
            new QPushButton("复制链接", directPage);
        auto *closeBtn =
            new QPushButton("关闭窗口", directPage);
        for (auto *btn : {openBtn, copyBtn, closeBtn})
            row->addWidget(btn);
        row->addStretch();
        dLayout->addLayout(row);
        connect(openBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "pairingLinkOpen"},
                         {"host", ""}});
        });
        connect(copyBtn, &QPushButton::clicked, this, [this] {
            QString link = pairingLink_["link"].toString();
            if (!link.isEmpty())
                QGuiApplication::clipboard()->setText(link);
        });
        connect(closeBtn, &QPushButton::clicked, this, [this] {
            sendCommand({{"cmd", "pairingLinkClose"},
                         {"host", ""}});
        });
        auto refreshUi = [this, status, linkLabel, copyBtn,
                          closeBtn] {
            QString state = pairingLink_["state"].toString();
            QString link = pairingLink_["link"].toString();
            QString text = QString::fromStdString(
                settings_logic::pairingLinkStatusText(
                    state.toStdString(), !link.isEmpty()));
            QString error = pairingLink_["error"].toString();
            if (!error.isEmpty()) text += "\n" + error;
            QStringList routes;
            for (const auto &r :
                 pairingLink_["routes"].toArray())
                routes.append(r.toString());
            if (state == "open") {
                qint64 expiresAt =
                    pairingLink_["expiresAtSecs"].toVariant()
                        .toLongLong();
                if (expiresAt > 0)
                    text += "\n过期：" +
                        QDateTime::fromSecsSinceEpoch(expiresAt)
                            .toString("yyyy-MM-dd HH:mm:ss");
                text += routes.isEmpty()
                    ? "\n链接未带直连/relay 地址：新设备需能"
                      "从账号目录找到这台电脑"
                    : "\n可用路由：" + routes.join("、");
            }
            status->setText(text);
            linkLabel->setText(link);
            linkLabel->setVisible(!link.isEmpty());
            copyBtn->setEnabled(!link.isEmpty());
            closeBtn->setEnabled(state == "open");
        };
        refreshPairingLinkUi_ = refreshUi;
        refreshUi();
        auto *note = settings_layout::wrapLabel(
            "在新设备上打开链接即可配对（直连或 relay 均可，"
            "不依赖 PIN）。链接 5 分钟内有效、只能用一次，"
            "连续输错 5 次窗口作废；重新生成会使旧链接失效。"
            "链接含一次性 secret，不要发给不信任的人。"
            "生成前需先启用上方 companion host 并重启自有 "
            "daemon；relay 路由还需完成上方自有身份注册。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
    }
    // runnerd management (boss 2026-12-31): process/IPC
    // status, start (exe-dir copy / official copy / upstream
    // download), takeover restart.
    {
        auto *heading = sectionHeading("runnerd 进程", directPage);
        heading->setContentsMargins(0, 14, 0, 2);
        dLayout->addWidget(heading);
        auto *status = settings_layout::wrapLabel(
            runnerdStatusText_.isEmpty()
                ? QStringLiteral("正在检查…")
                : runnerdStatusText_,
            directPage);
        settingsRunnerdStatus_ = status;
        dLayout->addWidget(status);
        auto *row = new QHBoxLayout;
        auto *refreshBtn = new QPushButton("刷新状态", directPage);
        auto *startBtn = new QPushButton("启动 runnerd", directPage);
        auto *restartBtn =
            new QPushButton("重启 runnerd", directPage);
        connect(refreshBtn, &QPushButton::clicked, this,
                [this] { refreshRunnerdStatus(); });
        connect(startBtn, &QPushButton::clicked, this,
                [this] { startRunnerdClicked(); });
        connect(restartBtn, &QPushButton::clicked, this,
                [this] { restartRunnerdClicked(); });
        row->addWidget(refreshBtn);
        row->addWidget(startBtn);
        row->addWidget(restartBtn);
        row->addStretch();
        dLayout->addLayout(row);
        auto *note = settings_layout::wrapLabel(
            "IPC 应答时保持现有连接逻辑；未运行时优先启动 exe "
            "目录下的 runnerd.exe，缺失时从官方 Runner 安装复制，"
            "仍缺失时下载 upstream 官方安装包获取。重启会停止全部"
            "会话，官方 Runner 连接中会被拒绝。",
            directPage);
        note->setForegroundRole(QPalette::Mid);
        dLayout->addWidget(note);
        refreshRunnerdStatus();
    }
    auto *directTable = new QTableWidget(0, 3, directPage);
    directTable->setHorizontalHeaderLabels(
        {"节点", "状态", "当前线路"});
    directTable->horizontalHeader()->setSectionResizeMode(
        QHeaderView::Stretch);
    directTable->verticalHeader()->hide();
    directTable->verticalHeader()->setDefaultSectionSize(28);
    directTable->setSelectionBehavior(QAbstractItemView::SelectRows);
    settings_table::fitToContent(directTable, 150);
    directTable_ = directTable;
    // Same node set and order as the Add Session picker
    // (orderedHosts: 本机 -> 在线已配对 -> 在线未配对 ->
    // 离线), rebuilt live on nodes events while open.
    auto rebuildRows = [this, directTable] {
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
            for (int c = 1; c < 3; ++c) {
                auto *item = new QTableWidgetItem("");
                item->setFlags(item->flags() &
                               ~Qt::ItemIsEditable);
                directTable->setItem(r, c, item);
            }
            if (id == selected) directTable->setCurrentCell(r, 0);
        }
        refreshDirectTable();
    };
    rebuildDirectTable_ = rebuildRows;
    rebuildRows();
    dLayout->addWidget(directTable);
    auto *unpairRow = new QHBoxLayout;
    auto *pairBtn = new QPushButton("配对选中节点", directPage);
    pairBtn->setEnabled(false);
    auto updatePairButtons = [this, directTable, pairBtn] {
        int r = directTable->currentRow();
        QString host = directTableHosts_.value(r);
        bool remote = r >= 0 && host != "local" && host != selfId_;
        pairBtn->setEnabled(remote && !pairedIds_.contains(host) &&
                            hostOnline_.value(host));
    };
    connect(directTable, &QTableWidget::itemSelectionChanged,
            directPage, updatePairButtons);
    connect(pairBtn, &QPushButton::clicked, this,
            [this, directTable] {
                QString host = directTableHosts_.value(
                    directTable->currentRow());
                if (!host.isEmpty()) promptPin(host, QString());
            });
    unpairRow->addWidget(pairBtn);
    auto *pairNote = settings_layout::wrapLabel(
        "解除配对 / 账号与线路管理请在官方 Runner 中进行",
        directPage);
    pairNote->setForegroundRole(QPalette::Mid);
    unpairRow->addWidget(pairNote);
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
        // Enable first, fixed width (boss 2027-01-01).
        detected->setHorizontalHeaderLabels(
            {"启用", "智能体", "状态", "路径"});
        detected->horizontalHeader()->setSectionResizeMode(
            0, QHeaderView::Fixed);
        detected->setColumnWidth(0, 52);
        detected->horizontalHeader()->setSectionResizeMode(
            1, QHeaderView::ResizeToContents);
        detected->horizontalHeader()->setSectionResizeMode(
            2, QHeaderView::ResizeToContents);
        detected->horizontalHeader()->setSectionResizeMode(
            3, QHeaderView::Stretch);
        detected->verticalHeader()->hide();
        detected->verticalHeader()->setDefaultSectionSize(28);
        detected->setEditTriggers(QAbstractItemView::NoEditTriggers);
        detected->setSelectionMode(QAbstractItemView::NoSelection);
        settings_table::fitToContent(detected, 180);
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
                detected->setItem(r, 1,
                                  new QTableWidgetItem(d.spec.label));
                auto *state = new QTableWidgetItem(
                    d.found() ? "已检测到" : "未找到");
                state->setForeground(d.found()
                                         ? uitheme::statusGreen()
                                         : uitheme::muted());
                detected->setItem(r, 2, state);
                auto *path = new QTableWidgetItem(d.path);
                path->setToolTip(d.path);
                detected->setItem(r, 3, path);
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
                detected->setCellWidget(r, 0, enable);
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
    // 账户与远程访问：委托状态 + 本机开关 + 节点表。
    auto *account = new QWidget(pages);
    auto *accLayout = new QVBoxLayout(account);
    accLayout->setContentsMargins(20, 16, 20, 16);
    auto *accTitle = new QLabel("账户与远程访问", account);
    QFont accFont = accTitle->font();
    accFont.setBold(true);
    accTitle->setFont(accFont);
    accLayout->addWidget(accTitle);
    // Current user + login status (boss 2026-12-31), read-only
    // from daemon remote_status via delegate; qt holds no
    // credential and offers no login/logout management.
    auto *accForm = new QFormLayout;
    accForm->setContentsMargins(0, 0, 0, 0);
    auto accRow = [&](const QString &label, const QString &value) {
        auto *v = settings_layout::wrapLabel(
            value.isEmpty() ? "—" : value, account);
        v->setTextInteractionFlags(Qt::TextSelectableByMouse);
        accForm->addRow(label, v);
    };
    std::string state = remoteState_.toStdString();
    QString user = QString::fromStdString(settings_logic::accountUserText(
        accountDisplayName_.toStdString(),
        accountUser_.toStdString()));
    accRow("当前用户", user.isEmpty() ? "未登录" : user);
    accRow("登录状态", QString::fromStdString(
               settings_logic::loginStatusText(
                   state, !accountUser_.isEmpty() ||
                              !accountDisplayName_.isEmpty())));
    accRow("远程连接", QString::fromStdString(
               settings_logic::remoteConnectionText(state)));
    if (!hostName_.isEmpty()) accRow("本机节点", hostName_);
    if (!remoteOrigin_.isEmpty()) accRow("服务", remoteOrigin_);
    if (!remoteError_.isEmpty())
        accRow("最近错误", remoteError_ +
                   "（请在官方 Runner 中检查登录）");
    accLayout->addLayout(accForm);
    auto *accNote = settings_layout::wrapLabel(
        "委托本机官方 Runner 连接远程节点；登录与账户管理请在官方 Runner 中进行。",
        account);
    accLayout->addWidget(accNote);
    directPage->setParent(account);
    accLayout->addWidget(directPage, 1);
    makeScrollPage(account, settings_logic::kAccountPage);
    // 关于 (version + update + 诊断; shortcuts own page)
    auto *about = new QWidget(pages);
    auto *aboutLayout = new QVBoxLayout(about);
    aboutLayout->setContentsMargins(20, 16, 20, 16);
    auto *aboutLogo = new QLabel(about);
    aboutLogo->setPixmap(runnerIcon("app-icon.png").pixmap(48, 48));
    aboutLayout->addWidget(aboutLogo);
    aboutLayout->addWidget(new QLabel(
        QString("RunnerQt v%1\ncore %1 · abi %2\nQt 客户端，本机与远程均经本地官方 Runner 连接。")
            .arg(rq_core_version()).arg(rq_abi_version()), about));
    // 更新：自动检查开关（即时保存）+ 手动检查。检查到新版本
    // 立即下载，进度条内嵌本页（boss 2026-12-28：无下载按钮、
    // 无进度对话框）；下载校验完成后出「重启」按钮。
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
    settingsRestartBtn_ = new QPushButton("重启", about);
    connect(settingsRestartBtn_, &QPushButton::clicked, this,
            [this, &dialog] {
        // Close Settings first (accept saves the custom
        // agent/terminal tables), then apply + restart.
        settingsRestartRequested_ = true;
        dialog.accept();
    });
    updateRow->addWidget(settingsRestartBtn_);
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
    settingsUpdateProgress_ = new QWidget(about);
    auto *progressRow = new QHBoxLayout(settingsUpdateProgress_);
    progressRow->setContentsMargins(0, 0, 0, 0);
    settingsUpdateBar_ = new QProgressBar(settingsUpdateProgress_);
    settingsUpdateBar_->setRange(0, 100);
    settingsUpdateBar_->setValue(0);
    progressRow->addWidget(settingsUpdateBar_, 1);
    auto *cancelDownloadBtn =
        new QPushButton("取消下载", settingsUpdateProgress_);
    connect(cancelDownloadBtn, &QPushButton::clicked, this,
            [this] { cancelDownload(); });
    progressRow->addWidget(cancelDownloadBtn);
    aboutLayout->addWidget(settingsUpdateProgress_);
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
    settings_table::fitToContent(shortcutTable);
    scLayout->addWidget(shortcutTable);
    scLayout->addStretch(1);
    makeScrollPage(shortcutsPage, settings_logic::kShortcutsPage);
    makeScrollPage(about, settings_logic::kAboutPage);

    int startPage = settings_logic::resolvePage(page);
    navGroup->button(startPage)->setChecked(true);
    pages->setCurrentIndex(startPage);
    if (startPage == settings_logic::kAccountPage) {
        sendCommand({{"cmd", "enrollmentStatus"}, {"host", ""}});
        sendCommand({{"cmd", "pairingLinkStatus"}, {"host", ""}});
    }
    auto *outer = new QVBoxLayout;
    outer->setContentsMargins(0, 0, 0, 0);
    outer->addWidget(body, 1);
    auto *buttons = new QDialogButtonBox(QDialogButtonBox::Close,
                                         &dialog);
    buttons->setObjectName("settingsBottomBar");
    buttons->setContentsMargins(12, 8, 12, 12);
    connect(buttons, &QDialogButtonBox::rejected, &dialog,
            &QDialog::accept);
    outer->addWidget(buttons);
    dialog.contentLayout()->addLayout(outer);
    int dialogResult = dialog.exec();
    directTable_ = nullptr;
    directTableHosts_.clear();
    rebuildDirectTable_ = nullptr;
    refreshEnrollmentUi_ = nullptr;
    refreshPairingLinkUi_ = nullptr;
    settingsUpdateStatus_ = nullptr;
    settingsCheckBtn_ = nullptr;
    settingsRestartBtn_ = nullptr;
    settingsNotesBtn_ = nullptr;
    settingsUpdateBar_ = nullptr;
    settingsUpdateProgress_ = nullptr;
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
    // Download may have finished behind this modal dialog
    // (boss 2027-01-01): land on the top banner with its
    // 「重启更新」 button instead of requiring a trip back
    // into Settings → 关于.
    if (!settingsRestartRequested_ && updateDownloaded() &&
        update_logic::showDownloadedBanner(
            updateDismissedThisDownload_)) {
        refreshUpdateUi();
        if (updateBanner_) updateBanner_->show();
    }
    if (settingsRestartRequested_) {
        settingsRestartRequested_ = false;
        downloadOrRestartUpdate();
    }
}
