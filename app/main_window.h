#pragma once
// MainWindow declaration + shared UI helpers. Definitions are
// split by surface: main.cpp (core/session/update/notify),
// settings.cpp, picker.cpp, palette.cpp, tabs.cpp (v0.23.31
// split of the former 7.5k-line main.cpp; zero behaviour change).
// Runner Qt client, minimal layout: titlebar chat tabs over a
// full-window terminal; sessions are picked from the + popover.
// Rust core speaks to the local runnerd pipe (delegate-only);
// UI only exchanges JSON with it. Frameless chrome via
// FramelessWin.h.
#include <QAction>
#include <QApplication>
#include <QtPlugin>
// Static Qt: image-format plugins for OSC 1337 inline images
// (PNG is built into QtGui; JPEG/GIF/WebP are plugins).
#ifdef RQ_HAVE_JPEG_PLUGIN
Q_IMPORT_PLUGIN(QJpegPlugin)
#endif
#ifdef RQ_HAVE_GIF_PLUGIN
Q_IMPORT_PLUGIN(QGifPlugin)
#endif
#ifdef RQ_HAVE_WEBP_PLUGIN
Q_IMPORT_PLUGIN(QWebpPlugin)
#endif
#include <QClipboard>
#include <QCompleter>
#include <QCloseEvent>
#include <QCryptographicHash>
#include <QDateTime>
#include <QDesktopServices>
#include <QDialogButtonBox>
#include <QDir>
#include <QElapsedTimer>
#include <QDirIterator>
#include <QFile>
#include <QFileInfo>
#include <QFontComboBox>
#include <QFormLayout>
#include <QFrame>
#include <QIcon>
#include <QInputDialog>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QKeyEvent>
#include <QKeySequence>
#include <QKeySequenceEdit>
#include <QLabel>
#include <QLineEdit>
#include <QListView>
#include <QStandardItemModel>
#include <QMainWindow>
#include <QMenu>
#include <QMouseEvent>
#include <QNetworkAccessManager>
#include <QNetworkReply>
#include <QNetworkRequest>
#include <QPainter>
#include <QPointer>
#include <QProgressBar>
#include <QButtonGroup>
#include <QCheckBox>
#include <QMessageBox>
#include <QComboBox>
#include <QDoubleSpinBox>
#include <QPlainTextEdit>
#include <QProcess>
#include <QPushButton>
#include <QSet>
#include <QSettings>
#include <QSignalBlocker>
#include <QSpinBox>
#include <QSplitter>
#include <QStyleFactory>
#include <QStandardPaths>
#include <QScrollArea>
#include <QScrollBar>
#include <QStackedWidget>
#include <QStyledItemDelegate>
#include <QTabWidget>
#include <QTextEdit>
#include <QTableWidget>
#include <QHeaderView>
#include <QTimer>
#include <atomic>
#include <QAbstractButton>
#include <QUrl>
#include <QWindow>
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QToolButton>
#include <algorithm>
#include <functional>
#include <thread>
#include <memory>
#include <utility>

#include "FramelessWin.h"
#include "runner_qt_core.h"
#include "agent_discovery.h"
#include "notify_logic.h"
#include "win_toast.h"
#include "palette_logic.h"
#include "session_sort_logic.h"
#include "tabs_logic.h"
#include "terminal.h"
#include "update_logic.h"
#include "session_actions_logic.h"
#include "session_info.h"
#include "title_tabs.h"
#include "light_style.h"
#include "ui_theme.h"
#include <QStyleHints>
#include "unread_logic.h"
#include "glyph_cache.h"
#include "lazy_attach_logic.h"
#include "memory_guard_logic.h"
#include "controller_logic.h"
#include "pending_create_logic.h"
#include "shortcut_logic.h"
#include "scrollback_budget.h"
#include "perf_log.h"
#include "ime_log.h"
#include "create_log.h"
#include "overview_diff.h"
#include "single_instance.h"
#include "settings_logic.h"
#include "dpi_logic.h"
#include "session_title_logic.h"
#include "tab_prefs_logic.h"
#include <QThread>

// UI font with a sane fallback chain: the chosen family first
// (default Microsoft YaHei), then YaHei for CJK coverage, then
// Segoe UI. Terminal font stays monospace (Cascadia Mono default)
// and does not go through here.
inline QFont makeUiFont(const QString &family, int pointSize) {
    QStringList families;
    for (const QString &f : {family, QStringLiteral("Microsoft YaHei"),
                             QStringLiteral("Segoe UI")}) {
        if (!f.isEmpty() && !families.contains(f)) families.append(f);
    }
    QFont font;
    font.setFamilies(families);
    font.setPointSize(pointSize);
    return font;
}


inline void sendCommand(const QJsonObject &cmd) {
    QByteArray json = QJsonDocument(cmd).toJson(QJsonDocument::Compact);
    rq_command(json.constData());
}
// Key input fast path (v0.18.0): raw bytes straight into the
// core -- no QJsonObject/base64/QJsonDocument per key frame.
// Ordering, IME commits, bracketed paste and Kitty sequences
// are byte-identical to the old bridge; the core coalesces
// adjacent queued frames for the same session.
inline void sendInput(const QString &host, const QString &session,
                      const QByteArray &data) {
    if (data.isEmpty()) return;
    QByteArray hostUtf8 = host.toUtf8();
    QByteArray sessionUtf8 = session.toUtf8();
    rq_input(hostUtf8.constData(), sessionUtf8.constData(),
             reinterpret_cast<const unsigned char *>(data.constData()),
             size_t(data.size()));
}
inline int framelessMessage(QWidget *parent, const QString &title,
                            const QString &text, const QStringList &buttons,
                            bool *dontAskOut = nullptr) {
    frameless::Dialog dialog(parent, title);
    dialog.setMinimumWidth(360);
    auto *body = new QWidget(&dialog);
    auto *layout = new QVBoxLayout(body);
    layout->setContentsMargins(16, 14, 16, 14);
    auto *label = new QLabel(text, body);
    label->setWordWrap(true);
    layout->addWidget(label);
    QCheckBox *dontAsk = nullptr;
    if (dontAskOut) {
        dontAsk = new QCheckBox("不再询问", body);
        layout->addWidget(dontAsk);
    }
    auto *row = new QHBoxLayout;
    row->addStretch();
    int result = -1;
    for (int i = 0; i < buttons.size(); ++i) {
        auto *btn = new QPushButton(buttons[i], body);
        QObject::connect(btn, &QPushButton::clicked, &dialog,
                         [&dialog, &result, i] { result = i; dialog.accept(); });
        row->addWidget(btn);
    }
    layout->addLayout(row);
    dialog.contentLayout()->addWidget(body);
    dialog.exec();
    if (dontAskOut) *dontAskOut = dontAsk && dontAsk->isChecked();
    return result;
}

inline QString framelessInput(QWidget *parent, const QString &title,
                              const QString &label, const QString &initial,
                              bool *ok) {
    frameless::Dialog dialog(parent, title);
    dialog.setMinimumWidth(380);
    auto *body = new QWidget(&dialog);
    auto *layout = new QVBoxLayout(body);
    layout->setContentsMargins(16, 14, 16, 14);
    auto *caption = new QLabel(label, body);
    caption->setWordWrap(true);
    layout->addWidget(caption);
    auto *edit = new QLineEdit(initial, body);
    edit->selectAll();
    layout->addWidget(edit);
    auto *buttons = new QDialogButtonBox(
        QDialogButtonBox::Ok | QDialogButtonBox::Cancel, body);
    QObject::connect(buttons, &QDialogButtonBox::accepted, &dialog, &QDialog::accept);
    QObject::connect(buttons, &QDialogButtonBox::rejected, &dialog, &QDialog::reject);
    QObject::connect(edit, &QLineEdit::returnPressed, &dialog, &QDialog::accept);
    layout->addWidget(buttons);
    dialog.contentLayout()->addWidget(body);
    edit->setFocus();
    *ok = dialog.exec() == QDialog::Accepted;
    return edit->text();
}

// One session transition worth a Windows notification (collected
// per overview/status event, presented batched).
struct PendingNotification {
    notify_logic::Kind kind;
    QString host, session, title;
};

// QSettings save with visible failure: sync() + status check.
// Callers surface false to the user (toast/message) instead of
// silently losing settings (audit v0.23.30).
inline bool syncSettings(QSettings &settings) {
    settings.sync();
    return settings.status() == QSettings::NoError;
}

// Stop/archive confirmation gate (boss 2027-01-02): the
// Settings checkbox and this dialog's 不再询问 checkbox
// share settings_logic::kConfirmStopArchiveKey -- one
// property for both actions and both surfaces. Off means
// execute directly; ticking 不再询问 and confirming turns
// it off (cancelling saves nothing, like confirmClosePanes).
inline bool confirmStopArchive(QWidget *parent, const QString &title,
                               const QString &text,
                               const QString &actionLabel) {
    const QString key =
        QString::fromLatin1(settings_logic::kConfirmStopArchiveKey);
    if (!QSettings()
             .value(key, settings_logic::kConfirmStopArchiveDefault)
             .toBool())
        return true;
    bool dontAsk = false;
    if (framelessMessage(parent, title, text,
                         {actionLabel, "取消"}, &dontAsk) != 0)
        return false;
    if (dontAsk) {
        QSettings settings;
        settings.setValue(key, false);
        syncSettings(settings);
    }
    return true;
}

// Custom agent presets / terminal definitions (Settings,
// persisted QSettings). A preset is only name+runtime+cwd+model
// and starts through the native createChat runtime path.
// Custom command/args were removed (boss ruling: no CreateRole
// workaround; runnerd has no native custom-command agent), and
// any command/args saved by older versions are ignored on load.
struct CustomAgent { QString name, runtime, workingDir, model; };
struct CustomTerminal { QString name, command, args; };
inline QVector<CustomAgent> loadCustomAgents() {
    QVector<CustomAgent> out;
    QJsonArray arr = QJsonDocument::fromJson(
        QSettings().value("custom/agents").toString().toUtf8()).array();
    for (const auto &v : arr) {
        QJsonObject o = v.toObject();
        out.append({o["name"].toString(), o["runtime"].toString("pi"),
                    o["workingDir"].toString(), o["model"].toString()});
    }
    return out;
}
inline bool saveCustomAgents(const QVector<CustomAgent> &list) {
    QJsonArray arr;
    for (const auto &a : list)
        arr.append(QJsonObject{{"name", a.name}, {"runtime", a.runtime},
            {"workingDir", a.workingDir}, {"model", a.model}});
    QSettings settings;
    settings.setValue("custom/agents",
        QString::fromUtf8(QJsonDocument(arr).toJson(QJsonDocument::Compact)));
    return syncSettings(settings);
}
inline QVector<CustomTerminal> loadCustomTerminals() {
    QVector<CustomTerminal> out;
    QJsonArray arr = QJsonDocument::fromJson(
        QSettings().value("custom/terminals").toString().toUtf8()).array();
    for (const auto &v : arr) {
        QJsonObject o = v.toObject();
        out.append({o["name"].toString(), o["command"].toString(), o["args"].toString()});
    }
    return out;
}
inline bool saveCustomTerminals(const QVector<CustomTerminal> &list) {
    QJsonArray arr;
    for (const auto &t : list)
        arr.append(QJsonObject{{"name", t.name}, {"command", t.command}, {"args", t.args}});
    QSettings settings;
    settings.setValue("custom/terminals",
        QString::fromUtf8(QJsonDocument(arr).toJson(QJsonDocument::Compact)));
    return syncSettings(settings);
}

// One open session in the center area: a terminal plus, when its
// tab is split, a header strip (status dot + title + close-pane
// button). Lazy attach (v0.17.0): only the current tab's panes
// attach; background panes are detached placeholders (terminal
// reset, scrollback freed) that attach on activation and repaint
// from the host snapshot. Status/unread/notifications still flow
// via overview/status events. Closing a pane/tab only detaches,
// it never kills the session. A session has at most one pane in
// the whole window (opening it again focuses/moves it).
struct SessionPane : QWidget {
    QString host, session, title, status = "idle";
    QString agentTitle; // host/agent-reported title (v0.23.0);
                        // `title` is the display title (manual
                        // override wins, see session_title_logic)
    bool unread = false, isShell = false;
    bool resumableKnown = false, resumable = false;
    bool resumeInFlight = false; // optimistic starting rollback
    bool attached = false;  // attach sent to the host
    bool snapshotSeen = false; // snapshot/output actually arrived
    bool placeholderShown = false; // terminal holds only the note
    bool hadSnapshot = false; // content shown at least once
    QString placeholderNote;       // dedup: same note, no re-feed
    qint64 attachSentAt = 0;   // ms epoch of last attach attempt
    int attachErrorRetries = 0; // attach-error retries this attach
    qint64 attachRetryAfterMs = 0; // memory-guard retry backoff gate
    TerminalWidget *term = nullptr;
    // Viewport-controller banner (iOS parity): shown while
    // another device/desktop holds the terminal size.
    QWidget *controlBanner = nullptr;
    QLabel *controlLabel = nullptr;
    QPushButton *takeControlButton = nullptr;
    QString controllerKind; // you/desktop/browser/none/""
    qint64 lastAutoTakeMs = 0; // none-controller auto-take cooldown
    // User bytes typed while stopped/starting: queued (capped)
    // and replayed after the resume snapshot lands, so the
    // first keystroke resumes instead of hitting a dead,
    // foreign-controlled terminal.
    QByteArray pendingResumeInput;
    QWidget *header = nullptr;
    QLabel *headerLabel = nullptr;

    SessionPane(const QString &host_, const QString &session_,
                const QString &title_, QWidget *parent)
        : QWidget(parent), host(host_), session(session_), title(title_) {
        setObjectName("sessionPane");
        auto *layout = new QVBoxLayout(this);
        layout->setContentsMargins(0, 0, 0, 0);
        layout->setSpacing(0);
        header = new QWidget(this);
        header->setObjectName("paneHeader");
        header->setFixedHeight(26);
        auto *row = new QHBoxLayout(header);
        row->setContentsMargins(10, 0, 2, 0);
        row->setSpacing(4);
        headerLabel = new QLabel(header);
        headerLabel->setTextFormat(Qt::RichText);
        row->addWidget(headerLabel, 1);
        auto *closeBtn = new QToolButton(header);
        closeBtn->setObjectName("paneCloseButton");
        closeBtn->setText(QStringLiteral("×"));
        closeBtn->setToolTip("关闭此分屏（不结束会话）");
        closeBtn->setFocusPolicy(Qt::NoFocus);
        closeBtn->setFixedSize(26, 24);
        row->addWidget(closeBtn);
        header->hide(); // shown only while the tab is split
        layout->addWidget(header);
        controlBanner = new QWidget(this);
        controlBanner->setObjectName("controlBanner");
        controlBanner->setFixedHeight(30);
        auto *crow = new QHBoxLayout(controlBanner);
        crow->setContentsMargins(10, 0, 6, 0);
        crow->setSpacing(8);
        controlLabel = new QLabel(controlBanner);
        crow->addWidget(controlLabel, 1);
        takeControlButton = new QPushButton(
            QStringLiteral("接管尺寸"), controlBanner);
        takeControlButton->setFocusPolicy(Qt::NoFocus);
        crow->addWidget(takeControlButton);
        controlBanner->setStyleSheet(
            uitheme::dark()
                ? "#controlBanner { background: #4a3a1e; }"
                  "#controlBanner QLabel { color: #f5d9a8; }"
                : "#controlBanner { background: #fdf0d5; }"
                  "#controlBanner QLabel { color: #7a5410; }");
        controlBanner->hide();
        layout->addWidget(controlBanner);
        term = new TerminalWidget(this);
        layout->addWidget(term, 1);
        setMinimumWidth(160);
        setMinimumHeight(100);
        // The close button is wired by MainWindow (it owns layout).
        closeButton = closeBtn;
        refreshHeader(true);
    }
    QToolButton *closeButton = nullptr;

    void refreshHeader(bool flashOn) {
        QColor color = statusColor(status, unread, flashOn);
        headerLabel->setText(
            QStringLiteral("<span style=\"color:%1\">●</span> %2")
                .arg(color.name(), title.toHtmlEscaped()));
    }
    // Focus indication in split view: brand-amber top border + darker
    // header on the focused pane. Single-pane tabs show neither.
    void setVisualState(bool split, bool focused) {
        header->setVisible(split);
        setStyleSheet(split && focused
                          ? "#sessionPane { border-top: 2px solid #d97706; }"
                          : "#sessionPane { border-top: 2px solid transparent; }");
        header->setStyleSheet(
            focused ? (uitheme::dark()
                           ? "#paneHeader { background: #4b4f59; "
                             "border-bottom: 1px solid #555861; }"
                             "#paneHeader QLabel { color: #dcdfe4; font-weight: 600; }"
                           : "#paneHeader { background: #d6d9e0; "
                             "border-bottom: 1px solid #c6c9d1; }"
                             "#paneHeader QLabel { color: #1c1d22; font-weight: 600; }")
                    : "");
    }
    // Dim note fed into the (blank) terminal while the session is
    // not attached; the attach snapshot resets it away. Resetting
    // frees scrollback/image memory -- that is the lazy-attach
    // saving for background tabs. Same title+note is a no-op so
    // overview ticks never churn a placeholder pane.
    void showPlaceholder(const QString &note) {
        if (placeholderShown && placeholderNote == note + "|" + title)
            return;
        placeholderShown = true;
        controlBanner->hide();
        placeholderNote = note + "|" + title;
        term->resetTerminal();
        term->feed(("\r\n  " + title + "\r\n  " + note + "\r\n").toUtf8(),
                   false); // placeholder, not session output
    }
    // Controller state from resized/snapshot events. Unknown
    // (empty) leaves the banner as-is: old hosts omit it.
    void setController(const QString &kind, const QString &name) {
        if (kind.isEmpty()) return;
        controllerKind = kind;
        const std::string k = kind.toStdString();
        if (controller_logic::showBanner(k)) {
            controlLabel->setText(QString::fromStdString(
                controller_logic::bannerText(
                    k, name.toStdString())));
            controlBanner->show();
        } else {
            controlBanner->hide();
        }
    }
    void clearPlaceholder() {
        placeholderShown = false;
        placeholderNote.clear();
    }
};

// One center tab: one pane, or two panes in a splitter (side by
// side or stacked). `page` is the QTabWidget page; its layout holds
// either the single pane or `splitter`.
struct TabPage {
    int id = 0; // stable identity for pending split target (#4)
    QWidget *page = nullptr;
    QSplitter *splitter = nullptr;
    QVector<SessionPane *> panes;
    int focused = 0;
    bool pinned = false; // pinned tabs stay left (v0.22.0)
    Qt::Orientation orientation = Qt::Horizontal;
};

// One command-palette / host-switcher row. `search` is the fuzzy
// haystack (title + subtitle + keywords, incl. English aliases so
// typing "settings" finds 设置); `hint` is the right-aligned
// shortcut/status text.
struct PaletteItem {
    QString title, subtitle, hint, search;
    QIcon icon;
    std::function<void()> run;
};
inline constexpr int kPaletteSubtitleRole = Qt::UserRole + 1;
inline constexpr int kPaletteHintRole = Qt::UserRole + 2;
inline constexpr int kPaletteIndexRole = Qt::UserRole + 3;

// Two-line palette rows (icon, title / subtitle, hint at right),
// square selection.
class PaletteDelegate : public QStyledItemDelegate {
public:
    explicit PaletteDelegate(QObject *parent = nullptr)
        : QStyledItemDelegate(parent) {}
    QSize sizeHint(const QStyleOptionViewItem &option,
                   const QModelIndex &) const override {
        return QSize(option.rect.width(), 44);
    }
    void paint(QPainter *p, const QStyleOptionViewItem &option,
               const QModelIndex &idx) const override {
        QStyleOptionViewItem opt = option;
        initStyleOption(&opt, idx);
        const QRect r = opt.rect;
        if (opt.state & (QStyle::State_Selected |
                         QStyle::State_MouseOver))
            p->fillRect(r, uitheme::panelHighlightBg());
        p->save();
        QIcon icon = idx.data(Qt::DecorationRole).value<QIcon>();
        if (!icon.isNull())
            icon.paint(p, QRect(r.left() + 12, r.center().y() - 8, 16, 16));
        QString hint = idx.data(kPaletteHintRole).toString();
        int hintWidth = hint.isEmpty() ? 0
            : p->fontMetrics().horizontalAdvance(hint) + 24;
        int x = r.left() + 38;
        int w = qMax(0, r.width() - 38 - hintWidth - 8);
        bool enabled = opt.state & QStyle::State_Enabled;
        p->setFont(opt.font);
        p->setPen(enabled ? uitheme::fg()
                          : uitheme::muted());
        p->drawText(QRect(x, r.top() + 4, w, 19),
                    Qt::AlignVCenter | Qt::AlignLeft,
                    p->fontMetrics().elidedText(
                        idx.data(Qt::DisplayRole).toString(),
                        Qt::ElideRight, w));
        QString subtitle = idx.data(kPaletteSubtitleRole).toString();
        if (!subtitle.isEmpty()) {
            QFont smallFont = opt.font;
            smallFont.setPointSizeF(smallFont.pointSizeF() * 0.85);
            p->setFont(smallFont);
            p->setPen(uitheme::muted());
            p->drawText(QRect(x, r.top() + 23, w, 17),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(subtitle,
                                                    Qt::ElideRight, w));
        }
        if (!hint.isEmpty()) {
            QFont smallFont = opt.font;
            smallFont.setPointSizeF(smallFont.pointSizeF() * 0.85);
            p->setFont(smallFont);
            p->setPen(uitheme::muted());
            p->drawText(QRect(r.right() - hintWidth, r.top(),
                              hintWidth - 12, r.height()),
                        Qt::AlignVCenter | Qt::AlignRight, hint);
        }
        p->restore();
    }
};

// + picker rows: node headers (name · route, + at right for new
// session) and session rows (status icon, title, 已打开 marker).
// Model/view: QStandardItemModel + this delegate; row identity in
// roles so refreshes can rebuild without losing the query.
inline constexpr int kPickerKindRole = Qt::UserRole + 11; // node|group|chat|mission|ask|section|subsection|new|empty
inline constexpr int kPickerHostRole = Qt::UserRole + 12;
inline constexpr int kPickerSessionRole = Qt::UserRole + 13;
inline constexpr int kPickerOpenRole = Qt::UserRole + 14;
inline constexpr int kPickerPlusRole = Qt::UserRole + 15; // node can create
inline constexpr int kPickerRouteRole = Qt::UserRole + 16;
inline constexpr int kPickerOnlineRole = Qt::UserRole + 17;
inline constexpr int kPickerSubRole = Qt::UserRole + 18;  // second line
inline constexpr int kPickerHintRole = Qt::UserRole + 19; // right label
inline constexpr int kPickerMissionRole = Qt::UserRole + 20;
inline constexpr int kPickerAskRole = Qt::UserRole + 21; // asker handle
inline constexpr int kPickerHintColorRole = Qt::UserRole + 22;
inline constexpr int kPickerPinnedRole = Qt::UserRole + 23;
inline constexpr int kPickerCountRole = Qt::UserRole + 24; // node session count
inline constexpr int kPickerFirstNodeRole = Qt::UserRole + 25; // no top divider
inline constexpr int kPickerOpenGroupRole = Qt::UserRole + 26; // duplicate row in 已打开 section
inline constexpr int kPickerSectionRole = Qt::UserRole + 27; // section identity: archived|stopped

class PickerDelegate : public QStyledItemDelegate {
public:
    bool flashOn = true;
    explicit PickerDelegate(QObject *parent = nullptr)
        : QStyledItemDelegate(parent) {}
    static QRect plusRect(const QRect &row) {
        return QRect(row.right() - 36, row.center().y() - 13, 26, 26);
    }
    QSize sizeHint(const QStyleOptionViewItem &option,
                   const QModelIndex &idx) const override {
        QString kind = idx.data(kPickerKindRole).toString();
        // Compact rows (boss 2026-12-26): both K and new
        // panels share this delegate.
        int h = kind == "node" || kind == "group" ? 30
                : kind == "ask" ? 38
                : kind == "section" || kind == "subsection" ? 22
                                    : 30;
        return QSize(option.rect.width(), h);
    }
    void paint(QPainter *p, const QStyleOptionViewItem &option,
               const QModelIndex &idx) const override {
        QStyleOptionViewItem opt = option;
        initStyleOption(&opt, idx);
        const QRect r = opt.rect;
        QString kind = idx.data(kPickerKindRole).toString();
        bool hovered = opt.state & (QStyle::State_Selected |
                                    QStyle::State_MouseOver);
        // Group headers: lines only, no filled band (boss
        // 2026-12-26 band too prominent); hover fill remains
        // as the interaction affordance.
        if (hovered)
            p->fillRect(r, uitheme::panelHighlightBg());
        p->save();
        QFont smallFont = opt.font;
        smallFont.setPointSizeF(smallFont.pointSizeF() * 0.85);
        if (kind == "node" || kind == "group") {
            // Flat section分区: hairline above (except first
            // node) and below the header, no band fill.
            p->setPen(uitheme::sep());
            if (!idx.data(kPickerFirstNodeRole).toBool())
                p->drawLine(r.left(), r.top(), r.right(), r.top());
            p->drawLine(r.left(), r.bottom(), r.right(), r.bottom());
            bool online = idx.data(kPickerOnlineRole).toBool();
            QFont f = opt.font;
            f.setBold(true);
            p->setFont(f);
            p->setPen(online ? uitheme::fg()
                             : uitheme::muted());
            QString name = idx.data(Qt::DisplayRole).toString();
            int w = r.width() - 12 - 44;
            p->drawText(QRect(r.left() + 12, r.top(), w, r.height()),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(name, Qt::ElideRight,
                                                    w));
            QString route = idx.data(kPickerRouteRole).toString();
            if (!route.isEmpty()) {
                int x = r.left() + 12 +
                        qMin(p->fontMetrics().horizontalAdvance(name), w) +
                        8;
                p->setFont(smallFont);
                p->setPen(route == QStringLiteral("直连")
                              ? uitheme::statusGreen()
                              : uitheme::muted());
                p->drawText(QRect(x, r.top(), 64, r.height()),
                            Qt::AlignVCenter | Qt::AlignLeft,
                            QStringLiteral("· ") + route);
            }
            int count = idx.data(kPickerCountRole).toInt();
            if (count > 0) {
                p->setFont(smallFont);
                p->setPen(uitheme::muted());
                p->drawText(QRect(r.right() - 118, r.top(), 72,
                                  r.height()),
                            Qt::AlignVCenter | Qt::AlignRight,
                            QStringLiteral("%1 个会话").arg(count));
            }
            if (idx.data(kPickerPlusRole).toBool()) {
                QRect plus = plusRect(r);
                bool hover = (opt.state & QStyle::State_MouseOver) &&
                             plus.contains(hoverPos_);
                if (hover) p->fillRect(plus, uitheme::amber());
                p->setPen(hover ? Qt::white : uitheme::fg2());
                QFont pf = opt.font;
                pf.setPointSize(15);
                p->setFont(pf);
                p->drawText(plus, Qt::AlignCenter, QStringLiteral("+"));
            }
        } else if (kind == "mission" || kind == "section" ||
                   kind == "subsection") {
            if (kind == "section") {
                p->setPen(uitheme::sep());
                p->drawLine(r.left() + 12, r.top(), r.right() - 12,
                            r.top());
            }
            bool mission = kind == "mission";
            int x = r.left() + 12;
            if (mission) {
                QIcon icon = idx.data(Qt::DecorationRole).value<QIcon>();
                if (!icon.isNull())
                    icon.paint(p, QRect(x, r.center().y() - 8, 16, 16));
                x += 24;
            }
            QFont f = opt.font;
            f.setBold(mission);
            if (!mission) f.setPointSizeF(f.pointSizeF() * 0.85);
            p->setFont(f);
            p->setPen(mission ? uitheme::fg()
                              : uitheme::muted());
            QString hint = idx.data(kPickerHintRole).toString();
            int hintW = hint.isEmpty()
                            ? 0
                            : p->fontMetrics().horizontalAdvance(hint) + 20;
            int w = qMax(0, r.width() - (x - r.left()) - hintW - 12);
            p->drawText(QRect(x, r.top(), w, r.height()),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(
                            idx.data(Qt::DisplayRole).toString(),
                            Qt::ElideRight, w));
            if (!hint.isEmpty()) {
                p->setFont(smallFont);
                QColor hintColor =
                    idx.data(kPickerHintColorRole).value<QColor>();
                p->setPen(hintColor.isValid()
                              ? hintColor
                              : uitheme::muted());
                p->drawText(QRect(r.right() - hintW, r.top(),
                                  hintW - 12, r.height()),
                            Qt::AlignVCenter | Qt::AlignRight, hint);
            }
        } else if (kind == "ask") {
            // Pending mission question: orange ? marker, prompt on
            // line one, asker/choices on line two. Clicking opens
            // the asker's session to answer there.
            p->setFont(opt.font);
            p->setPen(uitheme::needsYou());
            p->drawText(QRect(r.left() + 28, r.top() + 3, 16, 20),
                        Qt::AlignCenter, QStringLiteral("?"));
            int x = r.left() + 48;
            int w = qMax(0, r.width() - 48 - 12);
            p->setPen(uitheme::fg());
            p->drawText(QRect(x, r.top() + 3, w, 20),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(
                            idx.data(Qt::DisplayRole).toString(),
                            Qt::ElideRight, w));
            p->setFont(smallFont);
            p->setPen(uitheme::muted());
            p->drawText(QRect(x, r.top() + 23, w, 17),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(
                            idx.data(kPickerSubRole).toString(),
                            Qt::ElideRight, w));
        } else if (kind == "chat" || kind == "new") {
            bool open = idx.data(kPickerOpenRole).toBool();
            // Status by icon colour alone (boss: no backing chip
            // or border). The icon is rendered 18px with a thicker
            // stroke at build time so the colour reads; it stays
            // full strength on already-open rows; the title keeps
            // normal fg emphasis too (boss 2026-12-25: grey title
            // read as disabled) -- 已打开 hint carries the state.
            bool member = !idx.data(kPickerMissionRole)
                               .toString()
                               .isEmpty();
            int indent = member ? 16 : 0;
            // Pin marker is drawn with the hint below.
            QIcon icon = idx.data(Qt::DecorationRole).value<QIcon>();
            if (!icon.isNull())
                icon.paint(p, QRect(r.left() + 16 + indent,
                                    r.center().y() - 9, 18, 18));
            int x = r.left() + 42 + indent;
            QString hint = idx.data(kPickerHintRole).toString();
            if (hint.isEmpty() && open) hint = QStringLiteral("已打开");
            p->setFont(smallFont);
            int hintW = hint.isEmpty()
                            ? 0
                            : p->fontMetrics().horizontalAdvance(hint) + 20;
            int w = qMax(0, r.width() - 42 - indent - hintW - 12);
            p->setFont(opt.font);
            bool archived =
                hint == QStringLiteral("已归档");
            p->setPen(archived ? uitheme::muted() : uitheme::fg());
            p->drawText(QRect(x, r.top(), w, r.height()),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        p->fontMetrics().elidedText(
                            idx.data(Qt::DisplayRole).toString(),
                            Qt::ElideRight, w));
            if (idx.data(kPickerPinnedRole).toBool()) {
                int px = r.right() - hintW - 18;
                int cy = r.center().y();
                p->setPen(Qt::NoPen);
                p->setBrush(uitheme::amber());
                p->drawRect(QRect(px, cy - 5, 8, 6));
                p->drawRect(QRect(px + 3, cy + 1, 2, 5));
            }
            if (!hint.isEmpty()) {
                p->setFont(smallFont);
                p->setPen(archived ? uitheme::muted()
                                   : uitheme::statusGreen());
                p->drawText(QRect(r.right() - hintW, r.top(),
                                  hintW - 12, r.height()),
                            Qt::AlignVCenter | Qt::AlignRight, hint);
            }
        } else { // empty / hint row
            p->setFont(opt.font);
            p->setPen(uitheme::muted());
            p->drawText(QRect(r.left() + 12, r.top(), r.width() - 24,
                              r.height()),
                        Qt::AlignVCenter | Qt::AlignLeft,
                        idx.data(Qt::DisplayRole).toString());
        }
        p->restore();
    }
    bool editorEvent(QEvent *event, QAbstractItemModel *,
                     const QStyleOptionViewItem &,
                     const QModelIndex &) override {
        if (event->type() == QEvent::MouseMove) {
            hoverPos_ = static_cast<QMouseEvent *>(event)->pos();
        }
        return false;
    }

private:
    QPoint hoverPos_{-1, -1};
};

// Titlebar button (+ / settings / caption / close): full-height
// hit area (Windows caption metrics), but hover/pressed/checked
// background painted with the same vertical inset as the active
// tab highlight, so tabs and buttons share one visual height.
// Square corners. Glyph (Segoe MDL2) or icon centred.
class TitleBarButton : public QAbstractButton {
public:
    enum class Kind { Tool, Caption, Close };
    explicit TitleBarButton(Kind kind, QWidget *parent = nullptr)
        : QAbstractButton(parent), kind_(kind) {
        setFocusPolicy(Qt::NoFocus);
        setMouseTracking(true);
    }
    void setGlyph(const QString &glyph) { glyph_ = glyph; update(); }
protected:
    void enterEvent(QEnterEvent *event) override {
        QAbstractButton::enterEvent(event); update();
    }
    void leaveEvent(QEvent *event) override {
        QAbstractButton::leaveEvent(event); update();
    }
    void paintEvent(QPaintEvent *) override {
        QPainter p(this);
        const bool hover = underMouse();
        QColor bg;
        if (kind_ == Kind::Close && (hover || isDown()))
            bg = isDown() ? QColor(0xf1, 0x70, 0x7a)
                          : QColor(0xe8, 0x11, 0x23);
        else if (isDown())
            bg = kind_ == Kind::Tool ? uitheme::selBg()
                                     : uitheme::selBg();
        else if (isChecked())
            bg = uitheme::selBg();
        else if (hover)
            bg = kind_ == Kind::Tool ? uitheme::tabHoverBg()
                                     : uitheme::tabHoverBg();
        if (bg.isValid())
            p.fillRect(rect().adjusted(0, kTitleBarHighlightInset, 0,
                                       -kTitleBarHighlightInset), bg);
        if (!icon().isNull()) {
            QSize sz = iconSize();
            QRect r((width() - sz.width()) / 2,
                    (height() - sz.height()) / 2,
                    sz.width(), sz.height());
            icon().paint(&p, r);
        } else if (!glyph_.isEmpty()) {
            QFont f(QStringLiteral("Segoe MDL2 Assets"));
            f.setPixelSize(10);
            p.setFont(f);
            p.setPen(kind_ == Kind::Close && (hover || isDown())
                         ? Qt::white : uitheme::fg());
            p.drawText(rect(), Qt::AlignCenter, glyph_);
        }
    }
private:
    Kind kind_;
    QString glyph_;
};

// Brand frame overlay: paints the four edge bands in device
// pixels over the content. The old central-widget-background
// + 1-logical-px inset rasterised unevenly at 150% DPI
// (bottom band 1 physical px, others 2 -- boss 2027-01-01).
class FrameOverlay : public QWidget {
public:
    explicit FrameOverlay(QWidget *parent) : QWidget(parent) {
        setAttribute(Qt::WA_TransparentForMouseEvents);
        setAttribute(Qt::WA_NoSystemBackground);
        setFocusPolicy(Qt::NoFocus);
    }
protected:
    void paintEvent(QPaintEvent *) override {
        frameless::paintOutlineBand(this, QColor(0xd9, 0x77, 0x06));
    }
};

class MainWindow : public QMainWindow {
public:
    // Second launch (single_instance.h): foreground this window
    // instead of opening a duplicate.
    void wakeExisting();

    void handleLaunchPayload(const QString &payload);

    MainWindow();

    void applyTerminalFont(const QFont &font);

    session_actions_logic::Palette effectivePalette(
        const QString &host);
    // Boss ruling (2026-12-24): theme switch writes the palette
    // to the LOCAL daemon (terminal_palette op) so local agents
    // (pi) answering OSC 11/996 from the daemon model flip with
    // us. Persisted in daemon DB: affects the official app and
    // remote viewers of this machine too; remote hosts cannot
    // be written from here. Sent on startup as well as flips;
    // core queues it while the pipe
    // is down and replays the latest on connect.
    void syncDaemonPalette(bool dark);
    int daemonPaletteDark_ = -1; // -1 unsent, 0 light, 1 dark
    void applyTheme();
    void applyTerminalSettings();
    // Display scale changed (e.g. returning from a 200%
    // remote session): re-resolve UI/toast/terminal fonts
    // and metrics at the new DPR instead of keeping the
    // enlarged 200% rendering (boss 2026-12-29).
    void scheduleDpiRefresh();
    void refreshAfterDpiChange();
    qreal lastDpr_ = 0;
    bool dpiRefreshPending_ = false;
    bool dpiScreenHooked_ = false;

    // Agents offered for new sessions on `host`: enabled ones,
    // filtered to locally-detected when the host is this machine
    // (remote hosts keep all enabled -- no installed-runtime
    // list is exposed; see agent_discovery.h).
    QVector<agent_discovery::Detected> agentsForHost(const QString &host);

    // runnerd management (app/runnerd.cpp, boss 2026-12-31):
    // probe IPC, start from exe dir / official copy, download
    // upstream installer on explicit action, takeover restart.
    void ensureRunnerdAtStartup();
    void refreshRunnerdStatus();
    void startRunnerdClicked();
    void restartRunnerdClicked();
    void confirmDownloadRunnerd();
    void downloadRunnerdInstaller(const QString &url,
                                  const QString &name,
                                  const QString &sha256);
    void installRunnerdFromInstaller(const QString &installerPath);
    void setRunnerdStatus(const QString &text);
    std::atomic<bool> runnerdBusy_{false};
    QString runnerdStatusText_;
    QPointer<QLabel> settingsRunnerdStatus_;

    void showToast(const QString &text);
    // Error surface that stays visible over a modal dialog
    // (Settings/PIN): a toast on the main window sits behind the
    // modal and pairing/save failures looked like nothing
    // happened (audit v0.23.30).
    void showError(const QString &text);
    bool saveSettingChecked(const QString &key, const QVariant &value);

    void onEvent(const QJsonObject &ev);

protected:
#if QT_VERSION >= QT_VERSION_CHECK(6, 0, 0)
    bool nativeEvent(const QByteArray &eventType, void *message, qintptr *result) override
#else
    bool nativeEvent(const QByteArray &eventType, void *message, long *result) override
#endif
    {
        return frameless::nativeEvent(this, eventType, message, result,
            [this](const QPoint &pos) {
                if (!titleBar_ || !titleBar_->geometry().contains(pos))
                    return frameless::Zone::Client;
                // Actual tabs and buttons are clickable client
                // area; everything else in the titlebar —
                // including the empty remainder of the tab strip,
                // which stretches across most of it — drags /
                // double-click maximizes (Caption zone). Treating
                // the whole strip as client made the window
                // undraggable.
                if (titleTabBar_ &&
                    titleTabBar_->isOverTab(
                        titleTabBar_->mapFrom(this, pos)))
                    return frameless::Zone::Client;
                for (QWidget *w = childAt(pos); w && w != titleBar_;
                     w = w->parentWidget()) {
                    if (qobject_cast<QAbstractButton *>(w))
                        return frameless::Zone::Client;
                }
                return frameless::Zone::Caption;
            });
    }
    bool event(QEvent *event) override;
    void showEvent(QShowEvent *event) override;
    void changeEvent(QEvent *event) override;
    void closeEvent(QCloseEvent *event) override;
    void resizeEvent(QResizeEvent *event) override;
    bool eventFilter(QObject *watched, QEvent *event) override;

private:
    // Session tab pages/splits. tabPages_ parallels tabs_ order
    // and the titlebar strip (kept in sync on drag-reorder).
    QStackedWidget *centerStack_ = nullptr;
    QTabWidget *tabs_ = nullptr;
    QVector<TabPage *> tabPages_;
    // Recently-closed tabs for Ctrl+Shift+Z (in-memory only;
    // user-initiated closes record here, overview prunes and
    // split replacements do not).
    std::vector<tabs_logic::ClosedTab> closedTabs_;
    // Per-session tab prefs (pin + manual title), keyed
    // "host|session", persisted in QSettings "tabs/prefs" so
    // they survive tab close and restart (v0.22.0).
    QJsonObject tabPrefs_;
    QFont termFont_;
    bool layoutRestored_ = false;
    bool layoutSaveErrorShown_ = false; // saveLayout guard during startup
    bool switchingTabs_ = false;  // reentrancy guard
    int tabSwitchGen_ = 0; // rapid-switch coalescing generation
    // Perf instrumentation state (perf_log.h): summary timer runs
    // only while enabled; counters accumulate only then.
    QTimer *perfTimer_ = nullptr;
    QMap<QString, TerminalWidget::PerfStats> perfLastByPane_;
    qint64 perfOverviewCount_ = 0, perfOverviewNs_ = 0;
    qint64 perfAttachCount_ = 0, perfDetachCount_ = 0,
           perfSnapshotCount_ = 0;
    qint64 perfLastOverviewCount_ = 0, perfLastOverviewNs_ = 0;
    qint64 perfLastAttachCount_ = 0, perfLastDetachCount_ = 0,
           perfLastSnapshotCount_ = 0;
    QWidget *titleBar_ = nullptr;
    QVBoxLayout *centralLayout_ = nullptr; // amber frame inset
    FrameOverlay *frameOverlay_ = nullptr;
    TitleTabBar *titleTabBar_ = nullptr;
    TitleBarButton *plusButton_ = nullptr;
    TitleBarButton *settingsButton_ = nullptr;
    TitleBarButton *maxButton_ = nullptr;
    QLabel *toast_ = nullptr;
    QTimer *toastTimer_ = nullptr;
    QJsonArray hosts_;
    QString selfId_, accountUser_, accountDisplayName_;
    QString remoteOrigin_, hostName_;
    // Delegate directory state from remote_status (official
    // Runner owns sign-in; a 401 there surfaces here once).
    QString remoteState_, remoteError_, remoteErrorShown_;
    QMap<QString, QString> hostStates_, hostMessages_, hostNames_;
    // Current route per host ("lan"/"tailscale"/"relay"/""),
    // from hostState events / delegate activeRoute.
    QMap<QString, QString> hostRoutes_, hostRouteEndpoints_;
    bool localEnabled_ = true; // 本机 node (core state)
    // Mode (boss 2027-01-02): "builtin" | "official"
    // (default), from the core settings event. backend_ /
    // remoteBackend_ are its derivation ("own"/"official"),
    // kept for routing decisions in the GUI.
    QString mode_ = "official";
    QString backend_ = "official";
    QString remoteBackend_ = "official";
    // Official-mode account form box (Settings 账户 page,
    // while open); hidden in builtin mode.
    QPointer<QWidget> settingsOfficialAccountBox_;
    QTableWidget *directTable_ = nullptr; // Settings 账户 page, while open
    QStringList directTableHosts_;
    // Rebuilds account node rows from orderedHosts() (same node
    // set/order as the Add Session picker) while Settings open.
    std::function<void()> rebuildDirectTable_;
    // Own enrollment state (last `enrollment` event from
    // the own daemon; empty until the account page first
    // queries it -- nothing enrolls or connects at
    // startup). Settings section refresh hook while open.
    QJsonObject enrollment_;
    std::function<void()> refreshEnrollmentUi_;
    // Link-pairing window state (last `pairingLink`
    // event; link text only from the open reply).
    QJsonObject pairingLink_;
    std::function<void()> refreshPairingLinkUi_;
    // Host pairing PIN state (last `pairingPin` event;
    // hasPin/locked only, never the PIN itself).
    QJsonObject pairingPin_;
    std::function<void()> refreshPairingPinUi_;
    QMap<QString, bool> hostOnline_;
    QSet<QString> pairedIds_;
    // Host catalog runtimes the host offers (available &&
    // enabled), per remote host; absent = unknown, picker
    // falls back to locally-enabled agents.
    QMap<QString, QSet<QString>> hostCatalogAgents_;
    QMap<QString, qint64> hostCatalogFetchedAt_;
    QMap<QString, QVector<ChatInfo>> chatsByHost_;
    // Mission visibility (Overview.missions) + archived direct
    // sessions (local daemon only) + per-host terminal palette
    // (Overview.terminalPalette; absent = built-in fallback).
    QMap<QString, QVector<MissionInfo>> missionsByHost_;
    QMap<QString, QVector<ChatInfo>> archivedByHost_;
    QMap<QString, session_actions_logic::Palette> hostPalettes_;
    // Panes retargeted by restart: don't prune on a stale
    // overview that predates the new session id (host|session ->
    // expiry epoch ms).
    QMap<QString, qint64> pruneGuard_;
    QString pendingRestartHost_, pendingRestartSession_;
    QString currentHost_, currentSession_, pendingPinHost_;
    // Most-recently-focused sessions (host|session, front = most
    // recent) for switcher ordering; in-memory only.
    QStringList recentSessions_;
    QString pendingOpenHost_, pendingOpenSession_;
    // Archived open in flight: unarchive first, then auto-resume
    // before opening, so K/palette/context/split never land on a
    // stopped pane needing a second manual 恢复 (boss 2026-12-29).
    QString pendingArchivedHost_, pendingArchivedSession_;
    bool pendingOpenStarting_ = false; // auto-resumed, overview may lag
    QString pendingShellCommand_, pendingShellSession_, pendingShellHost_;
    qint64 pendingShellExpiry_ = 0;
    bool flashOn_ = true;
    bool notificationsEnabled_ = true;
    bool notifyCompleted_ = true, notifyNeedsYou_ = true,
         notifyError_ = true, notifySound_ = true,
         notifyTaskbarFlash_ = true;
    TerminalWidget::Settings termSettings_ = TerminalWidget::loadSettings();
    bool followHostPalette_ =
        QSettings().value("terminal/followHostPalette", false).toBool();
    // Theme: 0 follow system, 1 light, 2 dark (One Half Dark).
    int themeMode_ = qBound(0, QSettings().value("appearance/theme", 0).toInt(), 2);
    notify_logic::Tracker notifyTracker_;
    QString notifyHost_, notifySession_; // click target of last toast
    // ---- auto-update (GitHub Releases; see update_logic.h) ----
    struct UpdateInfo {
        QString version;   // normalized, e.g. "0.10.0"
        QString tag;       // e.g. "v0.10.0"
        QString notesUrl;  // release page
        QString assetUrl;  // runner-qt-windows.zip download URL
        QString sha256;    // expected zip hash (may be fetched lazily)
        QString sha256Url; // .sha256 asset URL, if published
        qint64 size = 0;
    };
    QNetworkAccessManager *net_ = nullptr;
    QNetworkAccessManager *ensureNet();
    UpdateInfo update_;
    bool updateAvailable_ = false;
    bool updateCheckInFlight_ = false;
    QString updateCheckStatusText_; // e.g. switching to a mirror
    int autoCheckAttempts_ = 0;
    QWidget *updateBanner_ = nullptr;
    QLabel *updateBannerLabel_ = nullptr;
    QPushButton *updateBannerBtn_ = nullptr;
    // Settings → 关于 widgets, valid only while the dialog is
    // open. Boss 2026-12-28: no download button and no download
    // progress dialog — a check that finds a newer release
    // downloads immediately with the progress bar inline here,
    // then a 「重启」 button appears once verified.
    QPointer<QLabel> settingsUpdateStatus_;
    QPointer<QPushButton> settingsCheckBtn_, settingsRestartBtn_,
        settingsNotesBtn_;
    QPointer<QProgressBar> settingsUpdateBar_;
    QPointer<QWidget> settingsUpdateProgress_; // bar + cancel row
    // Restart clicked inside Settings: close the dialog first
    // (saving the custom agent/terminal tables, which only
    // persist on close), then apply + restart.
    bool settingsRestartRequested_ = false;
    // Download state (one at a time; mirror first, direct
    // fallback). Status/percent live here, not in a dialog, so
    // reopening Settings → 关于 mid-download (or after it
    // finished) shows the current progress / restart button.
    bool downloading_ = false;
    bool downloadCancelled_ = false;
    // 忽略此版本 clicked during/after this download: keeps
    // the downloaded banner hidden (update_logic::
    // showDownloadedBanner). Reset when a download starts, so
    // a pre-manual-check dismissal does not suppress it.
    bool updateDismissedThisDownload_ = false;
    int downloadAttempt_ = 0; // index into update_logic sources
    QNetworkReply *downloadReply_ = nullptr;
    QFile *downloadFile_ = nullptr;
    QString downloadZipPath_;   // final verified zip location
    QString downloadedVersion_; // version of downloadZipPath_, if verified
    QString downloadStatusText_; // last progress / failure line
    int downloadPercent_ = -1;   // -1 = indeterminate
    // Command palette / host switcher overlay (one at a time,
    // rebuilt per open, deleted on close).
    QFrame *overlay_ = nullptr;
    QLineEdit *overlayEdit_ = nullptr;
    QListView *overlayList_ = nullptr;
    QStandardItemModel *overlayModel_ = nullptr;
    QLabel *overlayFooter_ = nullptr;
    QVector<PaletteItem> overlayItems_;
    QString overlayKind_; // palette|session|host|palette-* submenu
    // QPointer, not raw: the captured focus widget can die
    // while the overlay is open -- e.g. showOverlay() right
    // after closePicker()/closeOverlay() captures the closing
    // frame's edit (WA_DeleteOnClose, deleted next loop turn),
    // or its pane closes meanwhile. A raw pointer then
    // dangled into closeOverlay()'s isVisible() check
    // (crash 2026-12-29, read 0x350041).
    QPointer<QWidget> overlayReturnFocus_;
    bool overlayComposing_ = false; // IME preedit in overlay input
    QElapsedTimer overlayRefreshTimer_;
    // + session picker popover (rebuilt per open, deleted on
    // close; model rows are node headers + sessions).
    QFrame *picker_ = nullptr;
    QLineEdit *pickerEdit_ = nullptr;
    // New-session step 2 (boss 2026-12-29): cwd row stays
    // hidden until an agent/terminal is chosen, then appears
    // auto-filled with the default directory; Enter creates,
    // Esc returns to the list. Keeps the picker compact.
    QLabel *pickerCwdLabel_ = nullptr;
    QLineEdit *pickerCwdEdit_ = nullptr;
    bool pickerCwdStep_ = false;
    QString pickerNewHost_, pickerNewType_, pickerNewPayload_,
        pickerNewLabel_;
    int pickerNewSplit_ = -1; // >=0: split orientation
    QListView *pickerList_ = nullptr;
    QStandardItemModel *pickerModel_ = nullptr;
    QLabel *pickerFooter_ = nullptr;
    bool pickerComposing_ = false;
    // Split mode: same picker, activation opens into a split
    // of the active tab; node + creates then splits (boss
    // 2026-12-25: split menu consistent with + picker).
    bool pickerSplit_ = false;
    // PickerMode: Sessions = Ctrl+Shift+K grouped panel
    // （已打开 / 本机 / 节点…); New = + button / Ctrl+N
    // new-session panel grouped by node （智能体 / 终端）.
    enum PickerMode { PickerSessions, PickerNew };
    PickerMode pickerMode_ = PickerSessions;
    // Hosts whose 已归档 / 已停止 section is expanded in the
    // picker; collapsed by default, search always shows
    // matches.
    QSet<QString> pickerArchivedExpanded_;
    QSet<QString> pickerStoppedExpanded_;
    Qt::Orientation pickerSplitOrientation_ = Qt::Horizontal;
    // Submitted create/restore requests awaiting results
    // (#4): split intent is bound to the actual request
    // (host+kind+target tab) at submit time, never armed
    // before it, so a cancelled/failed split create cannot
    // steal a later ordinary create into the split.
    pending_create::Queue pendingCreates_;
    int nextTabId_ = 1;
    // Split intent carried by pendingOpen (result arrived
    // before the overview listed the session).
    bool pendingOpenSplit_ = false;
    Qt::Orientation pendingOpenSplitOrientation_ = Qt::Horizontal;
    int pendingOpenSplitTargetTabId_ = 0;
    qint64 pendingOpenSplitExpiry_ = 0;

    // ---- Windows notifications (WinRT toast) ----
    // Fed only by overview/status events already received; zero
    // extra requests. WinRT toasts (Action Center, click opens
    // the session); WinRT failure falls back to an in-app
    // toast. Closing quits the GUI as before; the daemon
    // (and its tray icon) stays running.
    void initNotifications();

    void openNotifiedSession(const QString &host, const QString &session);
    // Toast launch payload ("host<US>session", percent-encoded
    // in the XML; Windows passes it as a command-line argument
    // when the app was not running, and our second launch
    // forwards it through the single-instance pipe).
    void handleLaunchPayloadImpl(const QString &payload);

    // One notification through WinRT toast; false = caller falls
    // back to an in-app toast.
    bool toastIdentityEnsured_ = false;
    QString toastIdentityError_;
    QString lastToastError_;
    bool showWinToast(const QString &title, const QString &body,
                      const QString &host, const QString &session,
                      const QString &tag = QString());

    void sendTestNotification();
    // Windows taskbar attention (FlashWindowEx, bounded
    // kTaskbarFlashCount flashes) for enabled notifications
    // while the window is background/minimized; activation
    // clears it. Setting:
    // notifications/taskbarFlash, default on.
    void flashTaskbarForAttention();
    void stopTaskbarFlash();

    // Bring `w` to the foreground and give it keyboard focus.
    //
    // Why this is hard: notifications here are tray balloons
    // (QSystemTrayIcon::showMessage / Shell_NotifyIcon), not WinRT
    // toasts with a COM activator, so clicking one grants this
    // process NO foreground rights -- the shell stays foreground
    // and SetForegroundWindow is refused by the foreground lock
    // (boss device v0.11.1-v0.11.5: taskbar button flashed, i.e.
    // our FlashWindowEx fallback ran, window never came front).
    // AllowSetForegroundWindow cannot help: only the current
    // foreground process may grant rights, and that is the shell.
    //
    // Reliable combination, in order:
    //  1. Restore via WM_SYSCOMMAND/SC_RESTORE if iconic (the
    //     taskbar-click path), else SW_SHOW.
    //  2. Simulated Alt press (SendInput VK_MENU): a process that
    //     just received/sent menu-key input is treated as having
    //     user input, which lifts the foreground lock. Long-
    //     standing workaround; harmless if Alt is already down.
    //  3. AttachThreadInput(foregroundThread -> ourThread): share
    //     the foreground thread's input queue so SetForeground-
    //     Window/SetActiveWindow/SetFocus are honoured. NOTE the
    //     direction -- foreground thread attaches TO ours; the
    //     previous code attached the reverse way.
    //  4. BringWindowToTop + SetForegroundWindow (return value
    //     checked and logged).
    //  5. If still not foreground: SetWindowPos HWND_TOPMOST then
    //     HWND_NOTOPMOST toggle (forces Z-order front), retry
    //     SetForegroundWindow, then SwitchToThisWindow (the
    //     Alt-Tab path, undocumented but stable in user32).
    //  6. Delayed retries (150/400/900 ms): the click races the
    //     shell's toast-dismissal animation, during which the
    //     shell may re-take foreground after we win it. Flash the
    //     taskbar only after the last retry still fails.
    // Every attempt is appended to <AppData>/foreground.log so a
    // device failure can be diagnosed from evidence, not guesses.
    static void logForeground(const QString &line);

#ifdef Q_OS_WIN
    static bool tryBringToFrontWin(HWND hwnd, const char *phase) {
        const bool iconic = IsIconic(hwnd);
        const bool visible = IsWindowVisible(hwnd);
        HWND fgBefore = GetForegroundWindow();
        if (iconic)
            SendMessageW(hwnd, WM_SYSCOMMAND, SC_RESTORE, 0);
        else
            ShowWindow(hwnd, SW_SHOW);

        INPUT altDown{};
        altDown.type = INPUT_KEYBOARD;
        altDown.ki.wVk = VK_MENU;
        INPUT altUp = altDown;
        altUp.ki.dwFlags = KEYEVENTF_KEYUP;
        SendInput(1, &altDown, sizeof(INPUT));

        DWORD fgThread = 0;
        if (HWND fg = GetForegroundWindow())
            fgThread = GetWindowThreadProcessId(fg, nullptr);
        const DWORD curThread = GetCurrentThreadId();
        const bool attached = fgThread && fgThread != curThread &&
            AttachThreadInput(fgThread, curThread, TRUE);
        BringWindowToTop(hwnd);
        BOOL sfw = SetForegroundWindow(hwnd);
        SetActiveWindow(hwnd);
        SetFocus(hwnd);
        if (attached) AttachThreadInput(fgThread, curThread, FALSE);
        SendInput(1, &altUp, sizeof(INPUT));

        if (GetForegroundWindow() != hwnd) {
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                         SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0,
                         SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
            sfw = SetForegroundWindow(hwnd);
        }
        if (GetForegroundWindow() != hwnd)
            SwitchToThisWindow(hwnd, TRUE);

        HWND fgAfter = GetForegroundWindow();
        logForeground(QString("%1 iconic=%2 visible=%3 fgBefore=%4 "
                              "attached=%5 sfw=%6 fgAfter=%7 ok=%8")
                          .arg(phase)
                          .arg(iconic)
                          .arg(visible)
                          .arg(reinterpret_cast<quintptr>(fgBefore), 0, 16)
                          .arg(attached)
                          .arg(sfw)
                          .arg(reinterpret_cast<quintptr>(fgAfter), 0, 16)
                          .arg(fgAfter == hwnd));
        return fgAfter == hwnd;
    }
#endif

    static void bringToFront(QWidget *w);

    void focusWindow();

    // Observe one session's latest state. Always recorded (even
    // when notifications are off or the session is being viewed)
    // so baselines stay current and nothing replays later.
    void collectNotification(const ChatInfo &chat,
                             QVector<PendingNotification> &out);

    static QString notifyLabel(notify_logic::Kind kind);

    void presentNotifications(const QVector<PendingNotification> &all);

    // ---- auto-update: GitHub Releases check / download / apply ----
    // Check api.github.com/repos/syrr/runner-qt/releases/latest on
    // startup (once a day, toggle in Settings → 关于） and manually;
    // a rate-limited (403/429) or unreachable direct check falls
    // through the mirrors prefixing the same API URL (boss
    // 2026-12-29), with canonical-URL validation on mirror
    // responses. Download goes through domestic mirrors (gh-proxy.com,
    // gh-proxy.org, ghfast.top) with direct-GitHub fallback; the zip's SHA-256 (asset digest / .sha256 asset /
    // release notes) must verify before anything is applied, and
    // applying always waits for the explicit 「重启」 click (boss
    // 2026-12-28; the download itself starts as soon as a check
    // finds a newer release, progress inline in Settings →
    // 关于）. The old exe is kept as runner-qt.exe.old-v<version>
    // for rollback.
    static QString currentVersion();

    void maybeAutoCheckUpdate();

    void checkForUpdates(bool manual);
    // One check source (0 = direct API, 1.. = mirrors, see
    // update_logic::checkUrl); firstFailure carries the direct
    // failure reason for the final message.
    void checkForUpdatesAttempt(bool manual, int attempt,
                                const QString &firstFailure);

    // Banner / settings-button badge / Settings → 关于 widgets.
    void refreshUpdateUi();

    // Banner / palette / About-restart action: start the
    // download, or apply + restart when it is already
    // downloaded and verified.
    void downloadOrRestartUpdate();

    // True when update_ is downloaded, verified and on disk.
    bool updateDownloaded() const;

    void fetchChecksum(int attempt);

    // Progress line / percent shown inline in Settings → 关于
    // (and summarised on the banner); percent -1 = busy bar.
    void setDownloadStatus(const QString &text);
    void setDownloadPercent(int percent);

    // Terminal download failure: inline status in About, plus a
    // message dialog only when Settings is not open.
    void reportDownloadFailure(const QString &text);

    void cancelDownload();

    void finishDownloadCancelled();

    void startDownloadAttempt(int attempt);

    static QString fileSha256(const QString &path);

    void verifyDownloadedZip(int attempt);

    void extractAndApply();

    void applyUpdate(const QString &newExe);

    // ---- titlebar: logo / chat tabs (horizontal scroll) / +
    // fixed immediately left of settings / settings / Windows-
    // metric caption buttons. Empty strip drags the window. ----
    void buildTitleBar(QWidget *center);

    // Window geometry + open tabs persist; tab pages/splits are
    // (de)serialized by tabsLayoutJson/restoreTabs.
    void restoreLayout();
    void saveLayout();

    // Refresh the Settings 账户 node table (status + route)
    // from core events while the dialog is open.
    // Signals blocked: programmatic fills must not look like
    // manual edits.
    void refreshDirectTable();

    // ---- settings: frameless, Runner-style nav + pages ----
    void openSettings(int page = 0);

    void onNodes(const QJsonObject &ev);

    static QStringList paneSessions(const QJsonObject &pane);

    // Parse Overview.terminalPalette tolerantly: any malformed
    // component rejects the whole palette (built-in fallback),
    // never a half-host mix.
    static session_actions_logic::Palette parseHostPalette(
            const QJsonValue &value);

    // A pending mission ask means the asker needs the user, even
    // if its session status hasn't flipped to needsYou yet. Route
    // it through the existing status chain (tab dot, picker icon,
    // notification) instead of inventing a parallel signal.
    void applyAskOverride(ChatInfo &chat);

    void onOverview(const QString &host, const QJsonObject &overview);

    // ---- session UI refresh (titlebar tabs + picker) ----
    // Called on nodes/overview/status/hostState ticks. Tabs are
    // rebuilt from tabPages_ (cheap, shape-preserving in
    // TitleTabBar); an open picker rebuilds its model keeping the
    // query and selection.
    void refreshSessionUi();

    // Host label for tabs/tooltips. hostNames_ is filled by the
    // nodes event; a tab created before that (or for a host the
    // last nodes tick did not carry) must still show an
    // identifier, so fall back to the raw hosts list, then a
    // short id -- never empty for a remote host.
    QString hostDisplayName(const QString &host) const;

    // Sequential host colours (boss 2026-12-25: hash slots
    // collided, nodes read as the same colour). Remote hosts
    // take slots in first-seen order -- seeded from the nodes
    // list order so all known nodes are distinct immediately,
    // persisted so a host keeps its colour across restarts and
    // list reorderings. Local is fixed slot 0.
    std::vector<std::string> hostColorOrder_;
    bool hostColorOrderLoaded_ = false;
    QColor hostColorFor(const QString &host);

    void refreshTitleTabs();

    // Suspend/restore terminal IME while palette/picker owns
    // text input. The overlay search box is the only IME
    // target; a composition must never commit into the
    // session underneath (boss report v0.23.0).
    void setTerminalImeSuspended(bool suspended);

    // ---- deferred menu actions (v0.23.7 crash fix) ----
    // A QMenu action handler must NEVER do the work itself, and
    // singleShot(0) does not save it either: menu.exec() runs a
    // nested event loop that pumps the timer (and WA_DeleteOnClose
    // deferred deletes) before exec() returns, while the signal
    // that opened the menu (picker list clicked(), context-menu
    // request, tab-bar mouse handler) is still on the stack
    // below. Closing the picker there destroyed the list under
    // its own clicked() emission -- use-after-free, reproduced
    // offscreen (segfault) with the v0.23.6 pattern. So actions
    // only RECORD the chosen work; execMenu runs it after exec()
    // has returned, via singleShot so the opening signal stack
    // has unwound too.
    std::function<void()> menuChosen_;
    QAction *addDeferredAction(QMenu &menu, const QIcon &icon,
                               const QString &text,
                               std::function<void()> fn);
    QAction *addDeferredAction(QMenu &menu, const QString &text,
                               std::function<void()> fn);
    void execMenu(QMenu &menu, const QPoint &pos);

    // ---- + session picker ----
    // Right-aligned popover under the fixed titlebar +: search,
    // nodes grouped 本机 -> online paired -> online unpaired ->
    // offline, sessions status-sorted, already-open marked.
    // Node-row + opens the new-session menu. Model/view list;
    // keyboard: arrows/Ctrl+N/P, Enter, Esc.
    void showPicker(bool split = false,
                    Qt::Orientation orientation = Qt::Horizontal,
                    PickerMode mode = PickerSessions);
    void showNewPicker() { showPicker(false, Qt::Horizontal, PickerNew); }
    void refreshNewPicker();
    // Step 2 of new-session: cwd for the chosen agent/terminal,
    // auto-filled default (preset > focused session on that
    // node > recent/host session cwd > empty = host default).
    void enterPickerCwdStep(const QString &host,
                            const QString &type,
                            const QString &payload,
                            const QString &label,
                            int splitOrientation);
    void leavePickerCwdStep();
    void confirmPickerCwd();
    QString defaultNewCwd(const QString &host,
                          const QString &type,
                          const QString &payload);
    void closePicker(bool restoreFocus);
    int pickerHeight();
    void refreshPicker();
    bool handlePickerKey(QKeyEvent *key);
    void activatePickerRow(const QModelIndex &idx, bool plusClicked);

    // New-session menu for one node, flown out to the left of the
    // picker at the node row. Built-ins + Settings-defined custom
    // agents/terminals listed directly.
    void showNewPopup(const QString &host, const QPoint &rowGlobalTop);

    bool ensureConnected(const QString &host);

    // splitOrientation >= 0: open the created session into a
    // split of the current tab (bound at submit, #4).
    void createAgent(const QString &host, const QString &runtime,
                     const QJsonObject &extra,
                     int splitOrientation = -1);

    void createCustomAgent(const QString &host, const CustomAgent &agent,
                           int splitOrientation = -1,
                           const QString &cwdOverride = QString());

    // command is the program to run ("cmd", a custom
    // terminal's command) or empty for the host default
    // shell; args is its raw tail ("/k init.bat"), label the
    // custom terminal's name. On 本机 with the own daemon
    // these go out as structured createShell
    // program/args/label fields; official/remote keep the
    // joined command+args injection into the default shell
    // (terminal_launch_logic.h).
    void createTerminal(const QString &host, const QString &command,
                        int splitOrientation = -1,
                        const QString &cwd = QString(),
                        const QString &args = QString(),
                        const QString &label = QString());

    void queuePendingCreate(const QString &host, const char *kind,
                            int splitOrientation);

    void maybeSendPendingShellCommand(SessionPane *pane);

    // Pointers into map storage (findInHostMap, session_info.h);
    // valid until the next overview sync replaces the entry.
    // The previous `.value(host)` range-for returned addresses
    // into a temporary QVector -- dangling on every call, the
    // root cause of the repeated boss crashes through v0.23.12.
    const ChatInfo *findChat(const QString &host, const QString &session);
    const ChatInfo *findArchived(const QString &host,
                                 const QString &session);
    const MissionInfo *findMission(const QString &host,
                                   const QString &missionId);
    // The member a mission/ask row opens: the asker for an ask,
    // else needsYou first, then lead, then roster order.
    const ChatInfo *missionOpenTarget(const QString &host,
                                      const QString &missionId,
                                      const QString &asker = {});

    // ---- session tabs & split view ----
    // Each tab holds one pane, or two in a splitter. All panes stay
    // attached (background tabs keep receiving output); closing a
    // tab/pane only detaches. Layout persists in QSettings
    // (tabs/layout) and restores on startup; panes whose session
    // vanished are pruned when their host's overview arrives.
    // Shortcuts (Ctrl+Tab cycle, Alt+W close tab, split right/
    // down with a session chooser, Ctrl+Shift+W
    // close pane, Ctrl+Shift+[ / ] pane focus, Alt/Ctrl+1..9 jump)
    // are dispatched in handleShortcut above.
    // ---- command palette, host switcher, reserved shortcuts ----
    // Ctrl+Shift+P: fuzzy palette over every session (all nodes)
    // plus actions. Ctrl+Shift+H: host switcher in node order
    // （本机 -> 在线已配对 -> 在线未配对 -> 离线）. Alt/Ctrl+1..9
    // jumps to the tab with that 1-based index.
    //
    // Reserved keys are dispatched here from the application
    // event filter, before the focus widget sees them, so the
    // terminal cannot swallow them; every non-reserved key
    // (plain Ctrl+letter included: Ctrl+C/D/L/P, Ctrl+[, ...)
    // passes through untouched and reaches the terminal encoder.
    // Reserved set: Ctrl+Shift+P/H, Ctrl+,, Ctrl+Tab /
    // Ctrl+Shift+Tab, Alt+W, Ctrl+Shift+W, Ctrl+Shift+\ / - /
    // [ / ], Ctrl+Shift+F, Alt/Ctrl+1..9. (Ctrl+B/W/F are NOT
    // reserved: they reach the terminal, e.g. tmux prefix,
    // readline delete-word / forward-char.) In an editable
    // text field only the global ones (palette/host/settings)
    // fire, so Alt+W in the find bar still edits text;
    // a modal dialog (Settings, PIN, ...) disables them all.
    // The full list is documented in Settings -> 关于.
    // includeHidden keeps the delegate self row for the
    // account page; picker/palette hide it while the local
    // node replaces it.
    QVector<QJsonObject> orderedHosts(bool includeHidden = false);
    bool hostIsSelf(const QJsonObject &host) const;
    // Same physical daemon as the local node: delegate self, or
    // a host whose overview shares session ids with the
    // local overview (session ids are globally unique, so one
    // overlap proves the same runnerd behind both paths).
    bool hostIsLocalDuplicate(const QJsonObject &host) const;
    // Id-keyed form: is this host id another path to the same
    // daemon as "local" (self, or carrying a session the local
    // overview also carries)? canonicalHostId maps such ids to
    // "local" so notifications/tabs keep one identity （本机）.
    bool hostIdIsSelf(const QString &id) const;
    bool hostIdIsLocalDuplicate(const QString &id,
                                const QString &session) const;
    QString canonicalHostId(const QString &id,
                            const QString &session) const;
    // Pane for a session under either identity (local tab vs
    // self-node tab of the same session must not duplicate).
    SessionPane *paneForCanonical(const QString &host,
                                  const QString &session);
    // Sessions of one node in picker order: overall status
    // priority (needsYou/unread, working/starting, idle, error,
    // stopped last), agents before terminals and title only as
    // tie-breaks inside one status group, so refreshes don't
    // reshuffle rows whose status didn't change.
    QVector<ChatInfo> sessionsOf(const QString &host);
    static QString statusLabel(const QString &status, bool unread);

    enum Shortcut {
        ShortcutNone = 0,
        ShortcutPalette,
        ShortcutSession,
        ShortcutNewSession,
        ShortcutHost,
        ShortcutSettings,
        ShortcutNextTab,
        ShortcutPrevTab,
        ShortcutCloseTab,
        ShortcutRestoreTab,
        ShortcutStopSession,
        ShortcutResumeSession,
        ShortcutClosePane,
        ShortcutSplitRight,
        ShortcutSplitDown,
        ShortcutPrevPane,
        ShortcutNextPane,
        ShortcutFind,
        ShortcutJumpTab = 100, // + digit 1..9
    };
    Shortcut classifyShortcut(QKeyEvent *key) const;
    bool focusInEditableText();
    // True when the key was a reserved shortcut and is consumed.
    bool handleShortcut(QKeyEvent *key);
    // Customizable bindings (shortcut_logic.h): action id ->
    // canonical sequence, persisted shortcuts/<id>, edited on
    // the 快捷键 settings page with conflict checks.
    QMap<QString, QString> customShortcuts_;
    void loadCustomShortcuts();
    bool handleCustomShortcut(QKeyEvent *key);

    void toggleOverlay(const QString &kind);
    // Frameless square popup under the titlebar, keyboard-first:
    // type to fuzzy-filter, arrows/Ctrl+N/P move, Enter runs,
    // Esc closes, click-outside closes (event filter).
    void showOverlay(const QString &kind);
    QVector<PaletteItem> buildOverlayItems(const QString &kind);
    QVector<PaletteItem> buildSettingsItems();
    int overlayHeight();
    void refreshOverlay(const QString &query);
    bool handleOverlayKey(QKeyEvent *key);
    void closeOverlay(bool restoreFocus);
    void executeOverlayItem(const QModelIndex &idx);

    QVector<PaletteItem> buildHostItems();

    // Enter in the host switcher: focus the node's active/open
    // session, else the session most needing attention
    // (palette_logic::pickSessionIndex). Offline / unpaired /
    // empty nodes toast (and start connect/PIN where applicable).
    void selectNode(const QString &host);

    // Switch contexts (Ctrl+Shift+K, palette Chats submenu and
    // the palette root session list) share this order: already-
    // open sessions first, most-recently-used first (tab order
    // for panes never focused this run), then unopened sessions
    // status-sorted across nodes. Mission asks follow the open
    // group (they need an answer); archived restore entries
    // stay last. The + picker is unchanged (node-grouped,
    // status-sorted, already-open greyed).
    QVector<PaletteItem> buildSessionItems();
    QVector<PaletteItem> buildPaletteItems();

    SessionPane *paneFor(const QString &host, const QString &session);
    SessionPane *paneForTerminal(QObject *obj);
    int tabIndexOfPane(SessionPane *pane);
    TabPage *activeTab();
    SessionPane *focusedPane();
    // A pane counts as viewed only while its tab is current in a
    // visible, active, non-minimized window with no modal dialog
    // covering it. Background attach / overview refresh must
    // never clear unread or send markViewed (boss rule); only
    // actual viewing does.
    bool isPaneViewed(SessionPane *pane);
    void markPaneViewed(SessionPane *pane, bool force);
    // Focus/activation entry point: every pane of the current tab
    // is on screen (both split halves), so all count as viewed.
    // Force-send: server unread may be set even when our local
    // flag is not (restored tab before first overview).
    void markActiveTabViewed();
    int newSessionCols();
    int newSessionRows();

    SessionPane *makePane(const QString &host, const QString &session,
                          const QString &title);

    // After a snapshot, re-assert our viewport: the snapshot may
    // have been made for another size (official app, pre-layout
    // default) and the host only redraws pwsh/PSReadLine prompts
    // on a resize it actually receives.
    void resendViewport(SessionPane *pane);

    // ---- lazy attach (v0.17.0) ----
    bool paneInCurrentTab(SessionPane *pane);
    // Controller became "none" on a visible pane: take the
    // size automatically instead of showing 接管尺寸.
    void maybeAutoTakeControl(SessionPane *pane);
    // Adaptive scrollback (v0.19.0, scrollback_budget.h):
    // current-tab live panes get the full user setting;
    // background panes and stopped placeholders share the
    // reduced pool, bounding the total retained-line cap
    // across all panes. Idempotent; called on activation
    // (before detach/attach, so a restored pane is back at
    // full before its snapshot arrives), on attach, on
    // settings change, and when panes come/go or stop.
    void rebalanceScrollback();
    static QString lazyPlaceholderNote();
    static QString stoppedPlaceholderNote(
        const SessionPane *pane);
    // Put a non-attached pane into its placeholder state (reset
    // frees scrollback). No-op for a live current-tab pane: its
    // snapshot replaces whatever note is showing.
    void showPanePlaceholder(SessionPane *pane);
    qint64 totalPaneMemoryBytes();
    // Attach every pane of the current tab (both split halves)
    // that needs it. Called on activation (focusPane) only;
    // overview/connect/status retries call attachPane directly,
    // which enforces the same current-tab rule.
    void attachVisiblePanes();
    // Detach every attached pane outside the current tab and
    // drop it to a placeholder, freeing its scrollback. Runs on
    // activation; background panes then receive no output and
    // cost no feed/paint -- status/unread still arrive via
    // overview/status.
    void detachBackgroundPanes();

    // Send openSession for a current-tab pane. Background panes
    // are refused here -- the single choke point every caller
    // (overview sync, reconnect, status-resume, restart, picker)
    // funnels through -- and left as placeholders instead.
    bool attachPane(SessionPane *pane);
    void detachPane(SessionPane *pane);

    // ---- perf summary (only while perf_log is enabled) ----
    void applyPerfEnabled();
    // One summary line per interval (deltas since the last),
    // plus a per-pane line: feed/paint timings, grid, scrollback
    // rows and memory estimate, attached vs placeholder.
    void writePerfSummary();

    // (Re)build a tab page's layout from its panes: single pane
    // directly, two panes in a splitter. Pane widgets are
    // reparented, terminal state survives split/unsplit/move.
    void rebuildTabPage(TabPage *tab, const QList<int> &sizes = {});

    void refreshTab(int index);
    void refreshAllTabs();

    TabPage *addTab(SessionPane *pane);

    // ---- tab pin (v0.22.0) ----
    static QString prefKey(const QString &host,
                           const QString &session);
    bool sessionPinned(const QString &host,
                       const QString &session) const;
    QString manualTitle(const QString &host,
                        const QString &session) const;
    // Display title for a session: manual override > agent
    // title > session id prefix (session_title_logic).
    QString displayTitle(const QString &host, const QString &session,
                         const QString &agentTitle) const;
    void setManualTitle(const QString &host, const QString &session,
                        const QString &manual);
    void saveTabPrefs();
    void updatePref(const QString &host, const QString &session,
                    const std::function<void(QJsonObject &)> &fn);
    // Restore the pinned-prefix invariant after pin/unpin,
    // split moves or restore: stable partition, QTabWidget
    // order rebuilt to match, current tab preserved.
    void enforcePinOrder();
    void setSessionPinned(const QString &host,
                          const QString &session, bool pinned);

    // Make `pane` the focused pane of its tab (activating the tab)
    // and sync current session + titlebar tab state.
    // Activation entry point (tab switch, picker, notification,
    // close-neighbor, split focus): lazy attach swaps here --
    // background panes detach to placeholders, the newly current
    // tab's panes attach and repaint from snapshot. markViewed
    // fires only from here / window activation, never from
    // background overview or attach.
    void focusPane(SessionPane *pane, bool grabFocus);

    void onTabChanged(int index);

    void cycleTab(int direction);
    void cyclePane(int direction);

    // Picker / notification entry: open a tab for the
    // session, or focus its existing pane.
    void openChat(const ChatInfo &chat);

    // Open `chat` as the second pane of the active tab (or move its
    // existing pane there). Already-split tab: the unfocused pane
    // is detached and replaced (its session keeps running).
    void openInSplit(const ChatInfo &chat, Qt::Orientation orientation);
    // Into a specific tab (pending split target, #4); falls
    // back to a new tab when that tab is gone.
    void openInSplitTab(const ChatInfo &chat,
                        Qt::Orientation orientation, int targetTabId);

    void insertPaneIntoSplit(TabPage *tab, SessionPane *pane,
                             Qt::Orientation orientation);

    // Detach `pane` from its tab without deleting it (move), or
    // with detach+delete handled by closePane. Empty tabs vanish;
    // a split left with one pane unsplits.
    void removePaneFromTab(SessionPane *pane, bool deletePane);

    void closePane(SessionPane *pane);

    void closeTab(int index);
    // Record a user-closed tab / pane on the Ctrl+Shift+Z
    // stack (tabs_logic::pushClosedTab dedups + caps).
    void recordClosedTab(TabPage *tab, int index);
    void recordClosedPane(SessionPane *pane);
    // Ctrl+Shift+Z: reopen the most recently closed tab at
    // its old position (split arrangement included), one
    // entry per press. Toasts when the stack is empty.
    void restoreClosedTab();
    // Confirm before detaching panes whose session is still
    // running (boss 2026-12-28); true = proceed. One dialog
    // for the whole batch (close-other-tabs included).
    bool confirmClosePanes(const QVector<SessionPane *> &panes);
    void closeOtherTabs(int keep);

    void unsplitTab(int index);

    // Session chooser for split buttons/shortcuts: every known
    // session except those already in the active tab; sessions open
    // in other tabs are moved into the split.
    void splitCurrentWithChooser(Qt::Orientation orientation);

    void onTabContextMenu(int index, const QPoint &global);

    // Overview is authoritative for a host: update its panes'
    // title/status, attach resumed/unattached current-tab ones,
    // keep background ones as placeholders, and prune
    // panes whose session no longer exists (archived elsewhere, or
    // a restored tab for a deleted session).
    void syncPanesWithOverview(
            const QString &host, const QVector<ChatInfo> &chats,
            const overview_diff::ChatsDiff &diff);

    QString tabsLayoutJson();

    void restoreTabs();

    void promptPin(const QString &host, const QString &message);

    // ---- session actions (fork/restart/stop/restore) ----
    // Availability from session_actions_logic (protocol facts);
    // destructive stop always confirms, restart confirms while
    // work is in flight.
    session_actions_logic::Actions actionsFor(const ChatInfo &chat);
    void forkSession(const ChatInfo &chat);
    void restartSession(const ChatInfo &chat);
    void stopSession(const ChatInfo &chat);
    void resumeSession(const ChatInfo &chat);
    // Ctrl+Shift+X / Ctrl+Shift+R (official Runner parity,
    // boss 2026-12-29): stop / resume the focused pane's
    // session. Stop keeps the existing confirmation.
    void stopFocusedSession();
    void resumeFocusedSession();
    void restoreArchived(const ChatInfo &chat,
                         int splitOrientation = -1);
    // Shared action block for picker + tab context menus.
    // `openActions` adds 打开/分屏 (picker); tab menu has its own
    // split/close block instead.
    void addSessionActions(QMenu &menu, const ChatInfo &chat,
                           bool openActions);

    void showSessionContextMenu(const ChatInfo &chat,
                                const QPoint &global);
};
