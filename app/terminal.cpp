// Terminal widget backed by libghostty-vt 1.0.2 (see terminal.h).
#include "terminal.h"
#include "ime_log.h"

#include <QApplication>
#include <QClipboard>
#include <QContextMenuEvent>
#include <QDir>
#include <QDragEnterEvent>
#include <QDropEvent>
#include <QFileInfo>
#include <QMimeData>
#include <QProcess>
#include <QToolTip>
#include <QDateTime>
#include <QDesktopServices>
#include <QFontMetrics>
#include <QGuiApplication>
#include <QHBoxLayout>
#include <QInputMethod>
#include <QKeyEvent>
#include <QLabel>
#include <QLineEdit>
#include <QMenu>
#include <QMessageBox>
#include <QMouseEvent>
#include <QPainter>
#include <QSettings>
#include <QTimer>
#include <QToolButton>
#include <QUrl>
#include <QWheelEvent>

#include <algorithm>
#include <cmath>
#include <cstring>
#include <mutex>

#include "box_drawing.h"
#include "cwd_logic.h"
#include "dpi_logic.h"
#include "emoji_fit_logic.h"
#include "glyph_cache.h"
#include "memory_guard_logic.h"
#include "perf_log.h"
#include "selection_geometry_logic.h"
#include "scrollbar_logic.h"
#include "url_detect.h"

#ifndef GHOSTTY_STATIC
#define GHOSTTY_STATIC
#endif
#include <ghostty/vt.h>

// Rosé Pine Dawn (upstream Runner Light terminal palette): the
// fallback when a host's Overview carries no terminalPalette
// (older hosts, and the local daemon, which has no palette
// getter). Hosts that do send one override it per pane.
static const QColor kSearchHit(0xf6, 0xc1, 0x77);     // gold, translucent use
static const QColor kSearchCurrent(0xea, 0x9d, 0x34); // gold

using Palette = session_actions_logic::Palette;
using Rgb = session_actions_logic::Rgb;

static Palette defaultPalette() {
    return session_actions_logic::lightPalette();
}

static QColor toQColor(GhosttyColorRgb c) { return QColor(c.r, c.g, c.b); }
static QColor toQColor(Rgb c) { return QColor(c.r, c.g, c.b); }
static GhosttyColorRgb toGhostty(Rgb c) { return {c.r, c.g, c.b}; }

// SGR 2 faint/dim: blend fg toward bg. Light palette 0.40
// (not the old 0.58: pwsh PSReadLine inline prediction hint
// looked like typed text). Dark palette 0.65: at 0.40 on
// #40434B, already-grey faint text (pi 》 lines) sank into
// the background and was unreadable (boss report).
static QColor faintBlend(const QColor &fg, const QColor &bg) {
    auto lum = [](const QColor &c) {
        auto lin = [](double v) {
            return v <= 0.03928 ? v / 12.92
                                : std::pow((v + 0.055) / 1.055, 2.4);
        };
        return 0.2126 * lin(c.redF()) + 0.7152 * lin(c.greenF()) +
               0.0722 * lin(c.blueF());
    };
    auto contrast = [&lum](const QColor &a, const QColor &b) {
        double la = lum(a), lb = lum(b);
        if (la < lb) std::swap(la, lb);
        return (la + 0.05) / (lb + 0.05);
    };
    const bool darkBg = lum(bg) < 0.18;
    double k = darkBg ? 0.65 : 0.40;
    auto blend = [&fg, &bg](double t) {
        return QColor::fromRgbF(
            std::clamp(bg.redF() + (fg.redF() - bg.redF()) * t, 0.0, 1.0),
            std::clamp(bg.greenF() + (fg.greenF() - bg.greenF()) * t, 0.0, 1.0),
            std::clamp(bg.blueF() + (fg.blueF() - bg.blueF()) * t, 0.0, 1.0));
    };
    // Contrast floor: faint text whose fg is already dim
    // (PSReadLine prediction in bright black on #40434B) must
    // stay readable -- walk toward fg, then past it away from
    // bg, until ~2.0:1 (higher would erase the
    // faint distinction on the light palette). Typed (non-faint) text never blends.
    while (contrast(blend(k), bg) < 2.0 && k < 2.0) k += 0.05;
    return blend(k);
}

static GhosttyMods toMods(Qt::KeyboardModifiers mods) {
    GhosttyMods out = 0;
    if (mods & Qt::ShiftModifier) out |= GHOSTTY_MODS_SHIFT;
    if (mods & Qt::ControlModifier) out |= GHOSTTY_MODS_CTRL;
    if (mods & Qt::AltModifier) out |= GHOSTTY_MODS_ALT;
    if (mods & Qt::MetaModifier) out |= GHOSTTY_MODS_SUPER;
    return out;
}

// --- libghostty-vt effect callbacks (userdata = TerminalWidget*) ---
static void onWritePty(GhosttyTerminal, void *userdata, const uint8_t *data,
                       size_t len) {
    auto *self = static_cast<TerminalWidget *>(userdata);
    // Replies to device queries (DA, CPR, OSC color queries, ...) go
    // back to the program through the same input channel as typing.
    emit self->inputBytes(
        QByteArray(reinterpret_cast<const char *>(data), int(len)));
}
static bool onColorScheme(GhosttyTerminal, void *userdata,
                          GhosttyColorScheme *out) {
    // Follow the effective palette: a dark host palette must
    // report dark so programs pick matching variants.
    auto *self = static_cast<TerminalWidget *>(userdata);
    Palette p = self->palette();
    if (!p.valid) p = defaultPalette();
    *out = p.isDark() ? GHOSTTY_COLOR_SCHEME_DARK
                      : GHOSTTY_COLOR_SCHEME_LIGHT;
    return true;
}
static bool onSize(GhosttyTerminal, void *userdata, GhosttySizeReportSize *out) {
    auto *self = static_cast<TerminalWidget *>(userdata);
    out->rows = uint16_t(self->rows());
    out->columns = uint16_t(self->cols());
    out->cell_width = uint32_t(self->cellWidthPx());
    out->cell_height = uint32_t(self->cellHeightPx());
    return true;
}
static void onBell(GhosttyTerminal, void *userdata); // below, needs TerminalWidget
static void onClipboardWrite(GhosttyTerminal, void *,
                             const GhosttyClipboardWrite *write) {
    // OSC 52: programs may set the clipboard (copy from tmux/vim).
    for (size_t i = 0; i < write->contents_len; ++i) {
        const GhosttyClipboardContent &c = write->contents[i];
        QString mime = QString::fromUtf8(
            reinterpret_cast<const char *>(c.mime.ptr), int(c.mime.len));
        if (mime.startsWith(QStringLiteral("text/plain")) ||
            mime == QStringLiteral("text")) {
            QGuiApplication::clipboard()->setText(QString::fromUtf8(
                reinterpret_cast<const char *>(c.data.ptr), int(c.data.len)));
            break;
        }
    }
    if (write->reply) {
        GhosttyClipboardWriteReply reply{};
        reply.size = sizeof(reply);
        reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS;
        reply.remember = false;
        write->reply(write, &reply);
    }
}

// PNG decoder for Kitty graphics: libghostty-vt hands us the PNG
// bytes and expects RGBA pixels in a buffer from its allocator.
// QImage does the decode (PNG plugin is in the static Qt bundle).
static bool decodePng(void *, const GhosttyAllocator *allocator,
                      const uint8_t *data, size_t dataLen,
                      GhosttySysImage *out) {
    QImage image;
    if (!image.loadFromData(data, int(dataLen), "PNG")) return false;
    image = image.convertToFormat(QImage::Format_RGBA8888);
    if (image.isNull() || image.width() <= 0 || image.height() <= 0)
        return false;
    size_t len = size_t(image.width()) * size_t(image.height()) * 4;
    uint8_t *buf = ghostty_alloc(allocator, len);
    if (!buf) return false;
    // QImage rows may be padded; copy row by row, tightly packed.
    for (int y = 0; y < image.height(); ++y)
        std::memcpy(buf + size_t(y) * size_t(image.width()) * 4,
                    image.constScanLine(y), size_t(image.width()) * 4);
    out->width = uint32_t(image.width());
    out->height = uint32_t(image.height());
    out->data = buf;
    out->data_len = len;
    return true;
}

static void registerPngDecoder() {
    // Process-global and not thread-safe: set once, before any
    // terminal can receive an image.
    static std::once_flag once;
    std::call_once(once, [] {
        // The value is the function pointer itself (like the
        // terminal effect callbacks), not a pointer to it.
        ghostty_sys_set(GHOSTTY_SYS_OPT_DECODE_PNG,
                        reinterpret_cast<const void *>(&decodePng));
    });
}

TerminalWidget::TerminalWidget(QWidget *parent) : QWidget(parent) {
    setFocusPolicy(Qt::StrongFocus);
    setAttribute(Qt::WA_InputMethodEnabled, true);
    setMouseTracking(true);
    setAcceptDrops(true); // drop files -> quoted paths inserted
    font_ = QFont("Cascadia Mono", 11);
    font_.setStyleHint(QFont::Monospace);
    font_.setFixedPitch(true);
    font_.setHintingPreference(QFont::PreferNoHinting);
    settings_ = loadSettings();
    effectiveScrollbackLines_ = settings_.scrollbackLines;
    wordBoundary_ = worddelimiters::codepoints(settings_.wordDelimiters);
    autoCopy_ = settings_.copyOnSelect;
    updateCellSize();
    createTerminal();
    buildFindBar();
    animClock_.start();
    animTimer_ = new QTimer(this);
    animTimer_->setSingleShot(true);
    connect(animTimer_, &QTimer::timeout, this,
            [this] { update(); });
    blinkTimer_ = new QTimer(this);
    blinkTimer_->setInterval(530);
    connect(blinkTimer_, &QTimer::timeout, this, [this] {
        // Phase is time-derived in paint; this tick only
        // schedules the repaint that shows the flip.
        // Not hasFocus(): in the real window keyboard focus often
        // sits on the titlebar/MainWindow while this pane is the
        // active one, which silently froze the blink (boss report
        // v0.16.10, after the DECSCUSR fix). Visible + enabled is
        // enough; paint decides cursor visibility.
        if (isVisible() && settings_.cursorBlink) update();
    });
    blinkTimer_->start();
    cursorRecheckTimer_ = new QTimer(this);
    cursorRecheckTimer_->setSingleShot(true);
    connect(cursorRecheckTimer_, &QTimer::timeout, this, [this] {
        // Deadline for a held cursor latch and/or a pending
        // IME anchor candidate: re-sample (confirms a stable
        // pending cell), then repaint (releases a held latch
        // whose evidence stayed sustained).
        if (refreshCursorPosition() && hasFocus() &&
            !ime_.composing() && !ime_.suspended())
            QGuiApplication::inputMethod()->update(
                Qt::ImCursorRectangle);
        update();
    });
    feedUpdateTimer_ = new QTimer(this);
    feedUpdateTimer_->setSingleShot(true);
    connect(feedUpdateTimer_, &QTimer::timeout, this, [this] {
        if (isVisible()) update();
        else paintDirty_ = true;
    });
    resizeTimer_ = new QTimer(this);
    resizeTimer_->setSingleShot(true);
    connect(resizeTimer_, &QTimer::timeout, this,
            [this] { applyGridFromWidget(); });
    autoscrollTimer_ = new QTimer(this);
    autoscrollTimer_->setInterval(50);
    connect(autoscrollTimer_, &QTimer::timeout, this, [this] {
        // Selection drag autoscroll: one row per tick while the
        // gesture asks for it, then continue the drag at the edge.
        if (!selecting_ || !gesture_) { autoscrollTimer_->stop(); return; }
        GhosttySelectionGestureAutoscroll dir =
            GHOSTTY_SELECTION_GESTURE_AUTOSCROLL_NONE;
        ghostty_selection_gesture_get(
            gesture_, term_, GHOSTTY_SELECTION_GESTURE_DATA_AUTOSCROLL, &dir);
        if (dir == GHOSTTY_SELECTION_GESTURE_AUTOSCROLL_NONE) {
            autoscrollTimer_->stop();
            return;
        }
        GhosttySelectionGestureEvent tick = nullptr;
        if (ghostty_selection_gesture_event_new(
                nullptr, &tick,
                GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_AUTOSCROLL_TICK) !=
            GHOSTTY_SUCCESS)
            return;
        GhosttyPointCoordinate vp{uint16_t(qMax(0, cols_ / 2)),
                                  uint32_t(dir ==
                                                   GHOSTTY_SELECTION_GESTURE_AUTOSCROLL_UP
                                               ? 0
                                               : qMax(0, rows_ - 1))};
        GhosttySelectionGestureGeometry geo{uint32_t(cols_), uint32_t(cellW_),
                                            uint32_t(padX()),
                                            uint32_t(height())};
        ghostty_selection_gesture_event_set(
            tick, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_VIEWPORT, &vp);
        ghostty_selection_gesture_event_set(
            tick, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_GEOMETRY, &geo);
        setGestureWordBoundaries(tick);
        GhosttySelection sel{};
        if (ghostty_selection_gesture_event(gesture_, term_, tick, &sel) ==
            GHOSTTY_SUCCESS)
            ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, &sel);
        ghostty_selection_gesture_event_free(tick);
        invalidateFrameCache(); // selection + scroll: full paint
        update();
    });
}

TerminalWidget::~TerminalWidget() {
    if (search_) ghostty_search_free(search_);
    if (gesture_) ghostty_selection_gesture_free(gesture_, term_);
    if (mouseEvent_) ghostty_mouse_event_free(mouseEvent_);
    if (mouseEnc_) ghostty_mouse_encoder_free(mouseEnc_);
    if (keyEvent_) ghostty_key_event_free(keyEvent_);
    if (keyEnc_) ghostty_key_encoder_free(keyEnc_);
    if (imageIter_) ghostty_render_state_image_iterator_free(imageIter_);
    if (rowCells_) ghostty_render_state_row_cells_free(rowCells_);
    if (rowIter_) ghostty_render_state_row_iterator_free(rowIter_);
    if (render_) ghostty_render_state_free(render_);
    if (term_) ghostty_terminal_free(term_);
}

void TerminalWidget::createTerminal() {
    registerPngDecoder();
    ghostty_terminal_new(nullptr, &term_, uint16_t(cols_), uint16_t(rows_));
    ghostty_render_state_new(nullptr, &render_);
    ghostty_render_state_row_iterator_new(nullptr, &rowIter_);
    ghostty_render_state_row_cells_new(nullptr, &rowCells_);
    ghostty_render_state_image_iterator_new(nullptr, &imageIter_);
    ghostty_key_encoder_new(nullptr, &keyEnc_);
    ghostty_key_event_new(nullptr, &keyEvent_);
    ghostty_mouse_encoder_new(nullptr, &mouseEnc_);
    ghostty_mouse_event_new(nullptr, &mouseEvent_);
    ghostty_selection_gesture_new(nullptr, &gesture_);

    void *self = this;
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_USERDATA, self);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                         reinterpret_cast<const void *>(&onWritePty));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_BELL,
                         reinterpret_cast<const void *>(&onBell));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                         reinterpret_cast<const void *>(&onColorScheme));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SIZE,
                         reinterpret_cast<const void *>(&onSize));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                         reinterpret_cast<const void *>(&onClipboardWrite));
    applyTerminalOptions();
    applyTheme();
    ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                            uint32_t(cellW_), uint32_t(cellH_));
}


static void onBell(GhosttyTerminal, void *userdata) {
    static_cast<TerminalWidget *>(userdata)->bellEffect();
}

TerminalWidget::Settings TerminalWidget::loadSettings() {
    // Process-wide cache (v0.20.0, startup): every pane ctor used
    // to re-read nine QSettings values (registry hits on
    // Windows) during tab restore. The first load wins;
    // applySettings() refreshes the cache, and the settings
    // dialog applies through it, so a later pane never sees a
    // stale value.
    if (settingsCache()) return *settingsCache();
    QSettings s;
    Settings out;
    out.lineHeight = qBound(1.0, s.value("terminal/lineHeight", 1.0).toDouble(), 1.6);
    out.scrollbackLines = qBound(100, s.value("terminal/scrollbackLines", 10000).toInt(), 200000);
    out.cursorStyle = qBound(0, s.value("terminal/cursorStyle", 0).toInt(), 2);
    out.cursorBlink = s.value("terminal/cursorBlink", false).toBool();
    out.bell = qBound(0, s.value("terminal/bell", 0).toInt(), 2);
    out.copyOnSelect = s.value("terminal/autoCopy", false).toBool();
    out.pasteConfirm = s.value("terminal/pasteConfirm", true).toBool();
    out.middleClickPaste = s.value("terminal/middleClickPaste", true).toBool();
    out.showScrollbar = s.value("terminal/showScrollbar", false).toBool();
    out.wordDelimiters = s.value("terminal/wordDelimiters",
                                 worddelimiters::defaultDelimiters())
                             .toString();
    settingsCache() = out;
    return out;
}

std::optional<TerminalWidget::Settings> &
TerminalWidget::settingsCache() {
    static std::optional<Settings> cache;
    return cache;
}

void TerminalWidget::applyTerminalOptions() {
    if (!term_) return;
    // Line cap AND byte cap (memory guard): lines alone do not
    // bound RAM (wide lines / image pages), and SIZE_MAX here
    // was one leg of the 60G local-load growth.
    size_t bytes = size_t(memory_guard::scrollbackMaxBytes(
        effectiveScrollbackLines_));
    size_t lines = size_t(qMax(1, effectiveScrollbackLines_));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, &bytes);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, &lines);
    GhosttyCursorStyle style = settings_.cursorStyle == 1
        ? GHOSTTY_CURSOR_STYLE_UNDERLINE
        : settings_.cursorStyle == 2 ? GHOSTTY_CURSOR_STYLE_BAR
                                     : GHOSTTY_CURSOR_STYLE_BLOCK;
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE, &style);
    bool blink = settings_.cursorBlink;
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK, &blink);
}

void TerminalWidget::applySettings(const Settings &settings) {
    // A pane at the full allowance follows the user setting; a
    // reduced background pane stays reduced (clamped to the new
    // setting). The main window rebalances roles right after.
    if (effectiveScrollbackLines_ >= settings_.scrollbackLines)
        effectiveScrollbackLines_ = settings.scrollbackLines;
    else
        effectiveScrollbackLines_ =
            qMin(effectiveScrollbackLines_, settings.scrollbackLines);
    settings_ = settings;
    settingsCache() = settings; // keep loadSettings() current
    blinkEpochMs_ = animClock_.elapsed(); // visible phase now
    if (blinkTimer_) blinkTimer_->start(); // phase from toggle
    wordBoundary_ = worddelimiters::codepoints(settings_.wordDelimiters);
    autoCopy_ = settings.copyOnSelect;
    applyTerminalOptions();
    updateCellSize();
    if (term_)
        ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                                uint32_t(cellW_), uint32_t(cellH_));
    syncGridToWidget(true);
    invalidateFrameCache(); // cell size / line height may change
    update();
}

void TerminalWidget::setScrollbackBudget(int lines) {
    lines = qBound(1, lines, qMax(1, settings_.scrollbackLines));
    if (lines == effectiveScrollbackLines_) return;
    effectiveScrollbackLines_ = lines;
    // Lowering prunes eligible history pages immediately in
    // libghostty-vt; raising only affects future retention, so
    // restoring before attach is what preserves snapshot lines.
    applyTerminalOptions();
}

void TerminalWidget::bellEffect() {
    if (settings_.bell == 0) {
        QApplication::beep();
    } else if (settings_.bell == 1) {
        bellFlashUntilMs_ = QDateTime::currentMSecsSinceEpoch() + 180;
        update();
        QTimer::singleShot(200, this, [this] { update(); });
    }
}

void TerminalWidget::setSuppressBold(bool on) {
    if (suppressBold_ == on) return;
    suppressBold_ = on;
    // Padding follows shell-ness: the column count changes
    // with it, so re-derive the grid from the widget size.
    if (width() > 0) syncGridToWidget(true);
    forceFullPaint_ = true;
    repaint(); // synchronous: offscreen grab() otherwise stale
}

void TerminalWidget::setPalette(const Palette &palette) {
    if (palette_ == palette) return; // overview ticks: no flicker
    const bool wasDark =
        (palette_.valid ? palette_ : defaultPalette()).isDark();
    palette_ = palette;
    restyleFindBar();
    glyphcache::shared().invalidateTheme();
    if (term_) applyTheme();
    invalidateFrameCache(); // theme change: full paint
    update();
    // Programs that subscribed with DECSET 2031 expect an
    // unsolicited CSI ?997 report when the scheme flips;
    // without it a running TUI (pi) keeps its startup variant
    // after a theme switch. Query paths (OSC 10/11, CSI ?996n)
    // are answered by libghostty from applyTheme/onColorScheme.
    const bool isDark =
        (palette_.valid ? palette_ : defaultPalette()).isDark();
    if (term_ && wasDark != isDark && modeEnabled(2031)) {
        uint8_t buf[32];
        size_t written = 0;
        if (ghostty_color_scheme_report_encode(
                isDark ? GHOSTTY_COLOR_SCHEME_DARK
                       : GHOSTTY_COLOR_SCHEME_LIGHT,
                buf, sizeof(buf), &written) == GHOSTTY_SUCCESS)
            emit inputBytes(QByteArray(
                reinterpret_cast<const char *>(buf), int(written)));
    }
}

void TerminalWidget::setPathContext(bool localHost, const QString &cwd,
                                    const QString &title,
                                    const QString &runtime, bool isShell) {
    localHost_ = localHost;
    cwd_ = cwd;
    shell_ = pathdetect::guessShell(title, runtime, isShell, cwd);
}

QString TerminalWidget::reportedDirectory() const {
    if (!term_) return QString();
    GhosttyString pwd{};
    if (ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_PWD,
                             &pwd) != GHOSTTY_SUCCESS ||
        !pwd.ptr || pwd.len == 0)
        return QString();
    std::string raw(reinterpret_cast<const char *>(pwd.ptr),
                    pwd.len);
    return QString::fromStdString(cwd_logic::decodeReportedPwd(raw));
}

QString TerminalWidget::resolveLocalPath(const QString &path) const {
    if (!localHost_ || path.isEmpty()) return QString();
    QString p = path;
    if (p.startsWith(QStringLiteral("~/")) ||
        p.startsWith(QStringLiteral("~\\")))
        return QDir::homePath() + p.mid(1);
    QFileInfo info(p);
    if (info.isAbsolute()) return QDir::cleanPath(p);
    if (cwd_.isEmpty()) return QString();
    return QDir::cleanPath(QDir(cwd_).filePath(p));
}

void TerminalWidget::activateLink(const LinkSpan &link, bool reveal,
                                  const QPoint &globalPos) {
    if (!link.isPath()) {
        QDesktopServices::openUrl(QUrl(link.url));
        return;
    }
    QString local = resolveLocalPath(link.path);
    QFileInfo info(local);
    if (!local.isEmpty() && info.exists()) {
        if (reveal && !info.isDir()) {
#ifdef Q_OS_WIN
            QProcess::startDetached(
                QStringLiteral("explorer.exe"),
                {QStringLiteral("/select,") +
                 QDir::toNativeSeparators(local)});
#else
            QDesktopServices::openUrl(
                QUrl::fromLocalFile(info.absolutePath()));
#endif
        } else {
            QDesktopServices::openUrl(QUrl::fromLocalFile(local));
        }
        return;
    }
    // Remote path, or local path that does not exist here: never
    // guess a mapping — copy it and say so.
    QGuiApplication::clipboard()->setText(link.path);
    QToolTip::showText(
        globalPos,
        (localHost_ ? QStringLiteral("本地不存在此路径，已复制：")
                    : QStringLiteral("远程路径无法在本机打开，已复制：")) +
            link.path,
        this);
}

void TerminalWidget::insertFilePaths(const QStringList &paths) {
    if (paths.isEmpty()) return;
    // Quoted per session shell (PowerShell/cmd/POSIX/agent), one
    // trailing space so the next typed word does not glue on.
    // Windows shells get native separators (Qt URLs use '/').
    QStringList adjusted = paths;
    if (shell_ == pathdetect::Shell::PowerShell ||
        shell_ == pathdetect::Shell::Cmd)
        for (QString &path : adjusted)
            path = QDir::toNativeSeparators(path);
    sendPasteText(pathdetect::quotePaths(adjusted, shell_) + ' ', false);
}

void TerminalWidget::dragEnterEvent(QDragEnterEvent *event) {
    if (event->mimeData()->hasUrls() || event->mimeData()->hasText())
        event->acceptProposedAction();
}
void TerminalWidget::dragMoveEvent(QDragMoveEvent *event) {
    if (event->mimeData()->hasUrls() || event->mimeData()->hasText())
        event->acceptProposedAction();
}
void TerminalWidget::dropEvent(QDropEvent *event) {
    setFocus();
    const QMimeData *mime = event->mimeData();
    QStringList paths;
    for (const QUrl &url : mime->urls())
        if (url.isLocalFile()) paths.append(url.toLocalFile());
    if (!paths.isEmpty()) {
        insertFilePaths(paths);
        event->acceptProposedAction();
    } else if (mime->hasText()) {
        sendPasteText(mime->text(), true);
        event->acceptProposedAction();
    }
}

void TerminalWidget::applyTheme() {
    Palette p = palette_.valid ? palette_ : defaultPalette();
    GhosttyColorRgb fg = toGhostty(p.foreground);
    GhosttyColorRgb bg = toGhostty(p.background);
    GhosttyColorRgb cursor = toGhostty(p.cursor);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND, &fg);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND, &bg);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_CURSOR, &cursor);
    GhosttyColorRgb palette[256];
    for (int i = 0; i < 16; ++i) palette[i] = toGhostty(p.ansi[i]);
    for (int i = 0; i < 216; ++i) {
        auto ch = [](int v) { return uint8_t(v == 0 ? 0 : 55 + 40 * v); };
        palette[16 + i] = {ch(i / 36), ch((i / 6) % 6), ch(i % 6)};
    }
    for (int i = 0; i < 24; ++i) {
        uint8_t v = uint8_t(8 + 10 * i);
        palette[232 + i] = {v, v, v};
    }
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_PALETTE, palette);
}

void TerminalWidget::updateCellSize() {
    QFontMetrics fm(font_);
    QFontMetricsF fmf(font_);
    cellWf_ = qMax<qreal>(1, fmf.horizontalAdvance(QLatin1Char('M')));
    cellW_ = qMax(1, int(std::lround(cellWf_)));
    cellH_ = qMax(1, int(std::lround(fm.height() * settings_.lineHeight)));
}

void TerminalWidget::resetTerminal() {
    ghostty_terminal_reset(term_);
    applyTheme(); // reset may restore library default colors
    ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                            uint32_t(cellW_), uint32_t(cellH_));
    if (gesture_) ghostty_selection_gesture_reset(gesture_, term_);
    inlineScanner_.reset();
    inlineImages_.clear();
    kittyCache_.clear();
    preceding_.clear();
    cursorLatch_.reset();
    ime_.reset();
    imeNotify("reset");
    hoverLink_ = LinkSpan();
    invalidateFrameCache();
    paintDirty_ = true; // hidden pane: showEvent repaints
    update();
}

qint64 TerminalWidget::estimatedMemoryBytes() const {
    qint64 bytes = 0;
    if (term_) {
        GhosttyTerminalMemoryUsage usage{};
        usage.size = sizeof(usage);
        if (ghostty_terminal_get(term_,
                                 GHOSTTY_TERMINAL_DATA_MEMORY_USAGE,
                                 &usage) == GHOSTTY_SUCCESS)
            bytes += qint64(usage.primary_resident_bytes +
                            usage.primary_image_bytes +
                            usage.alternate_resident_bytes +
                            usage.alternate_image_bytes);
    }
    bytes += frameCache_.sizeInBytes();
    for (const InlinePlacement &pl : inlineImages_)
        bytes += pl.image.sizeInBytes();
    for (const QImage &img : kittyCache_)
        bytes += img.sizeInBytes();
    return bytes;
}

qint64 TerminalWidget::scrollbackRows() const {
    if (!term_) return 0;
    GhosttyTerminalScrollbar sb{};
    if (ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                             &sb) != GHOSTTY_SUCCESS)
        return 0;
    return qint64(sb.total);
}

QRect TerminalWidget::scrollbarThumbRect() const {
    if (!settings_.showScrollbar || !term_ || height() <= 0)
        return QRect();
    GhosttyTerminalScrollbar sb{};
    if (ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                             &sb) != GHOSTTY_SUCCESS ||
        sb.total <= sb.len || sb.total == 0)
        return QRect();
    const int trackH = height();
    int thumbH = qMax(24, int(trackH * double(sb.len) / double(sb.total)));
    thumbH = qMin(thumbH, trackH);
    int thumbY = int((trackH - thumbH) * double(sb.offset) /
                     double(sb.total - sb.len));
    return QRect(width() - 8, thumbY, 8, thumbH);
}

void TerminalWidget::scrollbarScrollTo(int y, int grabOffset) {
    GhosttyTerminalScrollbar sb{};
    if (!term_ || ghostty_terminal_get(
            term_, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &sb) !=
            GHOSTTY_SUCCESS || sb.total <= sb.len)
        return;
    QRect thumb = scrollbarThumbRect();
    int track = qMax(1, height() - thumb.height());
    int grab = grabOffset < 0 ? thumb.height() / 2
                              : qBound(0, grabOffset, thumb.height());
    size_t row = scrollbar_logic::rowForPointer(
        y, grab, track, sb.total, sb.len);
    if (row == sb.offset) return;
    GhosttyTerminalScrollViewport v{};
    v.tag = GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW;
    v.value.row = row;
    ghostty_terminal_scroll_viewport(term_, v);
    invalidateFrameCache();
    update();
}

bool TerminalWidget::restoreGhosttySnapshot(const QByteArray &data) {
    // Reject oversized snapshots before the decoder allocates
    // from their headers (memory guard).
    if (!memory_guard::snapshotSizeOk(data.size())) return false;
    GhosttySnapshotDecoder decoder = nullptr;
    if (ghostty_snapshot_decoder_new_buf(
            nullptr, &decoder,
            reinterpret_cast<const uint8_t *>(data.constData()),
            size_t(data.size())) != GHOSTTY_SUCCESS)
        return false;
    GhosttyTerminal restored = nullptr;
    GhosttyResult result =
        ghostty_snapshot_decoder_decode(decoder, &restored);
    ghostty_snapshot_decoder_free(decoder);
    if (result != GHOSTTY_SUCCESS || !restored) return false;
    // Swap handles: search/gesture are bound to the old terminal.
    if (search_) {
        ghostty_search_free(search_);
        search_ = nullptr;
    }
    if (gesture_) ghostty_selection_gesture_reset(gesture_, restored);
    if (term_) ghostty_terminal_free(term_);
    term_ = restored;
    // Re-apply our callbacks/theme/limits on the restored handle
    // (snapshot carries screen state, not host configuration).
    void *self = this;
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_USERDATA, self);
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                         reinterpret_cast<const void *>(&onWritePty));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_BELL,
                         reinterpret_cast<const void *>(&onBell));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                         reinterpret_cast<const void *>(&onColorScheme));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SIZE,
                         reinterpret_cast<const void *>(&onSize));
    ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                         reinterpret_cast<const void *>(&onClipboardWrite));
    applyTerminalOptions();
    applyTheme();
    ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                            uint32_t(cellW_), uint32_t(cellH_));
    inlineScanner_.reset();
    inlineImages_.clear();
    kittyCache_.clear();
    preceding_.clear();
    cursorLatch_.reset();
    ime_.reset();
    imeNotify("reset");
    hoverLink_ = LinkSpan();
    // Local sessions attach via GhosttyBinary restore, often
    // while the tab is still hidden: update() alone is dropped
    // and the pane stayed blank on switch (remote vt-feed path
    // set paintDirty_ via scheduleFeedUpdate, local did not).
    invalidateFrameCache();
    paintDirty_ = true;
    scrollToBottom();
    update();
    return true;
}

void TerminalWidget::setGridSize(int cols, int rows) {
    // An authoritative external size (snapshot) supersedes any
    // coalesced drag resize.
    resizePending_ = false;
    if (resizeTimer_) resizeTimer_->stop();
    cols = qBound(20, cols, 512);
    rows = qBound(8, rows, 256);
    if (cols == cols_ && rows == rows_) return;
    cols_ = cols;
    rows_ = rows;
    ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                            uint32_t(cellW_), uint32_t(cellH_));
    invalidateFrameCache(); // resize: full paint
    update();
}

int TerminalWidget::desiredCols() const {
    return qMax(20, int((width() - 2 * padX()) / cellWf_));
}
int TerminalWidget::desiredRows() const {
    return qMax(8, height() / cellH_);
}

void TerminalWidget::applyGridFromWidget() {
    resizePending_ = false;
    if (resizeTimer_) resizeTimer_->stop();
    // Recompute from the widget's size NOW: the trailing
    // application must land on the exact final grid, not the
    // size captured when the drag started.
    const int cols = qMax(20, int((width() - 2 * padX()) / cellWf_));
    const int rows = qMax(8, height() / cellH_);
    if (cols != cols_ || rows != rows_) {
        setGridSize(cols, rows);
        emit gridSizeChanged(cols_, rows_);
    }
}

void TerminalWidget::syncGridToWidget(bool immediate) {
    const int cols = qMax(20, int((width() - 2 * padX()) / cellWf_));
    const int rows = qMax(8, height() / cellH_);
    if (cols == cols_ && rows == rows_) {
        // Dragged back to the applied grid: nothing pending.
        resizePending_ = false;
        if (resizeTimer_) resizeTimer_->stop();
    } else if (immediate || !isVisible()) {
        applyGridFromWidget();
    } else {
        const qint64 now = QDateTime::currentMSecsSinceEpoch();
        if (!resizePending_) {
            resizePending_ = true;
            resizePendingSinceMs_ = now;
        }
        if (now - resizePendingSinceMs_ >= kResizeCoalesceMs) {
            // Long drag: apply at most ~6x/s so the terminal
            // tracks the window instead of freezing until release.
            applyGridFromWidget();
            resizePending_ = true;
            resizePendingSinceMs_ = now;
            resizeTimer_->start(kResizeTrailingMs);
        } else {
            resizeTimer_->start(kResizeTrailingMs);
        }
    }
    if (findBar_ && findOpen_) {
        findBar_->adjustSize();
        findBar_->move(qMax(0, width() - findBar_->width() - 12), 8);
        findBar_->raise();
    }
}

void TerminalWidget::resizeEvent(QResizeEvent *) {
    syncGridToWidget();
    // Anchor is a cell; only the derived rect changes.
    if (!ime_.composing() && !ime_.suspended())
        imeNotify("resize");
}

void TerminalWidget::setTerminalFont(const QFont &font) {
    font_ = font;
    font_.setStyleHint(QFont::Monospace);
    font_.setFixedPitch(true);
    // No hinting (see ctor): hinted glyph x-snapping depends on
    // the run origin fraction, so cursor-driven re-segmentation
    // made letters jitter, worst around CJK/Latin boundaries.
    font_.setHintingPreference(QFont::PreferNoHinting);
    glyphcache::shared().noteFont(font_);
    updateCellSize();
    // Cell pixel size changed even if the grid did not.
    ghostty_terminal_resize(term_, uint16_t(cols_), uint16_t(rows_),
                            uint32_t(cellW_), uint32_t(cellH_));
    syncGridToWidget(true);
    QGuiApplication::inputMethod()->update(Qt::ImCursorRectangle);
    invalidateFrameCache(); // font/cell size change: full paint
    update();
}

void TerminalWidget::feed(const QByteArray &data, bool countPerf) {
    if (data.isEmpty()) return;
    const bool perf = countPerf && perf_log::enabled();
    QElapsedTimer perfTimer;
    if (perf) {
        perfTimer.start();
        ++perf_.feedCalls;
        perf_.feedBytes += data.size();
    }
    // OSC 1337;File=...;inline=1 is intercepted (the library has no
    // iTerm2 image support); every other byte, Kitty graphics APC
    // included, goes to libghostty-vt in original order.
    for (const inlineimage::Segment &seg : inlineScanner_.feed(data)) {
        if (seg.isImage) {
            placeInlineImage(seg.image);
        } else if (!seg.bytes.isEmpty()) {
            ghostty_terminal_vt_write(
                term_,
                reinterpret_cast<const uint8_t *>(seg.bytes.constData()),
                size_t(seg.bytes.size()));
        }
    }
    // Search refresh + repaint only for visible panes; a hidden
    // pane (background tab) just advances VT state (measured:
    // 0 paints, ~7 us/chunk) and refreshes on show.
    if (findOpen_ && isVisible()) refreshSearchMatches();
    if (perf) ++perf_.updateRequests;
    scheduleFeedUpdate();
    if (perf) perf_.feedNs += perfTimer.nsecsElapsed();
    if (hasFocus() && !ime_.composing() && !ime_.suspended()) {
        // Refresh before notifying IME: paint is coalesced, so
        // querying now would otherwise return the pre-feed cursor
        // (remote TUI redraws hide/move it between chunks).
        // While composing, output must not move the candidate
        // window: no refresh, no IME notification; the anchor
        // stays frozen (inputMethodQuery) until commit/cancel.
        if (refreshCursorPosition())
            QGuiApplication::inputMethod()->update(
                Qt::ImCursorRectangle);
    }
}

// Render-state update that also accumulates dirty rows for the
// next paint. Every ghostty_render_state_update call must go
// through here: updating consumes the terminal's dirty state,
// so a refreshCursorPosition() between feed and paint would
// otherwise hide which rows changed.
void TerminalWidget::updateRenderState() {
    if (!render_ || !term_) return;
    ghostty_render_state_update(render_, term_);
    GhosttyRenderStateDirty dirty = GHOSTTY_RENDER_STATE_DIRTY_FALSE;
    if (ghostty_render_state_get(render_,
                                 GHOSTTY_RENDER_STATE_DATA_DIRTY,
                                 &dirty) != GHOSTTY_SUCCESS) {
        pendingFullDirty_ = true; // unknown: redraw everything
        return;
    }
    if (dirty == GHOSTTY_RENDER_STATE_DIRTY_FULL) {
        pendingFullDirty_ = true;
        ghostty_render_state_clean(render_);
        return;
    }
    if (dirty != GHOSTTY_RENDER_STATE_DIRTY_PARTIAL) return;
    if (pendingDirtyRows_.size() != rows_)
        pendingDirtyRows_ = QVector<bool>(rows_, false);
    ghostty_render_state_get(render_,
                             GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                             &rowIter_);
    uint16_t iterY = 0;
    while (ghostty_render_state_row_iterator_next_dirty(rowIter_,
                                                        &iterY)) {
        int32_t viewportY = int32_t(iterY);
        ghostty_render_state_row_get(
            rowIter_, GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y,
            &viewportY);
        if (viewportY >= 0 && viewportY < rows_)
            pendingDirtyRows_[viewportY] = true;
    }
    // Captured into pendingDirtyRows_: mark consumed, or the
    // next update re-reports the same dirty state (FULL sticks
    // across paints and partial rendering never engages).
    ghostty_render_state_clean(render_);
}

bool TerminalWidget::noteCursor(bool visible, bool inViewport,
                                int x, int y) {
    cursorInViewport_ = inViewport;
    if (!inViewport) return false; // hidden/scrolled: keep cell
    // Wrap-pending cursor can sit one column past the last
    // cell; clamp so the IME anchor never leaves the widget.
    cursorCol_ = qBound(0, x, qMax(0, cols_ - 1));
    cursorRow_ = qBound(0, y, qMax(0, rows_ - 1));
    // While a fake cursor is latched, a VISIBLE hardware
    // cursor is a mid-redraw excursion (or the first frames
    // back at a prompt): never an IME anchor sample.
    // A hidden parked sample is NOT trusted (2026-12-28
    // recurrence): mid-frame, between feed chunks of a fast
    // streaming redraw, the hidden cursor sits wherever the
    // last write ended, not at the input box. Only paint's
    // detected app-drawn cursor cell is trusted
    // (noteDetectedFakeCursor); hidden samples here are
    // unconfirmable far candidates, visible ones may
    // time-confirm (shell prompt moves).
    if (cursorLatch_.latched && visible) return false;
    const bool moved = ime_.cursorSample(
        cursorCol_, cursorRow_, true, x >= cols_,
        animClock_.elapsed(), /*trusted=*/false,
        /*confirmable=*/visible);
    // Pending/rejected fire on every streaming sample;
    // throttle them so ime.log keeps the useful transitions
    // instead of rotating them away (boss log 2026-12-29:
    // 1500+ anchor lines in minutes).
    const bool noisySample =
        ime_.lastSampleEvent == imestate::SampleEvent::Pending ||
        ime_.lastSampleEvent == imestate::SampleEvent::Rejected;
    if (ime_.lastSampleEvent != imestate::SampleEvent::None &&
        (!noisySample ||
         animClock_.elapsed() - lastImeAnchorLogMs_ >= 1000)) {
        if (noisySample) lastImeAnchorLogMs_ = animClock_.elapsed();
        ime_log::write(QStringLiteral(
                           "term anchor-%1 sample=(%2,%3) "
                           "anchor=(%4,%5) pending=(%6,%7) "
                           "visible=%8 latched=%9 state=%10")
                           .arg(ime_.lastSampleEvent ==
                                        imestate::SampleEvent::Pending
                                    ? QStringLiteral("pending")
                                : ime_.lastSampleEvent ==
                                        imestate::SampleEvent::Confirmed
                                    ? QStringLiteral("confirmed")
                                    : QStringLiteral("rejected"))
                           .arg(cursorCol_).arg(cursorRow_)
                           .arg(ime_.anchorCol).arg(ime_.anchorRow)
                           .arg(ime_.pendingCol).arg(ime_.pendingRow)
                           .arg(visible).arg(cursorLatch_.latched)
                           .arg(QLatin1String(
                               imestate::stateName(ime_.state))));
    }
    if (ime_.pendingValid && cursorRecheckTimer_ &&
        !cursorRecheckTimer_->isActive())
        cursorRecheckTimer_->start(int(imestate::kConfirmMs) + 10);
    return moved;
}

// Paint detected the app-drawn (inverse) cursor at this cell:
// the app explicitly drew its input cursor there, so this is
// the one trusted far sample (input box moved through scroll).
// Called only on fresh detection, never on a held latch.
void TerminalWidget::noteDetectedFakeCursor(int x, int y) {
    const int col = qBound(0, x, qMax(0, cols_ - 1));
    const int row = qBound(0, y, qMax(0, rows_ - 1));
    ime_.cursorSample(col, row, true, false, animClock_.elapsed(),
                      /*trusted=*/true, /*confirmable=*/false);
    if (ime_.lastSampleEvent ==
        imestate::SampleEvent::TrustedFar) {
        ime_log::write(QStringLiteral(
                           "term anchor-trusted-far sample=(%1,%2) "
                           "anchor=(%3,%4) state=%5")
                           .arg(col).arg(row)
                           .arg(ime_.anchorCol).arg(ime_.anchorRow)
                           .arg(QLatin1String(
                               imestate::stateName(ime_.state))));
    }
    // No IME notify here: this runs inside paintEvent, and
    // notifying (even deferred) disturbed paint scheduling
    // (cursor-blink pixel test). Not needed for correctness:
    // composition start imeNotify() re-queries the anchor
    // before the candidate window opens.
}

bool TerminalWidget::refreshCursorPosition() {
    if (!render_ || !term_) return false;
    updateRenderState();
    GhosttyRenderStateCursor cursor{};
    cursor.size = sizeof(cursor);
    if (ghostty_render_state_get(render_, GHOSTTY_RENDER_STATE_DATA_CURSOR,
                                 &cursor) != GHOSTTY_SUCCESS)
        return false;
    return noteCursor(cursor.visible, cursor.viewport_has_value,
                      int(cursor.viewport_x), int(cursor.viewport_y));
}

void TerminalWidget::scheduleFeedUpdate() {
    if (!isVisible()) {
        paintDirty_ = true;
        return;
    }
    qint64 sincePaint = animClock_.elapsed() - lastPaintMs_;
    if (sincePaint >= 16) {
        update(); // Qt coalesces repeats within one event turn
    } else if (!feedUpdateTimer_->isActive()) {
        feedUpdateTimer_->start(int(16 - sincePaint));
    }
}

void TerminalWidget::showEvent(QShowEvent *event) {
    QWidget::showEvent(event);
    syncGridToWidget(true); // exact grid before attach/paint
    if (findOpen_) refreshSearchMatches();
    // Always repaint on show: a snapshot restored / output fed
    // while hidden must be visible immediately on tab switch.
    // The frame cache was dropped on hide, so this is a full
    // paint (same cost as pre-v0.18.0 tab switches).
    paintDirty_ = false;
    invalidateFrameCache();
    // Tab switch: re-sample + re-query so the next composition
    // anchors in THIS pane, not the previously shown one.
    refreshCursorPosition();
    ime_.confirmPending(/*force=*/true); // snapshot state
    if (!ime_.suspended()) imeNotify("show");
    update();
}

void TerminalWidget::hideEvent(QHideEvent *event) {
    QWidget::hideEvent(event);
    // Lazy panes hold no framebuffer (v0.17.0 memory budget):
    // drop the cache; showEvent repaints in full.
    frameCache_ = QImage();
    frameCacheValid_ = false;
    paintDirty_ = true;
}

bool TerminalWidget::viewportPinned() const {
    bool pinned = true;
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE,
                         &pinned);
    return pinned;
}

bool TerminalWidget::mouseTracking() const {
    bool on = false;
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING, &on);
    return on;
}

bool TerminalWidget::altScreen() const {
    GhosttyTerminalScreen screen = GHOSTTY_TERMINAL_SCREEN_PRIMARY;
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen);
    return screen == GHOSTTY_TERMINAL_SCREEN_ALTERNATE;
}

bool TerminalWidget::modeEnabled(int mode) const {
    GhosttyTerminalModeConfig cfg{ghostty_mode_new(uint16_t(mode), false),
                                  false};
    return ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_MODE, &cfg) ==
               GHOSTTY_SUCCESS &&
           cfg.value;
}

void TerminalWidget::scrollToBottom() {
    // Called on every keypress: only a real scroll (viewport
    // was scrolled up) invalidates the frame cache, otherwise
    // typing would force a full paint per key.
    if (!viewportPinned()) invalidateFrameCache();
    GhosttyTerminalScrollViewport v{};
    v.tag = GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM;
    ghostty_terminal_scroll_viewport(term_, v);
    refreshCursorPosition();
    // Visible-cursor pending only: this runs on every
    // keypress/commit, and a hidden mid-frame parked pending
    // must not be confirmed for the next composition.
    ime_.confirmPending();
}


// --- Inline images ---------------------------------------------------
// Kitty graphics: libghostty-vt parses the APC sequences, stores the
// images (PNG decoded via decodePng above, zlib inflated by the
// library), tracks placements through scrolling/resizing/deletes,
// and reports what to draw through the render state's image iterator
// (position, pixel size, source rect, layer, z-order). We only turn
// stored pixels into QImages (cached by image generation) and blit.
//
// iTerm2 (OSC 1337;File=): no library support, so feed() intercepts
// it and placeInlineImage() anchors the decoded image to an absolute
// scrollback row; collectImages() maps that back to viewport rows
// through the scrollbar state. Known limits vs Kitty: clearing the
// screen (ED) or a resize reflow does not move/remove these images,
// and anchors can drift once the 10000-line scrollback starts
// trimming. Reset clears them.
void TerminalWidget::placeInlineImage(const inlineimage::Parsed &parsed) {
    QByteArray raw = QByteArray::fromBase64(parsed.base64);
    QImage image;
    if (!image.loadFromData(raw) || image.isNull()) {
        // Static Qt without image-format plugins imported cannot
        // sniff every format; PNG/JPEG magic + explicit format
        // covers the common inline-image payloads regardless.
        if (raw.startsWith(QByteArrayLiteral("\x89PNG")))
            image.loadFromData(raw, "PNG");
        else if (raw.startsWith(QByteArrayLiteral("\xff\xd8")))
            image.loadFromData(raw, "JPEG");
        else if (raw.startsWith(QByteArrayLiteral("GIF8")))
            image.loadFromData(raw, "GIF");
    }
    if (image.isNull()) {
        // Undecodable payload: leave a visible placeholder line so
        // the layout still shows something arrived.
        QString name = QString::fromUtf8(
            QByteArray::fromBase64(parsed.arg(QStringLiteral("name")).toLatin1()));
        QString text = QStringLiteral("[inline image%1]\r\n")
                           .arg(name.isEmpty()
                                    ? QString()
                                    : QStringLiteral(": ") + name);
        QByteArray utf8 = text.toUtf8();
        ghostty_terminal_vt_write(
            term_, reinterpret_cast<const uint8_t *>(utf8.constData()),
            size_t(utf8.size()));
        return;
    }
    QSize disp = inlineimage::displaySize(parsed, image.size(), cellW_,
                                          cellH_, cols_, rows_);
    uint16_t cursorX = 0, cursorY = 0;
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_CURSOR_X, &cursorX);
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_CURSOR_Y, &cursorY);
    GhosttyTerminalScrollbar sb{};
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &sb);

    InlinePlacement placement;
    placement.image = image;
    // Active-area top in absolute rows is total - rows_; the cursor
    // row within it gives the anchor. Scrolling later only changes
    // the scrollbar offset, not the anchor.
    placement.anchorRow = qint64(sb.total) - rows_ + cursorY;
    if (placement.anchorRow < 0) placement.anchorRow = cursorY;
    placement.col = cursorX;
    // Keep the image inside the grid horizontally when possible.
    int maxCol = qMax(0, int((xPx(cols_) - disp.width()) / cellWf_));
    placement.col = qMin(placement.col, maxCol);
    placement.widthPx = disp.width();
    placement.heightPx = disp.height();
    placement.altScreen = altScreen();
    inlineImages_.append(placement);
    invalidateFrameCache(); // image layering: full paint
    // Bound memory: at most 32 images / ~64 MiB decoded, oldest out.
    qint64 bytes = 0;
    for (const InlinePlacement &pl : inlineImages_)
        bytes += pl.image.sizeInBytes();
    while (inlineImages_.size() > 32 || bytes > 64 * 1024 * 1024) {
        bytes -= inlineImages_.first().image.sizeInBytes();
        inlineImages_.removeFirst();
    }

    if (!parsed.doNotMoveCursor()) {
        // Reserve the rows the image covers and land the cursor
        // below it, like printed output.
        int rowsNeeded = (disp.height() + cellH_ - 1) / cellH_;
        QByteArray move;
        for (int i = 0; i < rowsNeeded; ++i) move += "\r\n";
        ghostty_terminal_vt_write(
            term_, reinterpret_cast<const uint8_t *>(move.constData()),
            size_t(move.size()));
    }
}

QVector<TerminalWidget::ImageDraw> TerminalWidget::collectImages() {
    QVector<ImageDraw> out;
    QVector<quint64> usedGenerations;

    // Kitty placements from the render state (already z-ordered
    // within each layer; layers are drawn around bg/text in paint).
    GhosttyKittyGraphics graphics = nullptr;
    bool haveGraphics =
        ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                             &graphics) == GHOSTTY_SUCCESS &&
        graphics != nullptr;
    if (haveGraphics && imageIter_ &&
        ghostty_render_state_get(render_,
                                 GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR,
                                 &imageIter_) == GHOSTTY_SUCCESS) {
        while (ghostty_render_state_image_iterator_next(imageIter_)) {
            GhosttyImageProtocol protocol = GHOSTTY_IMAGE_PROTOCOL_KITTY;
            uint32_t imageId = 0, offsetX = 0, offsetY = 0;
            uint32_t pixelW = 0, pixelH = 0;
            uint32_t srcX = 0, srcY = 0, srcW = 0, srcH = 0;
            int32_t col = 0, row = 0;
            uint64_t generation = 0;
            GhosttyImageLayer layer = GHOSTTY_IMAGE_LAYER_ABOVE_TEXT;
            auto get = [this](GhosttyRenderStateImageData kind, void *dst) {
                return ghostty_render_state_image_get(imageIter_, kind, dst) ==
                       GHOSTTY_SUCCESS;
            };
            if (!get(GHOSTTY_RENDER_STATE_IMAGE_DATA_PROTOCOL, &protocol) ||
                protocol != GHOSTTY_IMAGE_PROTOCOL_KITTY)
                continue; // future protocols: skip what we can't read
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID, &imageId);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION, &generation);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER, &layer);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL, &col);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW, &row);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X, &offsetX);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y, &offsetY);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH, &pixelW);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT, &pixelH);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X, &srcX);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y, &srcY);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH, &srcW);
            get(GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT, &srcH);
            if (pixelW == 0 || pixelH == 0) continue;

            QImage image = kittyCache_.value(generation);
            if (image.isNull()) {
                GhosttyKittyGraphicsImage handle =
                    ghostty_kitty_graphics_image(graphics, imageId);
                if (!handle) continue;
                uint32_t w = 0, h = 0;
                GhosttyKittyImageFormat format =
                    GHOSTTY_KITTY_IMAGE_FORMAT_RGBA;
                GhosttyString pixels{};
                if (ghostty_kitty_graphics_image_get(
                        handle, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH,
                        &w) != GHOSTTY_SUCCESS ||
                    ghostty_kitty_graphics_image_get(
                        handle, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT,
                        &h) != GHOSTTY_SUCCESS ||
                    ghostty_kitty_graphics_image_get(
                        handle, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT,
                        &format) != GHOSTTY_SUCCESS ||
                    ghostty_kitty_graphics_image_get(
                        handle, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS,
                        &pixels) != GHOSTTY_SUCCESS ||
                    w == 0 || h == 0 || !pixels.ptr)
                    continue; // pixels not fully received yet
                // Stored pixels are fully decoded (PNG -> RGBA, zlib
                // inflated by the library). Copy out: the pointer
                // dies at the next terminal mutation.
                switch (format) {
                case GHOSTTY_KITTY_IMAGE_FORMAT_RGBA:
                    image = QImage(pixels.ptr, int(w), int(h), int(w) * 4,
                                   QImage::Format_RGBA8888)
                                .copy();
                    break;
                case GHOSTTY_KITTY_IMAGE_FORMAT_RGB:
                    image = QImage(pixels.ptr, int(w), int(h), int(w) * 3,
                                   QImage::Format_RGB888)
                                .copy();
                    break;
                case GHOSTTY_KITTY_IMAGE_FORMAT_GRAY:
                    image = QImage(pixels.ptr, int(w), int(h), int(w),
                                   QImage::Format_Grayscale8)
                                .copy()
                                .convertToFormat(QImage::Format_RGBA8888);
                    break;
                case GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA: {
                    image = QImage(int(w), int(h), QImage::Format_RGBA8888);
                    for (uint32_t y = 0; y < h; ++y) {
                        const uint8_t *src = pixels.ptr + size_t(y) * w * 2;
                        uint8_t *dst = image.scanLine(int(y));
                        for (uint32_t x = 0; x < w; ++x) {
                            dst[x * 4 + 0] = src[x * 2];
                            dst[x * 4 + 1] = src[x * 2];
                            dst[x * 4 + 2] = src[x * 2];
                            dst[x * 4 + 3] = src[x * 2 + 1];
                        }
                    }
                    break;
                }
                default:
                    continue;
                }
                if (image.isNull()) continue;
                kittyCache_.insert(generation, image);
            }
            usedGenerations.append(generation);
            ImageDraw draw;
            draw.image = image;
            draw.dest = QRect(xPx(int(col)) + int(offsetX),
                              row * cellH_ + int(offsetY), int(pixelW),
                              int(pixelH));
            draw.source =
                QRect(int(srcX), int(srcY), int(srcW), int(srcH));
            draw.layer = int(layer);
            out.append(draw);
        }
    }
    // Prune cached pixels no placement used this paint (deleted or
    // replaced images, animation frames already shown).
    for (auto it = kittyCache_.begin(); it != kittyCache_.end();) {
        if (usedGenerations.contains(it.key()))
            ++it;
        else
            it = kittyCache_.erase(it);
    }

    // iTerm2 placements: map absolute anchor rows to the viewport.
    bool alt = altScreen();
    if (!alt) {
        // Leaving the alt screen discards its inline images.
        inlineImages_.erase(
            std::remove_if(inlineImages_.begin(), inlineImages_.end(),
                           [](const InlinePlacement &pl) {
                               return pl.altScreen;
                           }),
            inlineImages_.end());
    }
    GhosttyTerminalScrollbar sb{};
    ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &sb);
    for (const InlinePlacement &pl : inlineImages_) {
        if (pl.altScreen != alt) continue;
        qint64 viewportRow = pl.anchorRow - qint64(sb.offset);
        int rowsTall = (pl.heightPx + cellH_ - 1) / cellH_;
        if (viewportRow + rowsTall <= 0 || viewportRow >= rows_) continue;
        ImageDraw draw;
        draw.image = pl.image;
        draw.dest = QRect(xPx(pl.col), int(viewportRow) * cellH_,
                          pl.widthPx, pl.heightPx);
        draw.layer = 2; // above text, like kitty z >= 0
        out.append(draw);
    }
    return out;
}

// --- Rendering -------------------------------------------------------
// One render-state snapshot per paint: rows/cells with resolved
// fg/bg colors and styles. Selection comes from the row selection
// range; search highlights and the hover link are overlaid after.

// Procedural box/block drawing filling the whole cell so borders
// join continuously (font glyphs leave per-cell gaps, v0.16.4).
static void drawBoxOrBlock(QPainter &painter, const QRect &r,
                           uint32_t cp, const QColor &color, bool bold) {
    const int w = r.width(), h = r.height();
    if (w <= 0 || h <= 0) return;
    if (cp == '-') {
        // Sarasa/Iosevka hyphen ink spans the full cell advance,
        // so next to a CJK horizontal stroke at the same height
        // it merges into that glyph (boss screenshot 2026-12-24:
        // 样- read as one long stroke) and "--" loses its count.
        // Draw it inset like box drawing: centred segment with
        // clear space on both sides.
        double t = qMax(1.0, h / 11.0);
        if (bold) t += 0.7;
        painter.fillRect(QRectF(r.x() + w * 0.18, r.y() + h * 0.54 - t / 2,
                                w * 0.64, t), color);
        return;
    }
    auto fill = [&](double fx, double fy, double fw, double fh,
                    int alpha = 255) {
        QColor c = color;
        c.setAlpha(alpha);
        painter.fillRect(QRectF(r.x() + fx * w, r.y() + fy * h,
                                fw * w, fh * h), c);
    };
    if (cp >= 0x2580) { // block elements / shades / quadrants
        switch (cp) {
        case 0x2580: fill(0, 0, 1, .5); return;
        case 0x2581: fill(0, 7.0/8, 1, 1.0/8); return;
        case 0x2582: fill(0, .75, 1, .25); return;
        case 0x2583: fill(0, 5.0/8, 1, 3.0/8); return;
        case 0x2584: fill(0, .5, 1, .5); return;
        case 0x2585: fill(0, 3.0/8, 1, 5.0/8); return;
        case 0x2586: fill(0, .25, 1, .75); return;
        case 0x2587: fill(0, 1.0/8, 1, 7.0/8); return;
        case 0x2588: fill(0, 0, 1, 1); return;
        case 0x2589: fill(0, 0, 7.0/8, 1); return;
        case 0x258A: fill(0, 0, .75, 1); return;
        case 0x258B: fill(0, 0, 5.0/8, 1); return;
        case 0x258C: fill(0, 0, .5, 1); return;
        case 0x258D: fill(0, 0, 3.0/8, 1); return;
        case 0x258E: fill(0, 0, .25, 1); return;
        case 0x258F: fill(0, 0, 1.0/8, 1); return;
        case 0x2590: fill(.5, 0, .5, 1); return;
        case 0x2591: fill(0, 0, 1, 1, 64); return;
        case 0x2592: fill(0, 0, 1, 1, 128); return;
        case 0x2593: fill(0, 0, 1, 1, 191); return;
        case 0x2594: fill(0, 0, 1, 1.0/8); return;
        case 0x2595: fill(7.0/8, 0, 1.0/8, 1); return;
        default: { // quadrants 2596..259F: bits UL,UR,LL,LR
            static const uint8_t kQuad[10] = {
                0x4, 0x8, 0x1, 0xD, 0x9, 0x7, 0xB, 0x2, 0x6, 0xE};
            uint8_t q = kQuad[cp - 0x2596];
            if (q & 1) fill(0, 0, .5, .5);
            if (q & 2) fill(.5, 0, .5, .5);
            if (q & 4) fill(0, .5, .5, .5);
            if (q & 8) fill(.5, .5, .5, .5);
            return;
        }
        }
    }
    const boxdraw::Arms a = boxdraw::kArms[cp - 0x2500];
    const double cx = w / 2.0, cy = h / 2.0;
    double t = qMax(1.0, h / 11.0);          // light thickness
    if (bold) t += 0.7;
    auto thick = [&](uint8_t weight) {
        return weight == 2 ? t * 2.1 : t;
    };
    if (a.diag) {
        QPen pen(color, t);
        painter.setPen(pen);
        if (a.diag == 1 || a.diag == 3)
            painter.drawLine(QPointF(r.x(), r.y() + h),
                             QPointF(r.x() + w, r.y()));
        if (a.diag == 2 || a.diag == 3)
            painter.drawLine(QPointF(r.x(), r.y()),
                             QPointF(r.x() + w, r.y() + h));
        return;
    }
    // One arm from cell edge to center (inclusive), per weight.
    // Double arms draw two offset lines; the offset axis is
    // perpendicular, and each line stops at the center offset so
    // corners/junctions read as double rules.
    auto arm = [&](int dir, uint8_t weight) {
        if (!weight) return;
        double th = thick(weight);
        double gap = t * 1.6; // double-line separation
        // segments as (x,y,w,h) in cell pixels
        struct Seg { double x, y, w, h; };
        QVector<Seg> segs;
        if (weight == 3) {
            if (dir == 2) { // left
                segs = {{0, cy - gap - t / 2, cx + gap + t / 2, t},
                        {0, cy + gap - t / 2, cx - gap + t / 2, t}};
            } else if (dir == 3) { // right
                segs = {{cx - gap - t / 2, cy - gap - t / 2,
                         w - cx + gap + t / 2, t},
                        {cx + gap - t / 2, cy + gap - t / 2,
                         w - cx - gap + t / 2, t}};
            } else if (dir == 0) { // up
                segs = {{cx - gap - t / 2, 0, t, cy + gap + t / 2},
                        {cx + gap - t / 2, 0, t, cy - gap + t / 2}};
            } else { // down
                segs = {{cx - gap - t / 2, cy - gap - t / 2, t,
                         h - cy + gap + t / 2},
                        {cx + gap - t / 2, cy + gap - t / 2, t,
                         h - cy - gap + t / 2}};
            }
        } else if (dir == 2) {
            segs = {{0, cy - th / 2, cx + th / 2, th}};
        } else if (dir == 3) {
            segs = {{cx - th / 2, cy - th / 2, w - cx + th / 2, th}};
        } else if (dir == 0) {
            segs = {{cx - th / 2, 0, th, cy + th / 2}};
        } else {
            segs = {{cx - th / 2, cy - th / 2, th, h - cy + th / 2}};
        }
        for (const Seg &sg : segs) {
            if (a.dash && (dir == 2 || dir == 3) &&
                (a.left && a.right)) {
                // horizontal dashed rule: dash across full cell
                if (dir == 3) continue; // drawn once from left arm
                double segW = double(w) / a.dash;
                for (int i = 0; i < a.dash; ++i)
                    painter.fillRect(QRectF(r.x() + i * segW, r.y() + sg.y,
                                            segW * 0.62, sg.h), color);
            } else if (a.dash && (dir == 0 || dir == 1) &&
                       (a.up && a.down)) {
                if (dir == 1) continue;
                double segH = double(h) / a.dash;
                for (int i = 0; i < a.dash; ++i)
                    painter.fillRect(QRectF(r.x() + sg.x, r.y() + i * segH,
                                            sg.w, segH * 0.62), color);
            } else {
                painter.fillRect(QRectF(r.x() + sg.x, r.y() + sg.y,
                                        sg.w, sg.h), color);
            }
        }
    };
    arm(0, a.up); arm(1, a.down); arm(2, a.left); arm(3, a.right);
}

void TerminalWidget::paintEvent(QPaintEvent *) {
    const bool perf = perf_log::enabled();
    QElapsedTimer perfTimer;
    if (perf) {
        perfTimer.start();
        ++perf_.paintCalls;
    }
    lastPaintMs_ = animClock_.elapsed();
    paintDirty_ = false;
    struct PaintTimerGuard {
        TerminalWidget *self;
        QElapsedTimer *timer;
        bool perf;
        ~PaintTimerGuard() {
            if (perf) self->perf_.paintNs += timer->nsecsElapsed();
        }
    } paintGuard{this, &perfTimer, perf};
    // Advance Kitty graphics animations to now and schedule the
    // next frame; ticking mutates image storage, so it runs before
    // the render-state snapshot. No playing animation = no timer.
    {
        GhosttyKittyGraphics graphics = nullptr;
        if (ghostty_terminal_get(term_,
                                 GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                                 &graphics) == GHOSTTY_SUCCESS &&
            graphics) {
            uint64_t nowMs = uint64_t(animClock_.elapsed());
            uint64_t nextMs = 0;
            if (ghostty_kitty_graphics_animation_tick(graphics, nowMs,
                                                      &nextMs) ==
                GHOSTTY_SUCCESS) {
                int delay = int(qMax<uint64_t>(1, nextMs - nowMs));
                if (!animTimer_->isActive() ||
                    animTimer_->remainingTime() > delay)
                    animTimer_->start(delay);
            }
        }
    }
    updateRenderState();

    GhosttyRenderStateColors colors{};
    colors.size = sizeof(colors);
    Palette pal = palette_.valid ? palette_ : defaultPalette();
    QColor bg = toQColor(pal.background), fg = toQColor(pal.foreground);
    QColor selection = toQColor(pal.selection);
    // Effective palette owns default bg/fg: render-state colors
    // carry the host snapshot's dynamic OSC 10/11 values, which
    // made a remote shell keep the host background despite the
    // qt theme (applyTheme only sets library defaults, dynamic
    // colors win in the library). Cell-level colors and OSC 12
    // cursor still come from the program.
    ghostty_render_state_get(render_, GHOSTTY_RENDER_STATE_DATA_COLORS,
                             &colors);
    // Colors hash: an OSC palette/bg change must repaint every
    // row even if the library only marked some rows dirty.
    quint64 colorsHash = 1469598103934665603ull;
    auto mixColor = [&colorsHash](const GhosttyColorRgb &c) {
        for (uint8_t v : {c.r, c.g, c.b}) {
            colorsHash ^= v;
            colorsHash *= 1099511628211ull;
        }
    };
    mixColor(colors.background);
    mixColor(colors.foreground);
    if (colors.cursor_has_value) mixColor(colors.cursor);
    for (const GhosttyColorRgb &c : colors.palette) mixColor(c);
    mixColor(toGhostty(pal.selection));
    // Glyph cache generation: DPR or theme (OSC palette) change
    // drops shaped runs before this paint re-admits them.
    glyphcache::shared().noteDpr(devicePixelRatioF());
    if (lastColorsValid_ && colorsHash != lastColorsHash_)
        glyphcache::shared().invalidateTheme();

    GhosttyRenderStateCursor cursor{};
    cursor.size = sizeof(cursor);
    ghostty_render_state_get(render_, GHOSTTY_RENDER_STATE_DATA_CURSOR,
                             &cursor);
    if (noteCursor(cursor.visible, cursor.viewport_has_value,
                   int(cursor.viewport_x), int(cursor.viewport_y)) &&
        hasFocus() && !ime_.composing() && !ime_.suspended())
        QGuiApplication::inputMethod()->update(
            Qt::ImCursorRectangle);

    // Dirty-row decision (see terminal.h): full redraw on any
    // invalidation, with images present (their layers span
    // rows), on image-set transitions, or on color changes.
    // Otherwise redraw dirty rows +-1 (glyph overflow into the
    // neighbouring row) into the frame cache and blit.
    QVector<ImageDraw> images = collectImages();
    const qreal dpr = devicePixelRatioF();
    const QSize cacheSize(
        qMax(1, int(std::ceil(width() * dpr))),
        qMax(1, int(std::ceil(height() * dpr))));
    bool fullPaint = forceFullPaint_ || pendingFullDirty_ ||
                     !frameCacheValid_ ||
                     frameCache_.size() != cacheSize ||
                     !qFuzzyCompare(frameCache_.devicePixelRatio(), dpr) ||
                     !images.isEmpty() || lastPaintHadImages_ ||
                     !lastColorsValid_ || colorsHash != lastColorsHash_;
    // Band = dirty +-1 (bg-filled and redrawn); collect =
    // dirty +-2. Glyph/underline ink can overflow one row up
    // or down (Windows metrics put the underline on the next
    // row's first pixel): the band's bg fill erases overflow
    // from the rows just outside the band, so those rows are
    // collected too and their ink is redrawn clipped to the
    // band, and band ink may overflow one row out. Without
    // this, partial != full by single pixels at band edges.
    QVector<bool> rowsToPaint(rows_, fullPaint);
    QVector<bool> rowsToCollect(rows_, fullPaint);
    if (!fullPaint && pendingDirtyRows_.size() == rows_) {
        for (int y = 0; y < rows_; ++y) {
            if (!pendingDirtyRows_[y]) continue;
            for (int dy = -2; dy <= 2; ++dy) {
                int ry = y + dy;
                if (ry < 0 || ry >= rows_) continue;
                rowsToCollect[ry] = true;
                if (dy >= -1 && dy <= 1) rowsToPaint[ry] = true;
            }
        }
    }
    // The cursor row (and the latched fake-cursor row) is
    // always collected AND painted while a fake cursor may be
    // present: detection must be fresh every paint, and the
    // cached inverse block must never survive a paint whose
    // overlay decision changed. (Previously a dirty band
    // could collect the row at dy=2 without painting it, so
    // detection and cache disagreed for a frame.)
    if (!fullPaint &&
        (cursorLatch_.latched ||
         (!cursor.visible && cursor.viewport_has_value))) {
        auto forceRow = [&](int ry) {
            if (ry < 0 || ry >= rows_) return;
            rowsToPaint[ry] = true;
            for (int dy = -1; dy <= 1; ++dy)
                if (ry + dy >= 0 && ry + dy < rows_)
                    rowsToCollect[ry + dy] = true;
        };
        if (cursor.viewport_has_value)
            forceRow(int(cursor.viewport_y));
        if (cursorLatch_.latched) forceRow(cursorLatch_.y);
    }
    auto bandRegion = [&](const QVector<bool> &rows) {
        QRegion region;
        for (int y = 0; y < rows_; ++y)
            if (rows[y])
                region += QRect(0, y * cellH_, xPx(cols_),
                                cellH_);
        return region;
    };
    int rowsPainted = 0;
    for (bool on : rowsToPaint) rowsPainted += on ? 1 : 0;
    if (frameCache_.size() != cacheSize ||
        !qFuzzyCompare(frameCache_.devicePixelRatio(), dpr)) {
        frameCache_ = QImage(cacheSize,
                             QImage::Format_ARGB32_Premultiplied);
        frameCache_.setDevicePixelRatio(dpr);
    }
    QPainter cachePainter(&frameCache_);
    if (fullPaint) {
        cachePainter.fillRect(rect(), bg);
    } else {
        for (int y = 0; y < rows_; ++y)
            if (rowsToPaint[y])
                cachePainter.fillRect(
                    QRect(0, y * cellH_, width(), cellH_), bg);
    }

    QFont boldFont = font_;
    boldFont.setBold(true);
    QFont italicFont = font_;
    italicFont.setItalic(true);
    QFont boldItalicFont = boldFont;
    boldItalicFont.setItalic(true);
    QFontMetrics fm(font_);
    int baseline = fm.ascent() + qMax(0, (cellH_ - fm.height()) / 2);

    // Batched draw lists (perf, batch B item 7: a full repaint was
    // ~7.6 ms at 120x40 with one drawText + QString per cell).
    // Contiguous same-style narrow cells merge into one text run;
    // backgrounds and underline/strike segments stay per-cell.
    struct BgFill { QRect rect; QColor bg; int row = 0; };
    struct TextRun {
        int x = 0, y = 0, endCol = 0; // endCol exclusive, for merging
        int fontKind = 0; // 0 normal, 1 bold, 2 italic, 3 both
        QColor fg;
        QString text;
        bool wide = false; // wide glyph: never merge narrow after it
        // Emoji/symbol grapheme (emoji_fit_logic.h): isolated run,
        // scaled to its allocated cells at draw time.
        bool fitSymbol = false;
    };
    struct LineSeg { QRect rect; QColor color; int kind = 0; int row = 0; }; // 1 ul, 2 ul2, 3 strike
    struct BoxDraw { QRect rect; uint32_t cp; QColor fg; bool bold; int row = 0; };
    QVector<BoxDraw> boxDraws;
    QVector<BgFill> bgFills;
    QVector<TextRun> runs;
    QVector<LineSeg> lines;
    runs.reserve(rows_ * 8);

    bool detectedKnown = false, detectedFake = false;
    int detectedCols = 1;
    // Neighbour tracking for isFakeCursorCell: a bg cell only
    // counts when isolated from same-bg neighbours.
    QColor prevDrawBg;
    int prevCellRow = -1, prevCellX = -2;
    bool cursorCellPending = false;
    QColor cursorCellBg;
    bool cursorCellInverse = false, cursorCellLeftSame = false;
    int cursorCellEndX = -1;
    ghostty_render_state_get(render_,
                             GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                             &rowIter_);
    QVector<uint32_t> graphemeBuf;
    while (ghostty_render_state_row_iterator_next(rowIter_)) {
        int32_t viewportY = 0;
        ghostty_render_state_row_get(
            rowIter_, GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y, &viewportY);
        if (viewportY < 0 || viewportY >= rows_) continue;
        if (!rowsToCollect[viewportY]) continue; // clean row: cache
        GhosttyRenderStateRowSelection rowSel{};
        rowSel.size = sizeof(rowSel);
        bool hasSel = ghostty_render_state_row_get(
                          rowIter_, GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                          &rowSel) == GHOSTTY_SUCCESS;
        ghostty_render_state_row_get(rowIter_,
                                     GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                                     &rowCells_);
        int x = 0;
        while (ghostty_render_state_row_cells_next(rowCells_)) {
            GhosttyCell rawCell = 0;
            GhosttyStyle style{};
            uint32_t graphemesLen = 0;
            ghostty_render_state_row_cells_get(
                rowCells_, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &rawCell);
            ghostty_render_state_row_cells_get(
                rowCells_, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &style);
            ghostty_render_state_row_cells_get(
                rowCells_, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN,
                &graphemesLen);
            GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
            ghostty_cell_get(rawCell, GHOSTTY_CELL_DATA_WIDE, &wide);
            int cellCols = wide == GHOSTTY_CELL_WIDE_WIDE ? 2 : 1;
            QRect cellRect = cellRectPx(x, viewportY, cellCols);

            GhosttyColorRgb cellBg{}, cellFg{};
            bool hasBg = ghostty_render_state_row_cells_get(
                             rowCells_,
                             GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
                             &cellBg) == GHOSTTY_SUCCESS;
            bool hasFg = ghostty_render_state_row_cells_get(
                             rowCells_,
                             GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
                             &cellFg) == GHOSTTY_SUCCESS;
            QColor drawBg = hasBg ? toQColor(cellBg) : bg;
            QColor drawFg = hasFg ? toQColor(cellFg) : fg;
            if (style.flags & GHOSTTY_STYLE_FLAG_INVERSE)
                std::swap(drawBg, drawFg);
            // Fake-cursor capture (see terminal.h): hidden
            // hardware cursor parked on an inverse / isolated
            // bg-coloured cell = the app's own cursor. A plain
            // cell under a hidden cursor (less/htop) is not
            // one, and neither is a full-width bg row's cell
            // (streaming message/status background).
            if (cursorCellPending &&
                viewportY == int(cursor.viewport_y) &&
                x == cursorCellEndX) {
                detectedFake = cursorstate::isFakeCursorCell(
                    cursorCellInverse, cursorCellBg != bg,
                    cursorCellLeftSame, drawBg == cursorCellBg);
                cursorCellPending = false;
            }
            if (!cursor.visible && cursor.viewport_has_value &&
                viewportY == int(cursor.viewport_y) &&
                x == int(cursor.viewport_x)) {
                detectedKnown = true;
                detectedCols = cellCols;
                cursorCellPending = true;
                cursorCellBg = drawBg;
                cursorCellInverse =
                    (style.flags & GHOSTTY_STYLE_FLAG_INVERSE) != 0;
                cursorCellLeftSame =
                    prevCellRow == viewportY && prevCellX == x - 1 &&
                    prevDrawBg == drawBg;
                cursorCellEndX = x + cellCols;
                // Provisional until the right neighbour is
                // seen; finalised above or after the row loop.
                detectedFake = cursorstate::isFakeCursorCell(
                    cursorCellInverse, cursorCellBg != bg,
                    cursorCellLeftSame, false);
            }
            prevDrawBg = drawBg;
            prevCellRow = viewportY;
            prevCellX = x;
            bool selected = hasSel && x >= rowSel.start_x && x <= rowSel.end_x;
            if (selected) drawBg = selection;
            if (drawBg != bg && rowsToPaint[viewportY])
                bgFills.append({cellRect, drawBg, viewportY});

            if (graphemesLen > 0 &&
                wide != GHOSTTY_CELL_WIDE_SPACER_TAIL &&
                wide != GHOSTTY_CELL_WIDE_SPACER_HEAD &&
                !(style.flags & GHOSTTY_STYLE_FLAG_INVISIBLE)) {
                if (graphemeBuf.size() < int(graphemesLen))
                    graphemeBuf.resize(int(graphemesLen));
                GhosttyCodepointBuffer buf{graphemeBuf.data(),
                                           size_t(graphemeBuf.size()), 0};
                if (ghostty_render_state_row_cells_get(
                        rowCells_,
                        GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,
                        &buf) == GHOSTTY_OUT_OF_SPACE) {
                    graphemeBuf.resize(int(buf.len));
                    buf = {graphemeBuf.data(), size_t(graphemeBuf.size()), 0};
                    ghostty_render_state_row_cells_get(
                        rowCells_,
                        GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,
                        &buf);
                }
                if (buf.len == 1 &&
                    (boxdraw::isBoxOrBlock(graphemeBuf[0]) ||
                     graphemeBuf[0] == '-')) {
                    QColor boxFg = drawFg;
                    if (style.flags & GHOSTTY_STYLE_FLAG_FAINT)
                        boxFg = faintBlend(boxFg, drawBg);
                    boxDraws.append({cellRect, graphemeBuf[0], boxFg,
                                     !suppressBold_ &&
                                         bool(style.flags &
                                              GHOSTTY_STYLE_FLAG_BOLD),
                                     viewportY});
                } else {
                bool isSpace = buf.len == 1 && graphemeBuf[0] == ' ';
                if (!isSpace || !runs.isEmpty()) {
                    bool bold = !suppressBold_ &&
                                (style.flags & GHOSTTY_STYLE_FLAG_BOLD);
                    bool italic = style.flags & GHOSTTY_STYLE_FLAG_ITALIC;
                    int fontKind = bold && italic ? 3 : bold ? 1 : italic ? 2 : 0;
                    QColor textFg = drawFg;
                    if (style.flags & GHOSTTY_STYLE_FLAG_FAINT)
                        textFg = faintBlend(textFg, drawBg);
                    // Emoji/symbol graphemes never merge: the
                    // fallback font's advance/ink can exceed the
                    // allocated cells (⚡ overpainting the next
                    // digit), and a merged run would shift every
                    // following glyph off the grid. Isolated, it
                    // is scaled to fit at draw time and the next
                    // run starts exactly at its grid column.
                    bool fitSymbol = emojifit::isSymbolGrapheme(
                        graphemeBuf.data(), buf.len);
                    // Merge into the previous run when contiguous,
                    // same style, narrow cell. A space may extend a
                    // run regardless of its own fg (nothing drawn).
                    bool merge = !fitSymbol && !runs.isEmpty() &&
                                 cellCols == 1 && !runs.last().wide &&
                                 runs.last().y == viewportY &&
                                 runs.last().endCol == x &&
                                 runs.last().fontKind == fontKind &&
                                 (isSpace || runs.last().fg == textFg);
                    if (!merge && !isSpace)
                        runs.append(TextRun{x, viewportY, x, fontKind,
                                            textFg, QString(),
                                            cellCols == 2 || fitSymbol,
                                            fitSymbol});
                    if (merge || !isSpace) {
                        QString &runText = runs.last().text;
                        for (size_t i = 0;
                             i < buf.len && i < size_t(graphemeBuf.size());
                             ++i) {
                            uint32_t cp = graphemeBuf[int(i)];
                            if (cp < 0x10000) {
                                runText += QChar(ushort(cp));
                            } else { // surrogate pair, no alloc
                                cp -= 0x10000;
                                runText += QChar(ushort(0xD800 + (cp >> 10)));
                                runText += QChar(ushort(0xDC00 + (cp & 0x3FF)));
                            }
                        }
                    }
                    if (merge || !isSpace)
                        runs.last().endCol = x + cellCols;
                }
                }
            }
            // Underline (single/double/curly/dotted/dashed all drawn
            // as a line; curly approximated) and strikethrough.
            int underline = GHOSTTY_STYLE_UNDERLINE(style);
            if (underline != 0) {
                QColor uc = drawFg;
                if (style.underline_color.tag == GHOSTTY_STYLE_COLOR_RGB)
                    uc = toQColor(style.underline_color.value.rgb);
                else if (style.underline_color.tag ==
                         GHOSTTY_STYLE_COLOR_PALETTE)
                    uc = toQColor(colors.palette[style.underline_color.value
                                                     .palette]);
                lines.append({cellRect, uc, underline == 2 ? 2 : 1, viewportY});
            }
            if (style.flags & GHOSTTY_STYLE_FLAG_STRIKETHROUGH)
                lines.append({cellRect, drawFg, 3, viewportY});
            // The iterator yields every cell, spacer tails included;
            // a wide glyph is drawn across its two cells.
            x += 1;
        }
    }

    // Layered draw (GhosttyImageLayer order): images below cell
    // backgrounds, cell backgrounds, images below text, text,
    // images above text. Kitty placements carry their layer from
    // the render state; iTerm2 images sit above text.
    cachePainter.setRenderHint(QPainter::SmoothPixmapTransform, true);
    cachePainter.save();
    const QRegion collectClip = bandRegion(rowsToCollect);
    const QRegion bandClip = bandRegion(rowsToPaint);
    if (fullPaint) {
        cachePainter.setClipRect(
            QRect(0, 0, xPx(cols_), rows_ * cellH_));
    } else {
        cachePainter.setClipRegion(collectClip);
    }
    // Per-row ink clip (partial only): band rows may overflow
    // one row out; rows outside the band redraw only the ink
    // that overflows into the band (their own row is already
    // correct in the cache and must not be double-drawn).
    int clipRow = -2;
    auto clipForRow = [&](int y) {
        if (fullPaint || y == clipRow) return;
        clipRow = y;
        if (!rowsToPaint[y]) {
            cachePainter.setClipRegion(bandClip);
            return;
        }
        QRegion clip;
        for (int ry = y - 1; ry <= y + 1; ++ry)
            if (ry >= 0 && ry < rows_ && rowsToCollect[ry])
                clip += QRect(0, ry * cellH_, xPx(cols_),
                              cellH_);
        cachePainter.setClipRegion(clip);
    };
    auto drawImages = [&](int layer) {
        for (const ImageDraw &draw : images) {
            if (draw.layer != layer || draw.image.isNull()) continue;
            if (draw.source.isEmpty())
                cachePainter.drawImage(draw.dest, draw.image);
            else
                cachePainter.drawImage(draw.dest, draw.image, draw.source);
        }
    };
    drawImages(0); // below background
    for (const BgFill &fill : bgFills)
        cachePainter.fillRect(fill.rect, fill.bg);
    drawImages(1); // below text
    int curFontKind = -1;
    QColor curPen;
    auto fontForKind = [&](int kind) -> const QFont & {
        return kind == 3   ? boldItalicFont
               : kind == 1 ? boldFont
               : kind == 2 ? italicFont
                           : font_;
    };
    // Draw an isolated symbol grapheme fitted to its allocated
    // cell box: measure advance and ink, scale uniformly down
    // when either overflows, centred in the box. Unscaled when
    // it already fits (ordinary ink overhang stays).
    auto drawFittedSymbol = [&](QPainter &p, const QString &text,
                                const QFont &font, qreal allocX,
                                qreal allocW, qreal cellTop,
                                qreal baselineY) {
        QFontMetricsF fm2(font);
        const qreal advance = fm2.horizontalAdvance(text);
        const QRectF ink = fm2.boundingRect(text);
        const qreal contentLeft = qMin<qreal>(0, ink.x());
        const qreal contentRight =
            qMax(advance, ink.x() + ink.width());
        const qreal contentW = contentRight - contentLeft;
        const double scale = emojifit::fitScale(
            allocW, contentW, cellH_, ink.height());
        p.setFont(font);
        if (scale >= 0.999) {
            p.drawText(QPointF(allocX, baselineY), text);
            return;
        }
        const qreal originX = allocX +
            (allocW - contentW * scale) / 2 - contentLeft * scale;
        const qreal originY = cellTop +
            (cellH_ - ink.height() * scale) / 2 - ink.y() * scale;
        p.save();
        p.translate(originX, originY);
        p.scale(scale, scale);
        p.drawText(QPointF(0, 0), text);
        p.restore();
    };
    for (const TextRun &run : runs) {
        clipForRow(run.y);
        if (run.fg != curPen) {
            curPen = run.fg;
            cachePainter.setPen(run.fg);
        }
        if (run.fitSymbol) {
            // Bypass the glyph cache: the scale is per-geometry
            // and these runs are single graphemes.
            curFontKind = -1;
            drawFittedSymbol(
                cachePainter, run.text, fontForKind(run.fontKind),
                xPxF(run.x), (run.endCol - run.x) * cellWf_,
                run.y * cellH_, run.y * cellH_ + baseline);
            continue;
        }
        // Glyph cache (glyph_cache.h): cached runs draw their
        // shaped glyphs directly, pixel-identical to drawText.
        // Admission is immediate on full paints and two-hit on
        // partial paints, so streaming one-off text keeps the
        // drawText path. Box/block cells never reach here.
        glyphcache::Cache &glyphs = glyphcache::shared();
        const glyphcache::Entry *entry =
            glyphs.find(run.text, run.fontKind);
        if (!entry &&
            (fullPaint || glyphs.noteSeen(run.text, run.fontKind)))
            entry = glyphs.insert(run.text, run.fontKind,
                                  fontForKind(run.fontKind));
        if (entry) {
            const QPointF origin(
                xPxF(run.x),
                run.y * cellH_ + baseline - entry->ascent);
            for (const QGlyphRun &gr : entry->runs)
                cachePainter.drawGlyphRun(origin, gr);
        } else {
            if (run.fontKind != curFontKind) {
                curFontKind = run.fontKind;
                cachePainter.setFont(fontForKind(curFontKind));
            }
            cachePainter.drawText(
                QPointF(xPxF(run.x), run.y * cellH_ + baseline),
                run.text);
        }
    }
    for (const BoxDraw &bd : boxDraws) {
        clipForRow(bd.row);
        drawBoxOrBlock(cachePainter, bd.rect, bd.cp, bd.fg, bd.bold);
    }
    for (const LineSeg &seg : lines) {
        clipForRow(seg.row);
        if (seg.color != curPen) {
            curPen = seg.color;
            cachePainter.setPen(seg.color);
        }
        if (seg.kind == 3) {
            int sy = seg.rect.y() + cellH_ / 2;
            cachePainter.drawLine(seg.rect.x(), sy,
                             seg.rect.x() + seg.rect.width() - 1, sy);
        } else {
            int uy = seg.rect.y() + baseline + 2;
            cachePainter.drawLine(seg.rect.x(), uy,
                             seg.rect.x() + seg.rect.width() - 1, uy);
            if (seg.kind == 2) // double underline
                cachePainter.drawLine(seg.rect.x(), uy + 2,
                                 seg.rect.x() + seg.rect.width() - 1,
                                 uy + 2);
        }
    }
    if (!fullPaint) cachePainter.setClipRegion(collectClip);
    drawImages(2); // above text
    cachePainter.restore();
    cachePainter.end();
    frameCacheValid_ = true;
    forceFullPaint_ = false;
    pendingFullDirty_ = false;
    pendingDirtyRows_.fill(false);
    lastPaintHadImages_ = !images.isEmpty();
    lastColorsHash_ = colorsHash;
    lastColorsValid_ = true;
    if (perf) {
        perf_.paintRows += rowsPainted;
        if (fullPaint) ++perf_.paintFull;
        else ++perf_.paintPartial;
    }
    QPainter painter(this);
    painter.drawImage(0, 0, frameCache_);

    // Overlays (not baked into the cache): search highlights,
    if (findOpen_) {
        QRect selectedRect;
        bool hasSelected = false;
        for (const QRect &r : searchHighlightRects(&hasSelected, &selectedRect)) {
            QColor c = kSearchHit;
            c.setAlpha(110);
            painter.fillRect(r, c);
        }
        if (hasSelected) {
            QColor c = kSearchCurrent;
            c.setAlpha(160);
            painter.fillRect(selectedRect, c);
        }
    }

    // Hover link underline (Ctrl held: pointer cursor set in move).
    if (hoverLink_.row >= 0 && ctrlHeld_) {
        painter.setPen(fg);
        int y = (hoverLink_.row + 1) * cellH_ - 2;
        painter.drawLine(xPx(hoverLink_.startCol), y,
                         xPx(hoverLink_.endCol) - 1, y);
    }

    // Cursor style AND blink are governed by the user's
    // settings alone (boss 2026-12-25: style setting appeared
    // dead -- pi/pwsh send DECSCUSR block at startup and the
    // program won; same ruling as blink before it).
    const bool effectiveBlink = settings_.cursorBlink;
    const int userStyle = settings_.cursorStyle; // 0/1/2
    // Default cursor = brand amber (light/dark variant by
    // palette luminance), whatever palette the host sent; a
    // program-set OSC 12 colour still wins.
    QColor cursorColor = colors.cursor_has_value
                             ? toQColor(colors.cursor)
                             : toQColor(session_actions_logic::
                                            brandCursor(pal.isDark()));
    auto drawPlainGlyph = [&](int cx, int cy, QRect cellRect,
                              QColor pen) {
        QVector<int> colOfChar;
        QString row = rowText(cy, &colOfChar);
        QString text;
        for (int i = 0; i < colOfChar.size(); ++i)
            if (colOfChar[i] == cx) { text = row.mid(i, 1); break; }
        if (text == QLatin1String("-")) {
            drawBoxOrBlock(painter, cellRect, '-', pen, false);
        } else if (!text.trimmed().isEmpty()) {
            painter.setPen(pen);
            // Same symbol fitting as the main paint, so a ⚡
            // under the block cursor does not spill either.
            const uint32_t cp =
                text.isEmpty() ? 0 : text[0].unicode();
            if (emojifit::isSymbolCodepoint(cp)) {
                drawFittedSymbol(painter, text, font_,
                                 xPxF(cx), cellRect.width(),
                                 cellRect.y(),
                                 cellRect.y() + baseline);
            } else {
                painter.setFont(font_);
                painter.drawText(QPointF(xPxF(cx),
                                         cellRect.y() + baseline),
                                 text);
            }
        }
    };
    auto drawStyleCursor = [&](QRect cellRect) {
        if (userStyle == 2) // bar
            painter.fillRect(
                QRect(cellRect.x(), cellRect.y(), 2, cellH_),
                cursorColor);
        else if (userStyle == 1) // underline
            painter.fillRect(QRect(cellRect.x(),
                                   cellRect.bottom() - 1,
                                   cellRect.width(), 2),
                             cursorColor);
    };
    // Fake/hardware cursor decision from the latch
    // (cursor_state.h): transient detection misses and
    // hardware excursions during streaming hold the fake
    // render; sustained evidence releases it. Blink phase is
    // time-derived, so a coalesced timer cannot skew it.
    const bool blinkPhase =
        ((animClock_.elapsed() - blinkEpochMs_) / 530) % 2 == 0;
    const cursorstate::Decision cursorDecision =
        cursorLatch_.observe(animClock_.elapsed(), cursor.visible,
                             cursor.viewport_has_value,
                             int(cursor.viewport_x),
                             int(cursor.viewport_y), detectedKnown,
                             detectedFake, detectedCols);
    const bool heldEvent =
        cursorDecision.event == cursorstate::Event::HeldMiss ||
        cursorDecision.event == cursorstate::Event::HeldVisible ||
        cursorDecision.event == cursorstate::Event::Candidate;
    if (cursorDecision.event != cursorstate::Event::None &&
        (!heldEvent ||
         animClock_.elapsed() - lastCursorHeldLogMs_ >= 1000)) {
        if (heldEvent) lastCursorHeldLogMs_ = animClock_.elapsed();
        // Discriminator for the streaming-flicker recurrence:
        // latched cell vs live parked cell vs candidate, and
        // the release reason/since-seen, so one ime.log tail
        // separates latch churn from blink-phase issues.
        ime_log::write(QStringLiteral(
                           "term cursor-%1 render=(%2,%3) "
                           "parked=(%4,%5) visible=%6 "
                           "detected=%7/%8 reason=%9 sinceSeen=%10")
                           .arg(QLatin1String(cursorstate::eventName(
                               cursorDecision.event)))
                           .arg(cursorDecision.x).arg(cursorDecision.y)
                           .arg(int(cursor.viewport_x))
                           .arg(int(cursor.viewport_y))
                           .arg(cursor.visible).arg(detectedKnown)
                           .arg(detectedFake)
                           .arg(QLatin1String(
                               cursorDecision.releaseReason))
                           .arg(cursorDecision.sinceSeenMs));
    }
    if (cursorDecision.recheckMs > 0 && cursorRecheckTimer_ &&
        (!cursorRecheckTimer_->isActive() ||
         cursorRecheckTimer_->remainingTime() >
             cursorDecision.recheckMs))
        cursorRecheckTimer_->start(cursorDecision.recheckMs);
    // Accepted detection only: a far candidate (transient
    // coloured cell in streamed text) and a held latch must
    // not re-trust a cell as the IME input position.
    if (cursorDecision.acceptedDetection)
        noteDetectedFakeCursor(int(cursor.viewport_x),
                               int(cursor.viewport_y));
    const bool blinkOff = effectiveBlink && !blinkPhase;
    // Erasing/replacing the fake-cursor inverse cell baked
    // into the frame cache must cover its physical edge
    // pixels fully: at 150% the logical cell edge can land
    // on a half physical pixel and the two partial fills
    // (inverse, then erase) double-blend into a 1px residue
    // line beside the bar (boss 2027-01-01). Snap outward.
    auto fillCellSnapped = [&](QRect cellRect, const QColor &c) {
        const dpi_logic::RectF s = dpi_logic::snapOutward(
            {double(cellRect.x()), double(cellRect.y()),
             double(cellRect.width()), double(cellRect.height())},
            dpr);
        painter.fillRect(QRectF(s.x, s.y, s.w, s.h), c);
    };
    if ((hasFocus() || isActiveWindow()) && !blinkOff &&
        cursorDecision.render == cursorstate::Render::Fake) {
        QRect cellRect = cellRectPx(cursorDecision.x,
                                    cursorDecision.y,
                                    cursorDecision.cols);
        if (userStyle != 0) {
            fillCellSnapped(cellRect, bg);
            drawPlainGlyph(cursorDecision.x, cursorDecision.y,
                           cellRect, fg);
            drawStyleCursor(cellRect);
        } else {
            fillCellSnapped(cellRect, cursorColor);
            drawPlainGlyph(cursorDecision.x, cursorDecision.y,
                           cellRect, toQColor(pal.cursorAccent));
        }
    } else if ((hasFocus() || isActiveWindow()) && blinkOff &&
               cursorDecision.render == cursorstate::Render::Fake) {
        // Blink off-phase: erase the inverse block to plain.
        QRect cellRect = cellRectPx(cursorDecision.x,
                                    cursorDecision.y,
                                    cursorDecision.cols);
        fillCellSnapped(cellRect, bg);
        drawPlainGlyph(cursorDecision.x, cursorDecision.y,
                       cellRect, fg);
    }
    if (cursorDecision.render == cursorstate::Render::Hardware &&
        (hasFocus() || isActiveWindow()) && !blinkOff) {
        int cx = cursorDecision.x, cy = cursorDecision.y;
        QRect cellRect = cellRectPx(cx, cy);
        if (userStyle != 0) {
            drawStyleCursor(cellRect);
        } else { // block: redraw glyph in cursor-accent colour
            painter.fillRect(cellRect, cursorColor);
            drawPlainGlyph(cx, cy, cellRect,
                           toQColor(pal.cursorAccent));
        }
    }

    if (QRect thumb = scrollbarThumbRect(); !thumb.isEmpty()) {
        QColor c = fg; c.setAlpha(scrollbarDrag_ ? 180 : 110);
        painter.fillRect(QRect(width() - 8, 0, 8, height()),
                         QColor(bg.red(), bg.green(), bg.blue(), 0));
        painter.fillRect(thumb, c);
    }
    if (QDateTime::currentMSecsSinceEpoch() < bellFlashUntilMs_)
        painter.fillRect(rect(), QColor(0x57, 0x52, 0x79, 36));
    // IME preedit overlay at the frozen anchor (streaming
    // output must not drag it around with the cursor).
    if (ime_.composing() && !ime_.preedit.isEmpty()) {
        int w = 0;
        for (uint cp : ime_.preedit.toUcs4())
            w += ghostty_unicode_codepoint_width(cp);
        QPoint anchor = ime_.anchorRect(cols_, rows_, cellWf_, cellH_,
                                        width(), height(), padX())
                            .topLeft();
        QRect rect(anchor.x(), anchor.y(),
                   qMax(cellW_, int(std::lround(w * cellWf_))), cellH_);
        painter.fillRect(rect, selection);
        painter.setPen(fg);
        QFont underline = font_;
        underline.setUnderline(true);
        painter.setFont(underline);
        painter.drawText(rect.x(), rect.y() + baseline, ime_.preedit);
    }
}

// --- Keyboard --------------------------------------------------------
// Keys go through the library encoder (legacy + Kitty protocols,
// DECCKM/keypad modes synced from the terminal). Plain text input
// without Ctrl/Alt is sent as UTF-8 directly, which is also how IME
// commits arrive. Ctrl+C stays SIGINT (0x03 via the encoder);
// copy/paste/find are intercepted before encoding.
static GhosttyKey toGhosttyKey(int qtKey) {
    if (qtKey >= Qt::Key_A && qtKey <= Qt::Key_Z)
        return GhosttyKey(GHOSTTY_KEY_A + (qtKey - Qt::Key_A));
    if (qtKey >= Qt::Key_0 && qtKey <= Qt::Key_9)
        return GhosttyKey(GHOSTTY_KEY_DIGIT_0 + (qtKey - Qt::Key_0));
    if (qtKey >= Qt::Key_F1 && qtKey <= Qt::Key_F25)
        return GhosttyKey(GHOSTTY_KEY_F1 + (qtKey - Qt::Key_F1));
    switch (qtKey) {
    case Qt::Key_Return: case Qt::Key_Enter: return GHOSTTY_KEY_ENTER;
    case Qt::Key_Backspace: return GHOSTTY_KEY_BACKSPACE;
    case Qt::Key_Tab: case Qt::Key_Backtab: return GHOSTTY_KEY_TAB;
    case Qt::Key_Escape: return GHOSTTY_KEY_ESCAPE;
    case Qt::Key_Space: return GHOSTTY_KEY_SPACE;
    case Qt::Key_Up: return GHOSTTY_KEY_ARROW_UP;
    case Qt::Key_Down: return GHOSTTY_KEY_ARROW_DOWN;
    case Qt::Key_Left: return GHOSTTY_KEY_ARROW_LEFT;
    case Qt::Key_Right: return GHOSTTY_KEY_ARROW_RIGHT;
    case Qt::Key_Home: return GHOSTTY_KEY_HOME;
    case Qt::Key_End: return GHOSTTY_KEY_END;
    case Qt::Key_PageUp: return GHOSTTY_KEY_PAGE_UP;
    case Qt::Key_PageDown: return GHOSTTY_KEY_PAGE_DOWN;
    case Qt::Key_Delete: return GHOSTTY_KEY_DELETE;
    case Qt::Key_Insert: return GHOSTTY_KEY_INSERT;
    case Qt::Key_Minus: return GHOSTTY_KEY_MINUS;
    case Qt::Key_Equal: return GHOSTTY_KEY_EQUAL;
    case Qt::Key_BracketLeft: return GHOSTTY_KEY_BRACKET_LEFT;
    case Qt::Key_BracketRight: return GHOSTTY_KEY_BRACKET_RIGHT;
    case Qt::Key_Backslash: return GHOSTTY_KEY_BACKSLASH;
    case Qt::Key_Semicolon: return GHOSTTY_KEY_SEMICOLON;
    case Qt::Key_Apostrophe: return GHOSTTY_KEY_QUOTE;
    case Qt::Key_Comma: return GHOSTTY_KEY_COMMA;
    case Qt::Key_Period: return GHOSTTY_KEY_PERIOD;
    case Qt::Key_Slash: return GHOSTTY_KEY_SLASH;
    case Qt::Key_QuoteLeft: return GHOSTTY_KEY_BACKQUOTE;
    default: return GHOSTTY_KEY_UNIDENTIFIED;
    }
}

bool TerminalWidget::encodeKey(QKeyEvent *event, bool release,
                               QByteArray *out) {
    GhosttyKey key = toGhosttyKey(event->key());
    bool ctrl = event->modifiers() & Qt::ControlModifier;
    bool alt = event->modifiers() & Qt::AltModifier;
    QString text = event->text();
    // Plain printable input (no Ctrl/Alt): send UTF-8 as-is. The
    // encoder would do the same, but this preserves layout text
    // (dead keys, AltGr characters) exactly as Qt composed it.
    if (!release && !ctrl && !alt && key == GHOSTTY_KEY_UNIDENTIFIED &&
        !text.isEmpty() && text[0] >= QChar(0x20)) {
        *out = text.toUtf8();
        return true;
    }
    if (key == GHOSTTY_KEY_UNIDENTIFIED) return false;
    // Ctrl+Enter = newline (LF, the Ctrl+J byte): agent TUIs bind
    // Ctrl+J / lone LF as insert-newline, but not CSI 13;5u.
    if (key == GHOSTTY_KEY_ENTER && ctrl && !alt) {
        if (release) return false;
        *out = "\n";
        return true;
    }
    ghostty_key_encoder_set_from_terminal(keyEnc_, term_);
    bool altEsc = true;
    ghostty_key_encoder_set(keyEnc_, GHOSTTY_KEY_ENCODER_OPT_ALT_ESC_PREFIX,
                            &altEsc);
    ghostty_key_event_set_action(
        keyEvent_, release ? GHOSTTY_KEY_ACTION_RELEASE
                           : (event->isAutoRepeat()
                                  ? GHOSTTY_KEY_ACTION_REPEAT
                                  : GHOSTTY_KEY_ACTION_PRESS));
    ghostty_key_event_set_key(keyEvent_, key);
    GhosttyMods mods = toMods(event->modifiers());
    if (event->key() == Qt::Key_Backtab) mods |= GHOSTTY_MODS_SHIFT;
    ghostty_key_event_set_mods(keyEvent_, mods);
    // Shift is "consumed" only when it produced the printable
    // text (Shift+A -> "A"). For Enter/Tab/Backspace the text is
    // a control char and Shift must stay unconsumed, or the
    // encoder collapses Shift+Enter to plain CR under Kitty
    // flags (pi pushes them) and the chat submits instead of
    // inserting a newline.
    bool shiftConsumed = (mods & GHOSTTY_MODS_SHIFT) && !ctrl && !alt &&
                         !text.isEmpty() && text[0] >= QChar(0x20) &&
                         key != GHOSTTY_KEY_SPACE;
    ghostty_key_event_set_consumed_mods(
        keyEvent_, shiftConsumed ? GHOSTTY_MODS_SHIFT : GhosttyMods(0));
    QByteArray utf8 = (ctrl || alt) ? QByteArray() : text.toUtf8();
    GhosttyString utf8Str{reinterpret_cast<const uint8_t *>(utf8.constData()),
                          size_t(utf8.size())};
    ghostty_key_event_set_utf8(keyEvent_, utf8Str);
    uint32_t unshifted = 0;
    if (event->key() >= Qt::Key_A && event->key() <= Qt::Key_Z)
        unshifted = uint32_t('a' + (event->key() - Qt::Key_A));
    else if (event->key() >= Qt::Key_0 && event->key() <= Qt::Key_9)
        unshifted = uint32_t('0' + (event->key() - Qt::Key_0));
    ghostty_key_event_set_unshifted_codepoint(keyEvent_, unshifted);
    uint8_t buf[128];
    size_t written = 0;
    GhosttyResult rc = ghostty_key_encoder_encode(keyEnc_, keyEvent_, buf,
                                                  sizeof(buf), &written);
    GhosttyString empty{nullptr, 0};
    ghostty_key_event_set_utf8(keyEvent_, empty);
    if (rc != GHOSTTY_SUCCESS || written == 0) return false;
    *out = QByteArray(reinterpret_cast<const char *>(buf), int(written));
    return true;
}

void TerminalWidget::keyPressEvent(QKeyEvent *event) {
    bool ctrl = event->modifiers() & Qt::ControlModifier;
    bool shift = event->modifiers() & Qt::ShiftModifier;
    // Plain Esc with an active selection cancels the selection
    // locally (boss rule); only with no selection does Esc reach
    // the program/agent. Modified Esc (Alt+Esc etc.) always
    // forwards. The matching key release is swallowed too, or
    // Kitty report-events mode would leak an orphan Esc release.
    if (event->key() == Qt::Key_Escape &&
        !(event->modifiers() &
          (Qt::ControlModifier | Qt::AltModifier | Qt::MetaModifier)) &&
        hasSelection()) {
        clearSelection();
        escReleaseSwallow_ = true;
        return;
    }
    // Ctrl+Shift+C copies only with a selection; without one it
    // falls through to the VT encoder.
    // Ctrl+C copies with a selection (official Windows
    // binding), SIGINT without one; Ctrl+Shift+C same.
    if (ctrl && event->key() == Qt::Key_C && hasSelection() &&
        !(event->modifiers() & (Qt::AltModifier | Qt::MetaModifier))) {
        ctrlCReleaseSwallow_ = true;
        copySelection();
        return;
    }
    // Ctrl+V pastes (official Runner Windows binding; boss
    // remote linux shell: plain Ctrl+V sent VT ^V quoted-insert
    // and looked broken). Ctrl+Shift+V kept. Bracketed paste
    // encoding in pasteClipboard follows mode 2004.
    if (ctrl && event->key() == Qt::Key_V &&
        !(event->modifiers() & (Qt::AltModifier | Qt::MetaModifier))) {
        ctrlVReleaseSwallow_ = true;
        pasteClipboard();
        return;
    }
    // Ctrl+F belongs to the VT; find is Ctrl+Shift+F.
    if (ctrl && shift && event->key() == Qt::Key_F) { openFind(); return; }
    if (ctrl && shift && event->key() == Qt::Key_A) {
        GhosttySelection sel{};
        if (ghostty_terminal_select_all(term_, &sel) == GHOSTTY_SUCCESS) {
            ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, &sel);
            invalidateFrameCache(); // selection change: full paint
            update();
        }
        return;
    }
    // Shift+PageUp/PageDown scrolls local scrollback (xterm style);
    // plain PageUp/PageDown goes to the program.
    if (shift && (event->key() == Qt::Key_PageUp ||
                  event->key() == Qt::Key_PageDown)) {
        GhosttyTerminalScrollViewport v{};
        v.tag = GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA;
        v.value.delta = event->key() == Qt::Key_PageUp ? -rows_ : rows_;
        ghostty_terminal_scroll_viewport(term_, v);
        invalidateFrameCache(); // scroll: full paint
        update();
        return;
    }
    QByteArray out;
    if (encodeKey(event, false, &out)) {
        scrollToBottom();
        clearSelection();
        emit inputBytes(out, true);
    }
}

void TerminalWidget::keyReleaseEvent(QKeyEvent *event) {
    if (event->key() == Qt::Key_Escape && escReleaseSwallow_) {
        escReleaseSwallow_ = false;
        return;
    }
    if (event->key() == Qt::Key_C && ctrlCReleaseSwallow_) {
        ctrlCReleaseSwallow_ = false;
        return;
    }
    if (event->key() == Qt::Key_V && ctrlVReleaseSwallow_) {
        ctrlVReleaseSwallow_ = false;
        return;
    }
    // Only meaningful under the Kitty keyboard protocol (report
    // events); the encoder emits nothing in legacy mode.
    QByteArray out;
    if (encodeKey(event, true, &out)) emit inputBytes(out);
}

void TerminalWidget::sendFocus(bool gained) {
    if (!modeEnabled(1004)) return; // focus reporting (DECSET 1004)
    uint8_t buf[16];
    size_t written = 0;
    if (ghostty_focus_encode(gained ? GHOSTTY_FOCUS_GAINED
                                    : GHOSTTY_FOCUS_LOST,
                             buf, sizeof(buf), &written) == GHOSTTY_SUCCESS &&
        written > 0)
        emit inputBytes(
            QByteArray(reinterpret_cast<const char *>(buf), int(written)));
}

// --- IME: one state machine (ime_state.h) ----------------------
// Every IME transition goes through ime_ and imeNotify(): log
// the transition (ime.log, capped) and force Qt to re-query
// ImCursorRectangle. Feed/paint only sample the cursor; they
// never notify while composing, so streaming output cannot
// drag the candidate window.
void TerminalWidget::imeNotify(const char *why) {
    QRect r = ime_.anchorRect(cols_, rows_, cellWf_, cellH_, width(),
                              height(), padX());
    ime_log::write(QStringLiteral(
                       "term %1 state=%2 anchor=(%3,%4) valid=%5 "
                       "rect=(%6,%7,%8x%9) focus=%10 visible=%11 "
                       "latest=(%12,%13) pending=%14:(%15,%16) "
                       "latched=%17")
                       .arg(QLatin1String(why),
                            QLatin1String(
                                imestate::stateName(ime_.state)))
                       .arg(ime_.anchorCol)
                       .arg(ime_.anchorRow)
                       .arg(ime_.anchorValid)
                       .arg(r.x()).arg(r.y()).arg(r.width())
                       .arg(r.height())
                       .arg(hasFocus())
                       .arg(isVisible())
                       .arg(ime_.latestCol)
                       .arg(ime_.latestRow)
                       .arg(ime_.pendingValid)
                       .arg(ime_.pendingCol)
                       .arg(ime_.pendingRow)
                       .arg(cursorLatch_.latched));
    QGuiApplication::inputMethod()->update(Qt::ImCursorRectangle);
}

void TerminalWidget::setImeSuspended(bool suspended) {
    if (ime_.suspended() == suspended) return;
    setAttribute(Qt::WA_InputMethodEnabled, !suspended);
    if (suspended) {
        // Overlay owns text input: drop any live composition,
        // late commits are swallowed by the state machine.
        ime_.suspend();
        QGuiApplication::inputMethod()->reset();
        imeNotify("suspend");
        update();
    } else {
        // Overlay closed: Qt/Windows may still hold the palette
        // search box's rect (top of window). Re-sample and
        // re-query; focus restore alone is not enough
        // (setFocus on an already-focused terminal emits no
        // focusInEvent).
        refreshCursorPosition();
        ime_.resume();
        imeNotify("resume");
    }
}

void TerminalWidget::focusInEvent(QFocusEvent *event) {
    QWidget::focusInEvent(event);
    sendFocus(true);
    refreshCursorPosition();
    ime_.confirmPending(); // visible-cursor pending only
    imeNotify("focus-in");
    update();
}

void TerminalWidget::focusOutEvent(QFocusEvent *event) {
    QWidget::focusOutEvent(event);
    sendFocus(false);
    // Key-ups for locally handled copy/paste arrive elsewhere now;
    // forget them so a stale flag never eats a later real release.
    escReleaseSwallow_ = false;
    ctrlCReleaseSwallow_ = false;
    ctrlVReleaseSwallow_ = false;
    ime_log::write(QStringLiteral("term focus-out state=%1")
                       .arg(QLatin1String(
                           imestate::stateName(ime_.state))));
    update();
}

bool TerminalWidget::event(QEvent *e) {
    if (e->type() == QEvent::DevicePixelRatioChange) {
        // Cell metrics are font-derived: recompute at the new
        // scale or the terminal keeps 200% cell/font size
        // after returning from a remote session.
        updateCellSize();
        if (term_)
            ghostty_terminal_resize(
                term_, uint16_t(cols_), uint16_t(rows_),
                uint32_t(cellW_), uint32_t(cellH_));
        syncGridToWidget(true);
        invalidateFrameCache();
        update();
    }
    // Tab / Shift+Tab are terminal input (shell completion),
    // never Qt focus traversal. QWidget::event would consume
    // them for focusNextPrevChild before keyPressEvent runs
    // whenever another focusable widget exists in the window
    // (QTabWidget container, split pane), so completion
    // silently did nothing and focus left the terminal.
    // Ctrl+Tab stays the app's next-tab shortcut (handled in
    // MainWindow's event filter before this), Alt+Tab is the
    // OS switcher and never arrives here.
    if (e->type() == QEvent::KeyPress) {
        auto *key = static_cast<QKeyEvent *>(e);
        if ((key->key() == Qt::Key_Tab ||
             key->key() == Qt::Key_Backtab) &&
            !(key->modifiers() &
              (Qt::ControlModifier | Qt::AltModifier |
               Qt::MetaModifier))) {
            keyPressEvent(key);
            key->accept();
            return true;
        }
    }
    if (e->type() == QEvent::InputMethod) {
        auto *ime = static_cast<QInputMethodEvent *>(e);
        if (ime_.suspended()) {
            ime_log::write(QStringLiteral(
                "term swallow-suspended preeditLen=%1 commitLen=%2")
                               .arg(ime->preeditString().size())
                               .arg(ime->commitString().size()));
            return true; // overlay owns IME now
        }
        if (!ime->commitString().isEmpty()) {
            ime_.compositionEnd();
            scrollToBottom();
            emit inputBytes(ime->commitString().toUtf8(), true);
            refreshCursorPosition();
            imeNotify("commit");
        } else if (!ime->preeditString().isEmpty()) {
            if (!ime_.composing()) {
                // Re-sample before freezing: paint/feed sampling
                // may be stale after tab switch / overlay close.
                refreshCursorPosition();
                ime_.compositionStart(ime->preeditString());
                imeNotify("compose-start");
            } else {
                ime_.compositionUpdate(ime->preeditString());
            }
        } else {
            ime_.compositionEnd();
            refreshCursorPosition();
            imeNotify("compose-cancel");
        }
        update();
        QGuiApplication::inputMethod()->update(
            Qt::ImCursorRectangle);
        return true;
    }
    return QWidget::event(e);
}

// The IME candidate window anchors to ImCursorRectangle; the
// rect is derived from the anchor CELL + current geometry, so
// resize/font/DPI changes need no state fixup.
QVariant TerminalWidget::inputMethodQuery(
    Qt::InputMethodQuery query) const {
    switch (query) {
    case Qt::ImEnabled:
        return !ime_.suspended();
    case Qt::ImCursorRectangle:
        return ime_.anchorRect(cols_, rows_, cellWf_, cellH_,
                               width(), height(), padX());
    case Qt::ImFont:
        return font_;
    case Qt::ImCursorPosition:
        return 0;
    case Qt::ImSurroundingText:
        return QString();
    case Qt::ImCurrentSelection:
        return QString();
    default:
        return QWidget::inputMethodQuery(query);
    }
}

// --- Mouse, selection, clipboard, paste ------------------------------
QPoint TerminalWidget::cellAt(const QPoint &pos) const {
    return QPoint(qBound(0, int((pos.x() - padX()) / cellWf_), cols_ - 1),
                  qBound(0, pos.y() / cellH_, rows_ - 1));
}

// libghostty geometry APIs take integer cell_width; rescale x
// into that space so column + within-cell fraction survive
// (selection_geometry_logic.h). Raw x with rounded cellW made
// the selection threshold phase drift per column, and shell
// padding was not declared, offsetting drag selection by a
// cell (boss 2026-12-26).
static double syntheticGestureX(double x, int pad, qreal cellWf,
                                int cellW) {
    return selection_geometry_logic::syntheticX(x, pad, cellWf, cellW);
}

bool TerminalWidget::gridRefAt(const QPoint &pos, void *outRef) const {
    QPoint cell = cellAt(pos);
    GhosttyPoint point{};
    point.tag = GHOSTTY_POINT_TAG_VIEWPORT;
    point.value.coordinate.x = uint16_t(cell.x());
    point.value.coordinate.y = uint32_t(cell.y());
    return ghostty_terminal_grid_ref(
               term_, point, static_cast<GhosttyGridRef *>(outRef)) ==
           GHOSTTY_SUCCESS;
}

bool TerminalWidget::encodeMouse(int action, int button,
                                 Qt::KeyboardModifiers mods,
                                 const QPointF &pos, QByteArray *out) {
    ghostty_mouse_encoder_set_from_terminal(mouseEnc_, term_);
    GhosttyMouseEncoderSize size{};
    size.size = sizeof(size);
    // Integer cell_width again: report the grid in synthetic
    // integer-cell space (cols * cellW) with the position
    // rescaled below, or the reported column drifts from the
    // painted glyph at larger columns (same root as selection).
    size.screen_width = uint32_t(qMax(1, cols_ * cellW_));
    size.screen_height = uint32_t(height());
    size.cell_width = uint32_t(cellW_);
    size.cell_height = uint32_t(cellH_);
    ghostty_mouse_encoder_set(mouseEnc_, GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                              &size);
    bool anyPressed = QApplication::mouseButtons() != Qt::NoButton;
    ghostty_mouse_encoder_set(mouseEnc_,
                              GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                              &anyPressed);
    ghostty_mouse_event_set_action(mouseEvent_, GhosttyMouseAction(action));
    if (button > 0)
        ghostty_mouse_event_set_button(mouseEvent_,
                                       GhosttyMouseButton(button));
    else
        ghostty_mouse_event_clear_button(mouseEvent_);
    ghostty_mouse_event_set_mods(mouseEvent_, toMods(mods));
    GhosttyMousePosition mp{
        float(syntheticGestureX(pos.x(), padX(), cellWf_, cellW_) -
              padX()),
        float(pos.y())};
    ghostty_mouse_event_set_position(mouseEvent_, mp);
    uint8_t buf[64];
    size_t written = 0;
    if (ghostty_mouse_encoder_encode(mouseEnc_, mouseEvent_, buf,
                                     sizeof(buf), &written) !=
            GHOSTTY_SUCCESS ||
        written == 0)
        return false;
    *out = QByteArray(reinterpret_cast<const char *>(buf), int(written));
    return true;
}

static int toGhosttyButton(Qt::MouseButton button) {
    switch (button) {
    case Qt::LeftButton: return GHOSTTY_MOUSE_BUTTON_LEFT;
    case Qt::RightButton: return GHOSTTY_MOUSE_BUTTON_RIGHT;
    case Qt::MiddleButton: return GHOSTTY_MOUSE_BUTTON_MIDDLE;
    case Qt::BackButton: return GHOSTTY_MOUSE_BUTTON_FOUR;
    case Qt::ForwardButton: return GHOSTTY_MOUSE_BUTTON_FIVE;
    default: return 0;
    }
}

void TerminalWidget::setGestureWordBoundaries(void *event) const {
    if (wordBoundary_.isEmpty()) return; // library defaults
    GhosttyCodepoints cps{wordBoundary_.constData(),
                          size_t(wordBoundary_.size())};
    ghostty_selection_gesture_event_set(
        static_cast<GhosttySelectionGestureEvent>(event),
        GHOSTTY_SELECTION_GESTURE_EVENT_OPT_WORD_BOUNDARY_CODEPOINTS, &cps);
}

void TerminalWidget::gesturePress(const QPoint &pos) {
    GhosttyGridRef ref{};
    if (!gridRefAt(pos, &ref)) return;
    GhosttySelectionGestureEvent ev = nullptr;
    if (ghostty_selection_gesture_event_new(
            nullptr, &ev, GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_PRESS) !=
        GHOSTTY_SUCCESS)
        return;
    GhosttySurfacePosition p{syntheticGestureX(pos.x(), padX(), cellWf_,
                                               cellW_),
                             double(pos.y())};
    uint64_t nowNs = uint64_t(QDateTime::currentMSecsSinceEpoch()) * 1000000;
    double repeatDistance = cellW_ * 2;
    uint64_t repeatIntervalNs =
        uint64_t(QApplication::doubleClickInterval()) * 1000000;
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF, &ref);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION, &p);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_TIME_NS, &nowNs);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_DISTANCE,
        &repeatDistance);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_INTERVAL_NS,
        &repeatIntervalNs);
    setGestureWordBoundaries(ev);
    GhosttySelection sel{};
    if (ghostty_selection_gesture_event(gesture_, term_, ev, &sel) ==
        GHOSTTY_SUCCESS)
        ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, &sel);
    ghostty_selection_gesture_event_free(ev);
    invalidateFrameCache(); // selection change: full paint
    update();
}

void TerminalWidget::gestureDrag(const QPoint &pos) {
    GhosttyGridRef ref{};
    if (!gridRefAt(pos, &ref)) return;
    GhosttySelectionGestureEvent ev = nullptr;
    if (ghostty_selection_gesture_event_new(
            nullptr, &ev, GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_DRAG) !=
        GHOSTTY_SUCCESS)
        return;
    GhosttySurfacePosition p{syntheticGestureX(pos.x(), padX(), cellWf_,
                                               cellW_),
                             double(pos.y())};
    GhosttySelectionGestureGeometry geo{uint32_t(cols_), uint32_t(cellW_),
                                        uint32_t(padX()),
                                        uint32_t(height())};
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF, &ref);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION, &p);
    ghostty_selection_gesture_event_set(
        ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_GEOMETRY, &geo);
    setGestureWordBoundaries(ev);
    GhosttySelection sel{};
    if (ghostty_selection_gesture_event(gesture_, term_, ev, &sel) ==
        GHOSTTY_SUCCESS)
        ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, &sel);
    ghostty_selection_gesture_event_free(ev);
    // Arm autoscroll while dragging beyond the top/bottom edge.
    GhosttySelectionGestureAutoscroll dir =
        GHOSTTY_SELECTION_GESTURE_AUTOSCROLL_NONE;
    ghostty_selection_gesture_get(gesture_, term_,
                                  GHOSTTY_SELECTION_GESTURE_DATA_AUTOSCROLL,
                                  &dir);
    if (dir != GHOSTTY_SELECTION_GESTURE_AUTOSCROLL_NONE)
        autoscrollTimer_->start();
    else
        autoscrollTimer_->stop();
    invalidateFrameCache(); // selection change: full paint
    update();
}

void TerminalWidget::gestureRelease(const QPoint &pos) {
    GhosttyGridRef ref{};
    GhosttySelectionGestureEvent ev = nullptr;
    if (ghostty_selection_gesture_event_new(
            nullptr, &ev, GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_RELEASE) !=
        GHOSTTY_SUCCESS)
        return;
    if (gridRefAt(pos, &ref))
        ghostty_selection_gesture_event_set(
            ev, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF, &ref);
    ghostty_selection_gesture_event(gesture_, term_, ev, nullptr);
    ghostty_selection_gesture_event_free(ev);
    autoscrollTimer_->stop();
    invalidateFrameCache(); // selection change: full paint
    update();
}

bool TerminalWidget::hasSelection() const {
    GhosttySelection sel{};
    return ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SELECTION,
                                &sel) == GHOSTTY_SUCCESS;
}

QString TerminalWidget::selectionText() const {
    GhosttySelection sel{};
    if (ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SELECTION, &sel) !=
        GHOSTTY_SUCCESS)
        return QString();
    GhosttyFormatter formatter = nullptr;
    if (ghostty_formatter_terminal_new(nullptr, &formatter, term_) !=
        GHOSTTY_SUCCESS)
        return QString();
    GhosttyFormatterFormat format = GHOSTTY_FORMATTER_FORMAT_PLAIN;
    bool unwrap = true, trim = true;
    ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_EMIT, &format);
    ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_UNWRAP, &unwrap);
    ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_TRIM, &trim);
    ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_SELECTION, &sel);
    uint8_t *ptr = nullptr;
    size_t len = 0;
    QString out;
    if (ghostty_formatter_format_alloc(formatter, nullptr, &ptr, &len) ==
        GHOSTTY_SUCCESS) {
        out = QString::fromUtf8(reinterpret_cast<const char *>(ptr),
                                int(len));
        ghostty_free(nullptr, ptr, len);
    }
    ghostty_formatter_free(formatter);
    return out;
}

void TerminalWidget::copySelection() {
    QString text = selectionText();
    if (!text.isEmpty()) QGuiApplication::clipboard()->setText(text);
}

void TerminalWidget::clearSelection() {
    if (hasSelection()) {
        ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, nullptr);
        invalidateFrameCache(); // selection change: full paint
        update();
    }
}

void TerminalWidget::pasteClipboard() {
    const QMimeData *mime = QGuiApplication::clipboard()->mimeData();
    // Files copied in Explorer/Finder: insert quoted paths, not
    // the file contents and not a bare unquoted list.
    QStringList paths;
    if (mime)
        for (const QUrl &url : mime->urls())
            if (url.isLocalFile()) paths.append(url.toLocalFile());
    if (!paths.isEmpty()) {
        insertFilePaths(paths);
        return;
    }
    QString text = QGuiApplication::clipboard()->text();
    if (!text.isEmpty()) sendPasteText(text, true);
}

void TerminalWidget::sendPasteText(const QString &text,
                                   bool confirmMultiline) {
    if (text.isEmpty()) return;
    QByteArray utf8 = text.toUtf8();
    // Multi-line / unsafe paste confirmation (bracketed paste makes
    // it safe for the program, but the user still confirms content
    // that could execute line by line in a shell).
    bool multiline = text.contains('\n');
    if (confirmMultiline && settings_.pasteConfirm &&
        (multiline || !ghostty_paste_is_safe(utf8.constData(),
                                             utf8.size()))) {
        int lines = text.count('\n') + 1;
        auto answer = QMessageBox::question(
            this, QStringLiteral("粘贴确认"),
            QStringLiteral("剪贴板内容共 %1 行，粘贴到终端可能逐行执行。"
                           "确定粘贴？")
                .arg(lines),
            QMessageBox::Yes | QMessageBox::No, QMessageBox::No);
        if (answer != QMessageBox::Yes) return;
    }
    bool bracketed = modeEnabled(2004);
    size_t needed = 0;
    GhosttyResult rc = ghostty_paste_encode(
        utf8.data(), size_t(utf8.size()), bracketed, nullptr, 0, &needed);
    if (rc != GHOSTTY_OUT_OF_SPACE && rc != GHOSTTY_SUCCESS) return;
    QByteArray out(int(needed), '\0');
    size_t written = 0;
    if (ghostty_paste_encode(utf8.data(), size_t(utf8.size()), bracketed,
                             reinterpret_cast<uint8_t *>(out.data()),
                             size_t(out.size()), &written) != GHOSTTY_SUCCESS)
        return;
    out.truncate(int(written));
    if (!out.isEmpty()) {
        scrollToBottom();
        emit inputBytes(out, true);
    }
}

void TerminalWidget::mousePressEvent(QMouseEvent *event) {
    setFocus();
    if (event->button() == Qt::LeftButton &&
        settings_.showScrollbar && event->pos().x() >= width() - 8) {
        QRect thumb = scrollbarThumbRect();
        if (!thumb.isEmpty()) {
            scrollbarDrag_ = true;
            scrollbarGrabOffset_ = thumb.contains(event->pos())
                                      ? scrollbar_logic::grabOffset(
                                          event->pos().y(), thumb.top(),
                                          thumb.height())
                                      : thumb.height() / 2;
            if (!thumb.contains(event->pos()))
                scrollbarScrollTo(event->pos().y(), scrollbarGrabOffset_);
            return;
        }
    }
    // Click outside the selection cancels it (boss rule), even
    // when the click itself is forwarded to a mouse-tracking
    // program; a click inside keeps it (drag/copy workflows).
    if (event->button() == Qt::LeftButton && hasSelection()) {
        GhosttySelection sel{};
        bool contains = false;
        if (ghostty_terminal_get(term_, GHOSTTY_TERMINAL_DATA_SELECTION,
                                 &sel) == GHOSTTY_SUCCESS) {
            QPoint cell = cellAt(event->pos());
            GhosttyPoint point{};
            point.tag = GHOSTTY_POINT_TAG_VIEWPORT;
            point.value.coordinate.x = uint16_t(cell.x());
            point.value.coordinate.y = uint32_t(cell.y());
            ghostty_terminal_selection_contains(term_, &sel, point,
                                                &contains);
        }
        if (!contains) clearSelection();
    }
    bool shift = event->modifiers() & Qt::ShiftModifier;
    bool ctrl = event->modifiers() & Qt::ControlModifier;
    if (event->button() == Qt::LeftButton && ctrl) {
        LinkSpan link = linkAt(event->pos());
        if (link.row >= 0) {
            activateLink(link, shift, event->globalPosition().toPoint());
            return;
        }
    }
    if (event->button() == Qt::RightButton && !mouseTracking()) {
        // Context menu via contextMenuEvent; nothing here.
        return;
    }
    if (mouseTracking() && !shift) {
        // Program wants mouse reports (agent TUIs); Shift forces
        // local selection instead (xterm convention).
        mouseForward_ = true;
        QByteArray out;
        if (encodeMouse(GHOSTTY_MOUSE_ACTION_PRESS,
                        toGhosttyButton(event->button()),
                        event->modifiers(), event->position(), &out))
            emit inputBytes(out);
        return;
    }
    if (event->button() == Qt::LeftButton) {
        selecting_ = true;
        gesturePress(event->pos());
    } else if (event->button() == Qt::MiddleButton &&
               settings_.middleClickPaste) {
        pasteClipboard(); // X11-style middle-click paste
    }
}

void TerminalWidget::mouseDoubleClickEvent(QMouseEvent *event) {
    // The gesture state machine counts repeat presses itself
    // (double = word, triple = line); Qt's double-click event is
    // just another press for it. Forwarding to the program when
    // mouse reporting is on keeps TUI double-clicks working.
    mousePressEvent(event);
}

void TerminalWidget::mouseMoveEvent(QMouseEvent *event) {
    if (scrollbarDrag_) {
        scrollbarScrollTo(event->pos().y(), scrollbarGrabOffset_);
        return;
    }
    ctrlHeld_ = event->modifiers() & Qt::ControlModifier;
    if (mouseForward_) {
        int button = 0;
        if (event->buttons() & Qt::LeftButton)
            button = GHOSTTY_MOUSE_BUTTON_LEFT;
        else if (event->buttons() & Qt::RightButton)
            button = GHOSTTY_MOUSE_BUTTON_RIGHT;
        else if (event->buttons() & Qt::MiddleButton)
            button = GHOSTTY_MOUSE_BUTTON_MIDDLE;
        QByteArray out;
        if (encodeMouse(GHOSTTY_MOUSE_ACTION_MOTION, button,
                        event->modifiers(), event->position(), &out))
            emit inputBytes(out);
        return;
    }
    if (selecting_) {
        gestureDrag(event->pos());
        return;
    }
    updateHover(event->pos(), event->modifiers());
}

void TerminalWidget::mouseReleaseEvent(QMouseEvent *event) {
    if (scrollbarDrag_) {
        scrollbarDrag_ = false;
        scrollbarGrabOffset_ = -1;
        update();
        return;
    }
    if (mouseForward_) {
        QByteArray out;
        if (encodeMouse(GHOSTTY_MOUSE_ACTION_RELEASE,
                        toGhosttyButton(event->button()),
                        event->modifiers(), event->position(), &out))
            emit inputBytes(out);
        if (QApplication::mouseButtons() == Qt::NoButton)
            mouseForward_ = false;
        return;
    }
    if (selecting_ && event->button() == Qt::LeftButton) {
        selecting_ = false;
        gestureRelease(event->pos());
        if (autoCopy_) copySelection();
    }
}

void TerminalWidget::leaveEvent(QEvent *) {
    hoverLink_ = LinkSpan();
    setToolTip(QString());
    unsetCursor();
    update();
}

void TerminalWidget::contextMenuEvent(QContextMenuEvent *event) {
    if (mouseTracking() &&
        !(QApplication::keyboardModifiers() & Qt::ShiftModifier))
        return; // right-click belongs to the program
    QMenu menu(this);
    LinkSpan link = linkAt(event->pos());
    if (link.row >= 0) {
        QPoint globalPos = event->globalPos();
        if (link.isPath()) {
            QString local = resolveLocalPath(link.path);
            bool exists = !local.isEmpty() && QFileInfo::exists(local);
            QAction *open = menu.addAction(
                exists ? QStringLiteral("打开文件")
                       : QStringLiteral("复制路径（远程/不存在）"));
            connect(open, &QAction::triggered, this,
                    [this, link, globalPos] {
                        activateLink(link, false, globalPos);
                    });
            if (exists && !QFileInfo(local).isDir()) {
                QAction *reveal =
                    menu.addAction(QStringLiteral("在资源管理器中显示"));
                connect(reveal, &QAction::triggered, this,
                        [this, link, globalPos] {
                            activateLink(link, true, globalPos);
                        });
            }
            QAction *copyPath = menu.addAction(QStringLiteral("复制路径"));
            connect(copyPath, &QAction::triggered, this, [link] {
                QGuiApplication::clipboard()->setText(link.path);
            });
        } else {
            QAction *open = menu.addAction(QStringLiteral("打开链接"));
            connect(open, &QAction::triggered, this, [link] {
                QDesktopServices::openUrl(QUrl(link.url));
            });
            QAction *copyUrl = menu.addAction(QStringLiteral("复制链接"));
            connect(copyUrl, &QAction::triggered, this, [link] {
                QGuiApplication::clipboard()->setText(link.url);
            });
        }
        menu.addSeparator();
    }
    QAction *copy = menu.addAction(QStringLiteral("复制\tCtrl+Shift+C"));
    copy->setEnabled(hasSelection());
    connect(copy, &QAction::triggered, this,
            &TerminalWidget::copySelection);
    QAction *paste = menu.addAction(QStringLiteral("粘贴\tCtrl+V"));
    const QMimeData *clipMime = QGuiApplication::clipboard()->mimeData();
    paste->setEnabled(!QGuiApplication::clipboard()->text().isEmpty() ||
                      (clipMime && clipMime->hasUrls()));
    connect(paste, &QAction::triggered, this,
            &TerminalWidget::pasteClipboard);
    QAction *selectAll = menu.addAction(QStringLiteral("全选\tCtrl+Shift+A"));
    connect(selectAll, &QAction::triggered, this, [this] {
        GhosttySelection sel{};
        if (ghostty_terminal_select_all(term_, &sel) == GHOSTTY_SUCCESS) {
            ghostty_terminal_set(term_, GHOSTTY_TERMINAL_OPT_SELECTION, &sel);
            invalidateFrameCache(); // selection change: full paint
            update();
        }
    });
    QAction *find = menu.addAction(QStringLiteral("查找\tCtrl+Shift+F"));
    connect(find, &QAction::triggered, this, &TerminalWidget::openFind);
    menu.exec(event->globalPos());
}

void TerminalWidget::wheelEvent(QWheelEvent *event) {
    // One notch (120) = 3 lines; carry sub-notch deltas (trackpads).
    int delta = event->angleDelta().y();
    if (delta == 0) delta = event->pixelDelta().y() * 2;
    if (delta == 0) { event->ignore(); return; }
    wheelAccum_ += delta;
    int lines = wheelAccum_ / 40;
    if (lines == 0) { event->accept(); return; }
    wheelAccum_ -= lines * 40;
    lines = qBound(-30, lines, 30);
    bool up = lines > 0;
    int count = qAbs(lines);
    bool shift = event->modifiers() & Qt::ShiftModifier;
    if (!shift && mouseTracking()) {
        // Agent TUIs scroll themselves: forward wheel as mouse
        // button 4/5 press+release through the library encoder
        // (SGR/X10/UTF8/URxvt/SGR-Pixels per program modes).
        QByteArray out, chunk;
        int button = up ? GHOSTTY_MOUSE_BUTTON_FOUR
                        : GHOSTTY_MOUSE_BUTTON_FIVE;
        for (int i = 0; i < count; ++i) {
            if (encodeMouse(GHOSTTY_MOUSE_ACTION_PRESS, button,
                            event->modifiers(), event->position(), &chunk))
                out += chunk;
            if (encodeMouse(GHOSTTY_MOUSE_ACTION_RELEASE, button,
                            event->modifiers(), event->position(), &chunk))
                out += chunk;
        }
        if (!out.isEmpty()) emit inputBytes(out);
    } else if (!shift && altScreen()) {
        // Alt screen without mouse reporting: arrow keys
        // (alternate scroll, as before libghostty-vt).
        QByteArray out;
        for (int i = 0; i < count; ++i) {
            QKeyEvent key(QEvent::KeyPress,
                          up ? Qt::Key_Up : Qt::Key_Down, Qt::NoModifier);
            QByteArray chunk;
            if (encodeKey(&key, false, &chunk)) out += chunk;
        }
        if (!out.isEmpty()) emit inputBytes(out);
    } else {
        // Normal screen (or Shift override): local scrollback.
        GhosttyTerminalScrollViewport v{};
        v.tag = GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA;
        v.value.delta = -lines;
        ghostty_terminal_scroll_viewport(term_, v);
        invalidateFrameCache(); // scroll: full paint
        update();
    }
    event->accept();
}

// --- Links -----------------------------------------------------------
// Row text in viewport coordinates. colOfChar[i] is the starting
// column of the i-th QChar (wide glyphs occupy two columns, spacer
// cells contribute no char), so URL char ranges map back to cells.
QString TerminalWidget::rowText(int viewportRow,
                                QVector<int> *colOfChar) const {
    QString text;
    if (colOfChar) colOfChar->clear();
    for (int x = 0; x < cols_; ++x) {
        GhosttyPoint point{};
        point.tag = GHOSTTY_POINT_TAG_VIEWPORT;
        point.value.coordinate.x = uint16_t(x);
        point.value.coordinate.y = uint32_t(viewportRow);
        GhosttyGridRef ref{};
        if (ghostty_terminal_grid_ref(term_, point, &ref) != GHOSTTY_SUCCESS)
            break;
        GhosttyCell cell = 0;
        ghostty_grid_ref_cell(&ref, &cell);
        GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
        ghostty_cell_get(cell, GHOSTTY_CELL_DATA_WIDE, &wide);
        if (wide == GHOSTTY_CELL_WIDE_SPACER_TAIL ||
            wide == GHOSTTY_CELL_WIDE_SPACER_HEAD)
            continue;
        uint32_t buf[16];
        size_t written = 0;
        QString grapheme = QStringLiteral(" ");
        if (ghostty_grid_ref_graphemes(&ref, buf, 16, &written) ==
                GHOSTTY_SUCCESS &&
            written > 0) {
            grapheme.clear();
            for (size_t i = 0; i < written; ++i)
                grapheme += QString::fromUcs4(reinterpret_cast<const char32_t *>(&buf[i]), 1);
        }
        for (int i = 0; i < grapheme.size(); ++i)
            if (colOfChar) colOfChar->append(x);
        text += grapheme;
    }
    return text;
}

TerminalWidget::LinkSpan TerminalWidget::linkAt(const QPoint &pos) const {
    LinkSpan out;
    QPoint cell = cellAt(pos);
    // OSC 8 hyperlink on this cell wins; expand to the full run of
    // cells sharing the same URI on this row.
    GhosttyGridRef ref{};
    if (gridRefAt(pos, &ref)) {
        uint8_t buf[2048];
        size_t written = 0;
        if (ghostty_grid_ref_hyperlink_uri(&ref, buf, sizeof(buf),
                                           &written) == GHOSTTY_SUCCESS &&
            written > 0) {
            QString uri = QString::fromUtf8(
                reinterpret_cast<const char *>(buf), int(written));
            int start = cell.x(), end = cell.x() + 1;
            auto uriAt = [&](int x) {
                GhosttyPoint point{};
                point.tag = GHOSTTY_POINT_TAG_VIEWPORT;
                point.value.coordinate.x = uint16_t(x);
                point.value.coordinate.y = uint32_t(cell.y());
                GhosttyGridRef r{};
                if (ghostty_terminal_grid_ref(term_, point, &r) !=
                    GHOSTTY_SUCCESS)
                    return QString();
                uint8_t b[2048];
                size_t w = 0;
                if (ghostty_grid_ref_hyperlink_uri(&r, b, sizeof(b), &w) !=
                        GHOSTTY_SUCCESS ||
                    w == 0)
                    return QString();
                return QString::fromUtf8(reinterpret_cast<const char *>(b),
                                         int(w));
            };
            while (start > 0 && uriAt(start - 1) == uri) --start;
            while (end < cols_ && uriAt(end) == uri) ++end;
            out.row = cell.y();
            out.startCol = start;
            out.endCol = end;
            out.url = uri;
            return out;
        }
    }
    // Plain-text URL detection over the row.
    QVector<int> colOfChar;
    QString text = rowText(cell.y(), &colOfChar);
    int charPos = -1;
    for (int i = 0; i < colOfChar.size(); ++i)
        if (colOfChar[i] == cell.x() ||
            (colOfChar[i] < cell.x() &&
             (i + 1 >= colOfChar.size() || colOfChar[i + 1] > cell.x())))
            charPos = i;
    if (charPos < 0) return out;
    urldetect::Match m = urldetect::urlAt(text, charPos);
    if (m.start >= 0) {
        out.row = cell.y();
        out.startCol = colOfChar[m.start];
        out.endCol = m.end < colOfChar.size() ? colOfChar[m.end] : cols_;
        out.url = m.url;
        return out;
    }
    // Plain-text file path (Windows/UNC/Unix/relative).
    pathdetect::Match pm = pathdetect::pathAt(text, charPos);
    if (pm.start < 0) return out;
    out.row = cell.y();
    out.startCol = colOfChar[pm.start];
    out.endCol = pm.end < colOfChar.size() ? colOfChar[pm.end] : cols_;
    out.path = pm.path;
    return out;
}

void TerminalWidget::updateHover(const QPoint &pos,
                                 Qt::KeyboardModifiers mods) {
    ctrlHeld_ = mods & Qt::ControlModifier;
    LinkSpan link = linkAt(pos);
    bool changed = link.row != hoverLink_.row ||
                   link.startCol != hoverLink_.startCol ||
                   link.endCol != hoverLink_.endCol ||
                   link.url != hoverLink_.url ||
                   link.path != hoverLink_.path;
    hoverLink_ = link;
    if (changed) {
        QString tip;
        if (link.isPath()) {
            QString local = resolveLocalPath(link.path);
            if (!local.isEmpty() && QFileInfo::exists(local))
                tip = QStringLiteral("Ctrl+点击打开 · "
                                     "Ctrl+Shift+点击在资源管理器中显示\n") +
                      link.path;
            else if (localHost_)
                tip = QStringLiteral("本地不存在，Ctrl+点击复制路径\n") +
                      link.path;
            else
                tip = QStringLiteral("远程路径，Ctrl+点击复制\n") +
                      link.path;
        } else if (link.row >= 0) {
            tip = QStringLiteral("Ctrl+点击打开\n") + link.url;
        }
        setToolTip(tip);
    }
    if (link.row >= 0 && ctrlHeld_)
        setCursor(Qt::PointingHandCursor);
    else if (link.row >= 0)
        setCursor(Qt::IBeamCursor);
    else
        unsetCursor();
    if (changed) update();
}

// --- Find bar --------------------------------------------------------
void TerminalWidget::restyleFindBar() {
    if (!findBar_) return;
    const bool dark = palette_.valid && palette_.isDark();
    findBar_->setStyleSheet(
        dark ? QStringLiteral(
                   "#findBar{background:#3a3d45;border:1px solid "
                   "#555861;border-radius:0;color:#dcdfe4;}"
                   "QLineEdit{border:none;background:transparent;color:#dcdfe4;}"
                   "QToolButton{border:none;padding:2px 6px;color:#dcdfe4;}"
                   "QToolButton:hover{background:#4b4f59;}")
             : QStringLiteral(
                   "#findBar{background:#fffdfa;border:1px solid "
                   "#dfdad9;border-radius:0;}"
                   "QLineEdit{border:none;background:transparent;}"
                   "QToolButton{border:none;padding:2px 6px;}"
                   "QToolButton:hover{background:#f2e9e1;}"));
}
void TerminalWidget::buildFindBar() {
    findBar_ = new QWidget(this);
    findBar_->setObjectName(QStringLiteral("findBar"));
    restyleFindBar();
    auto *layout = new QHBoxLayout(findBar_);
    layout->setContentsMargins(8, 4, 4, 4);
    layout->setSpacing(4);
    findEdit_ = new QLineEdit(findBar_);
    findEdit_->setPlaceholderText(QStringLiteral("查找"));
    findEdit_->setMinimumWidth(180);
    findCount_ = new QLabel(findBar_);
    findCount_->setMinimumWidth(64);
    findCount_->setAlignment(Qt::AlignCenter);
    auto *prev = new QToolButton(findBar_);
    prev->setText(QStringLiteral("↑"));
    prev->setToolTip(QStringLiteral("更旧的匹配 (Enter)"));
    auto *next = new QToolButton(findBar_);
    next->setText(QStringLiteral("↓"));
    next->setToolTip(QStringLiteral("更新的匹配 (Shift+Enter)"));
    auto *close = new QToolButton(findBar_);
    close->setText(QStringLiteral("✕"));
    close->setToolTip(QStringLiteral("关闭 (Esc)"));
    layout->addWidget(findEdit_);
    layout->addWidget(findCount_);
    layout->addWidget(prev);
    layout->addWidget(next);
    layout->addWidget(close);
    findBar_->hide();
    findEdit_->installEventFilter(this);
    connect(findEdit_, &QLineEdit::textChanged, this,
            [this] { runSearch(true); });
    connect(prev, &QToolButton::clicked, this, [this] { searchStep(true); });
    connect(next, &QToolButton::clicked, this, [this] { searchStep(false); });
    connect(close, &QToolButton::clicked, this, &TerminalWidget::closeFind);
}

bool TerminalWidget::eventFilter(QObject *watched, QEvent *event) {
    if (watched == findEdit_ && event->type() == QEvent::KeyPress) {
        auto *key = static_cast<QKeyEvent *>(event);
        if (key->key() == Qt::Key_Escape) { closeFind(); return true; }
        if (key->key() == Qt::Key_Return || key->key() == Qt::Key_Enter) {
            searchStep(!(key->modifiers() & Qt::ShiftModifier));
            return true;
        }
        if ((key->modifiers() & Qt::ControlModifier) &&
            (key->modifiers() & Qt::ShiftModifier) &&
            key->key() == Qt::Key_F) {
            findEdit_->selectAll();
            return true;
        }
    }
    return QWidget::eventFilter(watched, event);
}

void TerminalWidget::openFind() {
    if (!search_)
        ghostty_search_new(nullptr, &search_, term_);
    findOpen_ = true;
    findBar_->show();
    syncGridToWidget();
    findEdit_->setFocus();
    findEdit_->selectAll();
    runSearch(true);
}

void TerminalWidget::closeFind() {
    findOpen_ = false;
    findBar_->hide();
    if (search_) ghostty_search_set(search_, GHOSTTY_SEARCH_OPT_NEEDLE,
                                    nullptr);
    setFocus();
    update();
}

void TerminalWidget::runSearch(bool selectFirst) {
    if (!search_) return;
    QByteArray needle = findEdit_->text().toUtf8();
    GhosttyString str{reinterpret_cast<const uint8_t *>(needle.constData()),
                      size_t(needle.size())};
    ghostty_search_set(search_, GHOSTTY_SEARCH_OPT_NEEDLE,
                       needle.isEmpty() ? nullptr : &str);
    ghostty_search_run(search_);
    if (selectFirst && !needle.isEmpty())
        ghostty_search_select_next(search_);
    refreshSearchMatches();
    invalidateFrameCache(); // selection may scroll: full paint
    update();
}

void TerminalWidget::searchStep(bool next) {
    if (!search_) return;
    ghostty_search_run(search_);
    if (next)
        ghostty_search_select_next(search_);
    else
        ghostty_search_select_prev(search_);
    refreshSearchMatches();
    invalidateFrameCache(); // selection may scroll: full paint
    update();
}

// After terminal writes the search must be re-fed; run() does the
// whole feed+tick cycle. This also refreshes the "k / n" label.
// Matches are ordered newest-first by the library, so select_next
// walks toward older matches (up the scrollback) like a find bar.
void TerminalWidget::refreshSearchMatches() {
    if (!search_ || !findOpen_) return;
    ghostty_search_run(search_);
    size_t total = 0, index = 0;
    ghostty_search_get(search_, GHOSTTY_SEARCH_DATA_TOTAL_MATCHES, &total);
    bool hasIndex = ghostty_search_get(
                        search_, GHOSTTY_SEARCH_DATA_SELECTED_INDEX,
                        &index) == GHOSTTY_SUCCESS;
    if (findEdit_->text().isEmpty())
        findCount_->clear();
    else if (total == 0)
        findCount_->setText(QStringLiteral("无结果"));
    else
        findCount_->setText(QStringLiteral("%1 / %2")
                                .arg(hasIndex ? index + 1 : 0)
                                .arg(total));
}

QVector<QRect> TerminalWidget::searchHighlightRects(bool *selectedOut,
                                                    QRect *selectedRect) const {
    QVector<QRect> out;
    *selectedOut = false;
    if (!search_) return out;
    auto toRect = [this](const GhosttySelection &sel, QRect *rect) {
        GhosttyPointCoordinate start{}, end{};
        if (ghostty_terminal_point_from_grid_ref(
                term_, &sel.start, GHOSTTY_POINT_TAG_VIEWPORT, &start) !=
                GHOSTTY_SUCCESS ||
            ghostty_terminal_point_from_grid_ref(
                term_, &sel.end, GHOSTTY_POINT_TAG_VIEWPORT, &end) !=
                GHOSTTY_SUCCESS)
            return false;
        if (int(start.y) >= rows_ || int(end.y) >= rows_) return false;
        if (start.y == end.y) {
            *rect = cellRectPx(int(start.x), int(start.y),
                               int(end.x) - int(start.x) + 1);
        } else {
            // Multi-row match: highlight from start to row end plus
            // full middle rows and the last row prefix, as one
            // bounding rect per row would need a list; use the
            // start-row segment (matches rarely span rows).
            *rect = cellRectPx(int(start.x), int(start.y),
                               cols_ - int(start.x));
        }
        return true;
    };
    GhosttySelectionBuffer buf{nullptr, 0, 0};
    ghostty_search_get(search_, GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES, &buf);
    QVector<GhosttySelection> matches(int(buf.len));
    if (!matches.isEmpty()) {
        buf.ptr = matches.data();
        buf.cap = size_t(matches.size());
        if (ghostty_search_get(search_,
                               GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES,
                               &buf) == GHOSTTY_SUCCESS) {
            for (size_t i = 0; i < buf.len && i < size_t(matches.size());
                 ++i) {
                QRect r;
                if (toRect(matches[int(i)], &r)) out.append(r);
            }
        }
    }
    GhosttySelection selected{};
    if (ghostty_search_get(search_, GHOSTTY_SEARCH_DATA_SELECTED_MATCH,
                           &selected) == GHOSTTY_SUCCESS)
        *selectedOut = toRect(selected, selectedRect);
    return out;
}
