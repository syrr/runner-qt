// FramelessWin.h - reusable frameless top-level window plumbing for Qt.
// Drop this single header into any project; two calls per window:
//
//   // ctor of your top-level widget:
//   frameless::apply(this);
//
//   // forward the one Qt virtual (Qt5: long*, Qt6: qintptr* - both work):
//   bool W::nativeEvent(const QByteArray& t, void* m, long* r) override
//   {
//       return frameless::nativeEvent(this, t, m, r,
//           [this](const QPoint& pos) { return myCaptionZone(pos); });
//   }
//
// myCaptionZone decides which local points are the caption band (return
// Zone::Caption there, Zone::Client over interactive children so their
// clicks still land; edges always resize).
//
//   // optional: a fixed-size frameless window - just use plain Qt:
//   setFixedSize(480, 320);   // resize hit zones are skipped automatically
//
// Ready-made chrome (same plumbing, single implementation, both platforms):
//   frameless::Dialog        - Win10-metric title bar + close button;
//                              contentLayout(); height via ctor (default 32)
//   frameless::MainWindow    - Win10-metric bar with app icon, title and
//                              min/max/close; contentLayout(); height via
//                              ctor (default 32). setTitleIcon(QIcon())
//                              hides the stock logo for custom chrome.
//
// Platform behavior:
//   Win8/10/11 - frameless via WM_NCCALCSIZE=0 with native snap (drag-to-
//                edge, Win+arrows), double-click maximize and the DWM drop
//                shadow (1px glass frame) kept. Caller window hints
//                (always-on-top, ...) are preserved; Qt::Dialog windows
//                keep their flags (top-level with owner).
//   Win7       - same, plus: DWM NC rendering disabled, classic "UAH" frame
//                messages blocked and a square window region pinned - the
//                native glass frame/caption buttons never leak through
//                (Basic theme/RDP included). No DWM shadow on Win7; draw
//                your own outline if the silhouette needs one.
//   other OS   - no-ops; windows keep their native decorations.
//
// Requirements: Qt >= 5.10 (QOperatingSystemVersion); MSVC auto-links
// dwmapi (MinGW: add -ldwmapi). Single top-level window per apply() call.
//
// Technique (Chatterino/Chromium): the window KEEPS the native caption/
// thickframe/maximizebox styles - so snap (drag-to-edge + Win+arrows),
// double-click maximize and aero shake all survive - while WM_NCCALCSIZE
// returns 0 so no frame is ever reserved. A 1px glass frame re-enables
// the DWM drop shadow that NCCALCSIZE=0 otherwise swallows (verified on
// Win10 19045). Win7's DWM would keep painting its native glass frame
// and caption buttons over the client (fully visible on focus loss), so
// there DWM non-client rendering is disabled instead (no shadow, but no
// ghost frame). WM_NCHITTEST stays ours: an 8px border resizes, the
// caller-decided caption band returns HTCAPTION (native drag/snap), the
// rest is client.
//
//   // optional: a fixed-size frameless window - just use plain Qt:
//   setFixedSize(480, 320);   // nativeEvent skips resize zones for it
//
// ponytail ceilings: frame metrics come from the primary monitor
// (per-monitor DPI not special-cased); Win11 corner rounding left at the
// system default; single top-level window per call site.
#pragma once

#include <functional>

#include <QDialog>
#include <QEvent>
#include <QGuiApplication>
#include <QHBoxLayout>
#include <QLabel>
#include <QMainWindow>
#include <QOperatingSystemVersion>
#include <QPainter>
#include <QPoint>
#include <QStyle>
#include <QSvgRenderer>
#include <QScrollBar>
#include <QToolButton>
#include <QVBoxLayout>
#include <QWidget>

#include "Theme.h"  // glyph strokes come from the token table
#include "dpi_logic.h"

namespace frameless
{
// Win7's DWM keeps compositing the native glass frame + caption buttons for
// any window that keeps WS_CAPTION (fully visible on focus loss), which
// NCCALCSIZE=0 cannot suppress. Win8+ DWM doesn't, and needs the 1px glass
// trick for the drop shadow instead.
#ifdef _WIN32
inline bool needsWin7FrameWorkaround()
{
    static const bool win7 = QOperatingSystemVersion::current()
        <= QOperatingSystemVersion::Windows7;
    return win7;
}
#endif
}

#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <dwmapi.h>
#include <windowsx.h>  // GET_X_LPARAM / GET_Y_LPARAM
#pragma comment(lib, "dwmapi.lib")

namespace frameless
{
inline constexpr int kResizeBorder = 8;  // px hit zone for edge resize

enum class Zone
{
    Client,   // clicks land on widgets
    Caption,  // HTCAPTION: native drag, double-click maximize, snap
};

// Flags only; call once in the ctor. The 1px glass frame is applied
// lazily in nativeEvent (first WM_NCCALCSIZE) - forcing winId() here would
// create the native window too early: for a parented QDialog that happens
// before the transient-parent linkage exists, and Windows then creates a
// full-size WS_CHILD of the parent instead of a popup. That stray child
// swallows all mouse input over the parent (dead drag/resize) until the
// process exits.
inline void apply(QWidget* window)
{
    if (window->windowType() != Qt::Dialog)
        // Replace only the window-type bits, keep caller hints (always-on-top,
        // fixed-size, ...); a plain reset would silently strip them.
        window->setWindowFlags((window->windowFlags() & ~Qt::WindowType_Mask)
                               | Qt::Window);
}

// Returns true when the message was consumed. zoneAt decides which local
// points belong to the caption band (return Zone::Caption for interactive
// children so their clicks still land). Result is deduced: Qt5 passes
// long*, Qt6 qintptr* - no caller difference.
template <typename Result>
inline bool nativeEvent(QWidget* window, const QByteArray& eventType,
                        void* message, Result* result,
                        const std::function<Zone(const QPoint&)>& zoneAt)
{
    if (eventType != "windows_generic_MSG")
        return false;
    const MSG* msg = static_cast<const MSG*>(message);
    // Win7: no DWM frame compositing and no classic NC painting at all -
    // both would draw the native frame (glass border + caption buttons)
    // over the client that NCCALCSIZE=0 handed us. Cost: no DWM shadow.
    if (needsWin7FrameWorkaround())
    {
        if (msg->message == WM_NCPAINT)
        {
            *result = 0;
            return true;
        }
        if (msg->message == WM_NCACTIVATE)
        {
            *result = TRUE;
            return true;
        }
        // No-composition path (Basic theme / RDP): the classic "UAH" frame
        // messages paint the native caption + buttons over the client.
        // Blocking them is what Chromium does; styles (and thus snap) stay.
        if (msg->message == 0x00AE /* WM_NCUAHDRAWCAPTION */
            || msg->message == 0x00AF /* WM_NCUAHDRAWFRAME */)
        {
            *result = 0;
            return true;
        }
        // DWM keeps rounding the window silhouette even with NC rendering
        // disabled; pin an explicit rectangular region (no shadow on this
        // path anyway, so nothing is lost).
        if (msg->message == WM_SIZE)
        {
            RECT rc;
            GetClientRect(msg->hwnd, &rc);
            HRGN rgn = CreateRectRgn(0, 0, rc.right, rc.bottom);
            if (!SetWindowRgn(msg->hwnd, rgn, FALSE))
                DeleteObject(rgn);  // on success the system owns the region
        }
    }
    if (msg->message == WM_NCCALCSIZE && msg->wParam)
    {
        if (needsWin7FrameWorkaround())
        {
            DWMNCRENDERINGPOLICY policy = DWMNCRP_DISABLED;
            DwmSetWindowAttribute(msg->hwnd, DWMWA_NCRENDERING_POLICY,
                                  &policy, sizeof(policy));
        }
        else
        {
            // First message means the real native window exists: buy back the
            // DWM drop shadow that returning 0 below would otherwise swallow.
            // (Idempotent and cheap - called on every recalc.)
            MARGINS glass = {0, 0, 0, 1};
            DwmExtendFrameIntoClientArea(msg->hwnd, &glass);
        }
        // Client area = whole window (no native frame reserved). When
        // maximized the system inflates the rect by the frame thickness;
        // clip it back or content bleeds off screen on every side.
        auto* params = reinterpret_cast<NCCALCSIZE_PARAMS*>(msg->lParam);
        if (IsZoomed(msg->hwnd))
        {
            // Physical pixels here (NCCALCSIZE rect): metrics must
            // be for this window's DPI, not the primary monitor's.
            const UINT dpi = GetDpiForWindow(msg->hwnd);
            const LONG frame = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            params->rgrc[0].left += frame;
            params->rgrc[0].top += frame;
            params->rgrc[0].right -= frame;
            params->rgrc[0].bottom -= frame;
        }
        *result = 0;
        return true;
    }
    if (msg->message == WM_NCHITTEST)
    {
        // Hit-test the queried point (lParam), not the live cursor: real
        // mouse input passes the same coordinates, synthetic queries
        // (automation, accessibility) stay correct too.
        // lParam is physical pixels, Qt geometry logical: convert
        // via the physical window origin / DPR (150% otherwise
        // puts the right resize zone at ~66% width and misses
        // the caption band - boss 2027-01-01).
        RECT winRect{};
        GetWindowRect(msg->hwnd, &winRect);
        const dpi_logic::Point lp = dpi_logic::logicalLocalPoint(
            {GET_X_LPARAM(msg->lParam), GET_Y_LPARAM(msg->lParam)},
            {static_cast<int>(winRect.left), static_cast<int>(winRect.top)},
            window->devicePixelRatioF());
        const QPoint pos(lp.x, lp.y);
        // A scrollbar under the cursor wins over the edge resize zone
        // (user report 2026-12-10): the deck's 10px scrollbar sat inside
        // the 8px edge band, so 80% of its width drag-resized the WINDOW
        // instead of scrolling. Only inert surfaces (canvas, margins)
        // keep resizing from the edge - interactive children stay theirs.
        const bool onScrollBar = [window, &pos]() {
            QWidget* deepest = window->childAt(pos);
            while (deepest != nullptr)
            {
                if (qobject_cast<const QScrollBar*>(deepest) != nullptr)
                {
                    return true;
                }
                deepest = deepest->parentWidget();
            }
            return false;
        }();
        const bool x1 = pos.x() < kResizeBorder;
        const bool x2 = !onScrollBar && pos.x() >= window->width() - kResizeBorder;
        const bool y1 = pos.y() < kResizeBorder;
        const bool y2 = pos.y() >= window->height() - kResizeBorder;
        // Fixed-size windows (QWidget::setFixedSize) get no resize zones:
        // min == max means every drag would be clamped right back anyway.
        const bool fixedSize = window->minimumSize() == window->maximumSize();
        if (!window->isMaximized() && !fixedSize)
        {
            if (x1 && y1) { *result = HTTOPLEFT; return true; }
            if (x2 && y1) { *result = HTTOPRIGHT; return true; }
            if (x1 && y2) { *result = HTBOTTOMLEFT; return true; }
            if (x2 && y2) { *result = HTBOTTOMRIGHT; return true; }
            if (x1) { *result = HTLEFT; return true; }
            if (x2) { *result = HTRIGHT; return true; }
            if (y1) { *result = HTTOP; return true; }
            if (y2) { *result = HTBOTTOM; return true; }
        }
        if (zoneAt && zoneAt(pos) == Zone::Caption)
        {
            *result = HTCAPTION;
            return true;
        }
        // Never fall through to DefWindowProc: the window keeps WS_CAPTION
        // for snap, and DefWindowProc would answer HTCLOSE/HTMINBUTTON/...
        // over the top-right corner - on Win7 DWM then paints the native
        // caption buttons (ghost buttons over the custom ones) on hover.
        *result = HTCLIENT;
        return true;
    }
    return false;
}

}  // namespace frameless
#else
// other OS: no-op - native decorations stay, call sites compile as-is.
namespace frameless
{
enum class Zone { Client, Caption };
inline bool needsWin7FrameWorkaround() { return false; }
inline void apply(QWidget*) {}
template <typename Result>
inline bool nativeEvent(QWidget*, const QByteArray&, void*, Result*,
                        const std::function<Zone(const QPoint&)>&)
{
    return false;
}
}  // namespace frameless
#endif  // _WIN32

// Convenience dialog (both platforms, single implementation on top of the
// platform functions above): draggable title bar with a close button; add
// content through contentLayout(). Restyle via the accessors - object names
// "framelessTitleBar"/"framelessCloseButton" are QSS hooks (rename to your
// app's names to reuse its stylesheet). Non-Windows hides the bar (native
// decorations provide title + close). Win7 paints the outline ring set via
// setOutlineColor into the reserved 1px band.
namespace frameless
{
// Same Lucide X the main window's caption close uses (SVG-rendered,
// stroke 1.5 on the 24-grid, round caps). Rendered at a FIXED 2x like
// theme::renderLucide - the oversized raster stays crisp on 125/150%
// screens. QSvgRenderer keeps this header Qt-only - no Theme dependency.
// Local addition (AtomDataAssistant): caption maximize/restore glyph in
// the same family (lucide square / copy, stroke 1.5, fixed 2x raster).
inline QPixmap framelessMaxGlyph(bool maximized, const QColor& color, int logical, qreal dpr)
{
    const QString body = maximized
        ? QStringLiteral(
              "<rect width=\"14\" height=\"14\" x=\"8\" y=\"8\" rx=\"1\"/>"
              "<path d=\"M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2\"/>")
        : QStringLiteral("<rect x=\"5\" y=\"5\" width=\"14\" height=\"14\" rx=\"1\"/>");
    const QString svg = QStringLiteral(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" "
        "stroke=\"%1\" stroke-width=\"1.5\" stroke-linecap=\"round\" "
        "stroke-linejoin=\"round\">%2</svg>")
        .arg(color.name(), body);
    QSvgRenderer renderer(svg.toUtf8());
    QPixmap pm(qRound(logical * dpr), qRound(logical * dpr));
    pm.setDevicePixelRatio(dpr);
    pm.fill(Qt::transparent);
    QPainter p(&pm);
    p.setRenderHint(QPainter::Antialiasing);
    renderer.render(&p, QRectF(0, 0, logical, logical));
    return pm;
}

inline QPixmap framelessCloseGlyph(const QColor& color, int logical, qreal dpr)
{
    const QString svg = QStringLiteral(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" "
        "stroke=\"%1\" stroke-width=\"1.5\" stroke-linecap=\"round\" "
        "stroke-linejoin=\"round\">"
        "<path d=\"M18 6 6 18\"/><path d=\"M6 6l12 12\"/></svg>")
        .arg(color.name());
    QSvgRenderer renderer(svg.toUtf8());
    QPixmap pm(qRound(logical * dpr), qRound(logical * dpr));
    pm.setDevicePixelRatio(dpr);
    pm.fill(Qt::transparent);
    QPainter p(&pm);
    p.setRenderHint(QPainter::Antialiasing);
    renderer.render(&p, QRectF(0, 0, logical, logical));
    return pm;
}

// Outline as four filled edge bands drawn in DEVICE pixels.
// Logical 1px bands rasterise unevenly at fractional DPI:
// at 150% 1 logical px = 1.5 physical, so depending on the
// window size parity the bottom band landed on 1 physical px
// while top/left/right got 2 (main window bottom looked
// thinner, boss 2027-01-01; dialog bottom looked thicker
// under the old centred drawRect stroke). Equal physical
// thickness on all four edges: round(dpr) device px.
inline void paintOutlineBand(QWidget* widget, const QColor& color)
{
    QPainter painter(widget);
    painter.resetTransform();
    const int w = painter.device()->width();
    const int h = painter.device()->height();
    const int t = qMax(1, qRound(widget->devicePixelRatioF()));
    painter.fillRect(QRect(0, 0, w, t), color);
    painter.fillRect(QRect(0, h - t, w, t), color);
    painter.fillRect(QRect(0, 0, t, h), color);
    painter.fillRect(QRect(w - t, 0, t, h), color);
}

class Dialog : public QDialog
{
public:
    explicit Dialog(QWidget* parent, const QString& title, int titleBarHeight = 34)
        : QDialog(parent)
    {
        apply(this);
        setWindowTitle(title);
        // Pin the application icon for taskbar/Alt-Tab - dialog windows
        // don't reliably inherit it on every platform.
        if (!QGuiApplication::windowIcon().isNull())
            setWindowIcon(QGuiApplication::windowIcon());

        auto* root = new QVBoxLayout(this);
        root->setContentsMargins(0, 0, 0, 0);
        root->setSpacing(0);
#ifdef _WIN32
        // 1px brand-amber border, matching the main window frame
        // (#d97706); paintEvent draws it into this reserved band.
        root->setContentsMargins(1, 1, 1, 1);
        m_outlineColor = QColor(0xd9, 0x77, 0x06);
#endif

        m_titleBar = new QWidget(this);
        m_titleBar->setObjectName(QStringLiteral("framelessTitleBar"));
        m_titleBar->setFixedHeight(titleBarHeight);
        auto* row = new QHBoxLayout(m_titleBar);
        // Win10 caption metrics: 8px icon inset, 16px icon, 8px to the text.
        row->setContentsMargins(8, 0, 0, 0);
        row->setSpacing(0);
        m_titleLabel = new QLabel(title, m_titleBar);
        row->addWidget(m_titleLabel);
        row->addStretch(1);
        m_closeButton = new QToolButton(m_titleBar);
        m_closeButton->setObjectName(QStringLiteral("framelessCloseButton"));
        // Win10 caption metrics: the close cell spans the full title-bar
        // height and hugs the top-right corner (46x34, matching the main
        // window's caption buttons), so the hover red covers the whole
        // corner cell instead of an icon-sized patch.
        m_closeButton->setFixedSize(46, titleBarHeight);
        // Same glyph family and colors as the main window's caption close
        // (muted gray at rest, white over the red hover wash) - QSS cannot
        // recolor pixmaps, so Enter/Leave swaps the icon (eventFilter).
        m_closeButton->setIcon(QIcon(framelessCloseGlyph(
            QColor(QLatin1String(theme::kColorMutedIcon)), 16, 2.0)));
        m_closeButton->setIconSize(QSize(16, 16));
        m_closeButton->installEventFilter(this);
        m_closeButton->setAutoRaise(true);
        m_closeButton->setFocusPolicy(Qt::NoFocus);
        connect(m_closeButton, &QToolButton::clicked, this, &QDialog::reject);
        row->addWidget(m_closeButton);
        root->addWidget(m_titleBar);

        // Local addition (AtomDataAssistant): mirror the main window's
        // caption - app badge left of the title (40@2x, 20 logical, same
        // raster as the shell's appBadge).
        if (!QGuiApplication::windowIcon().isNull())
            setTitleIcon(QGuiApplication::windowIcon());

        m_contentLayout = new QVBoxLayout;
        m_contentLayout->setContentsMargins(0, 0, 0, 0);
        root->addLayout(m_contentLayout);
#ifndef _WIN32
        m_titleBar->hide();  // native decorations provide title + close
#endif
    }

    QVBoxLayout* contentLayout() const { return m_contentLayout; }
    QWidget* titleBar() const { return m_titleBar; }
    QToolButton* closeButton() const { return m_closeButton; }

    // Local addition (AtomDataAssistant): optional caption maximize button
    // (opt-in via setMaximizable - small fixed dialogs keep the plain
    // close-only bar). Double-clicking the title bar toggles as well.
    void setMaximizable(bool on)
    {
        if (on == (m_maxButton != nullptr))
            return;
        if (on)
        {
            // WS_MAXIMIZEBOX makes DefWindowProc honor double-clicks on the
            // HTCAPTION region (Qt never sees those - they are non-client);
            // set before the first show so the platform window is created
            // with the style.
            setWindowFlag(Qt::WindowMaximizeButtonHint, true);
            m_maxButton = new QToolButton(m_titleBar);
            m_maxButton->setObjectName(QStringLiteral("framelessMaxButton"));
            m_maxButton->setFixedSize(46, m_closeButton->height());
            m_maxButton->setIconSize(QSize(16, 16));
            m_maxButton->setAutoRaise(true);
            m_maxButton->setFocusPolicy(Qt::NoFocus);
            auto* row = static_cast<QHBoxLayout*>(m_titleBar->layout());
            row->insertWidget(row->indexOf(m_closeButton), m_maxButton);
            connect(m_maxButton, &QToolButton::clicked, this, [this]() {
                toggleMaximize();
            });
            updateMaxGlyph();
        }
        else
        {
            m_maxButton->deleteLater();
            m_maxButton = nullptr;
        }
    }

    void toggleMaximize()
    {
        if (isMaximized())
            showNormal();
        else
            showMaximized();
    }
    void setOutlineColor(const QColor& color) { m_outlineColor = color; }

    // Small leading icon in the title bar (brand logo).
    void setTitleIcon(const QIcon& icon)
    {
        if (icon.isNull())
            return;
        QPixmap pixmap = icon.pixmap(QSize(40, 40));
        pixmap.setDevicePixelRatio(2.0);
        if (!m_titleIcon) {
            m_titleIcon = new QLabel(m_titleBar);
            m_titleIcon->setPixmap(pixmap);
            auto* row = static_cast<QHBoxLayout*>(m_titleBar->layout());
            row->insertWidget(0, m_titleIcon);
            row->insertSpacing(1, 8);
        } else {
            m_titleIcon->setPixmap(pixmap);
        }
    }

protected:
#if QT_VERSION >= QT_VERSION_CHECK(6, 0, 0)
    bool nativeEvent(const QByteArray& eventType, void* message, qintptr* result) override
#else
    bool nativeEvent(const QByteArray& eventType, void* message, long* result) override
#endif
    {
        return nativeEventImpl(eventType, message, result);
    }

    // Local addition (AtomDataAssistant): white X while the hover wash is
    // up, mirroring the main window's close button.
    bool eventFilter(QObject* watched, QEvent* event) override
    {
        if (watched == m_closeButton &&
            (event->type() == QEvent::Enter || event->type() == QEvent::Leave))
        {
            const bool hover = event->type() == QEvent::Enter;
            m_closeButton->setIcon(QIcon(framelessCloseGlyph(
                hover ? QColor(QLatin1String(theme::kColorOnPrimary))
                      : QColor(QLatin1String(theme::kColorMutedIcon)),
                16, 2.0)));
        }
        return QDialog::eventFilter(watched, event);
    }

    // Local addition (AtomDataAssistant): keep the bar label in sync with
    // setWindowTitle - dialogs that switch titles after construction rely
    // on it (upstream Dialog only sets the label once in the ctor).
    void changeEvent(QEvent* event) override
    {
        QDialog::changeEvent(event);
        if (event->type() == QEvent::WindowTitleChange && m_titleLabel != nullptr)
            m_titleLabel->setText(windowTitle());
        if (event->type() == QEvent::WindowStateChange)
            updateMaxGlyph();
    }

    void paintEvent(QPaintEvent* event) override
    {
        QDialog::paintEvent(event);
#ifdef _WIN32
        if (m_outlineColor.isValid())
            paintOutlineBand(this, m_outlineColor);
#endif
    }

private:
    template <typename Result>
    bool nativeEventImpl(const QByteArray& eventType, void* message, Result* result)
    {
        return frameless::nativeEvent(this, eventType, message, result,
                                      [this](const QPoint& pos) { return zoneFor(pos); });
    }

    Zone zoneFor(const QPoint& pos) const
    {
        if (!m_titleBar->geometry().contains(pos))
            return Zone::Client;
        if (m_closeButton->geometry().translated(m_titleBar->pos()).contains(pos))
            return Zone::Client;
        if (m_maxButton != nullptr &&
            m_maxButton->geometry().translated(m_titleBar->pos()).contains(pos))
            return Zone::Client;
        return Zone::Caption;
    }

    QWidget* m_titleBar = nullptr;
    QLabel* m_titleLabel = nullptr;
    QLabel* m_titleIcon = nullptr;
    QToolButton* m_closeButton = nullptr;
    QToolButton* m_maxButton = nullptr;  // setMaximizable(true) creates it

    void updateMaxGlyph()
    {
        if (m_maxButton == nullptr)
            return;
        m_maxButton->setIcon(QIcon(framelessMaxGlyph(
            isMaximized(), QColor(QLatin1String(theme::kColorMutedIcon)), 16, 2.0)));
    }
    QVBoxLayout* m_contentLayout = nullptr;
    QColor m_outlineColor;
};

// Convenience frameless main window: Win10-metric title bar (32px default,
// settable) with app icon, title, and min/max/close buttons; add the UI
// through contentLayout() (a QVBoxLayout). Restyle via accessors/object
// names as with Dialog; on non-Windows the bar hides and native
// decorations stay. RdpBox keeps its own tab-bearing bar instead - this
// class is for consumers wanting a ready standard chrome.
class MainWindow : public QMainWindow
{
public:
    explicit MainWindow(int titleBarHeight = 32)
    {
        apply(this);

        auto* root = new QWidget(this);
        auto* rootLayout = new QVBoxLayout(root);
        rootLayout->setContentsMargins(0, 0, 0, 0);
        rootLayout->setSpacing(0);
        if (needsWin7FrameWorkaround())
            rootLayout->setContentsMargins(1, 1, 1, 1);  // outline band
        setCentralWidget(root);

        m_titleBar = new QWidget(root);
        m_titleBar->setObjectName(QStringLiteral("framelessTitleBar"));
        m_titleBar->setFixedHeight(titleBarHeight);
        auto* row = new QHBoxLayout(m_titleBar);
        row->setContentsMargins(8, 0, 0, 0);
        row->setSpacing(0);

        m_titleIcon = new QLabel(m_titleBar);
        m_titleIcon->setPixmap(QGuiApplication::windowIcon().pixmap(16, 16));
        m_titleLabel = new QLabel(m_titleBar);
        row->addWidget(m_titleIcon);
        row->addSpacing(8);
        row->addWidget(m_titleLabel);
        row->addStretch(1);

        const auto makeButton = [this](QStyle::StandardPixmap icon, const char* name) {
            auto* button = new QToolButton(m_titleBar);
            button->setObjectName(QLatin1String(name));
            button->setIcon(style()->standardIcon(icon));
            button->setIconSize(QSize(16, 16));
            button->setAutoRaise(true);
            button->setFocusPolicy(Qt::NoFocus);
            return button;
        };
        m_minimizeButton = makeButton(QStyle::SP_TitleBarMinButton, "framelessMinButton");
        m_maximizeButton = makeButton(QStyle::SP_TitleBarMaxButton, "framelessMaxButton");
        m_closeButton = makeButton(QStyle::SP_TitleBarCloseButton, "framelessCloseButton");
        connect(m_minimizeButton, &QToolButton::clicked, this, &QWidget::showMinimized);
        connect(m_maximizeButton, &QToolButton::clicked, this, &MainWindow::toggleMaximize);
        connect(m_closeButton, &QToolButton::clicked, this, &QWidget::close);
        for (QToolButton* button : {m_minimizeButton, m_maximizeButton, m_closeButton})
            button->setFixedSize(46, titleBarHeight);
        row->addWidget(m_minimizeButton);
        row->addWidget(m_maximizeButton);
        row->addWidget(m_closeButton);
        rootLayout->addWidget(m_titleBar);

        m_contentLayout = new QVBoxLayout;
        m_contentLayout->setContentsMargins(0, 0, 0, 0);
        rootLayout->addLayout(m_contentLayout);
#ifndef _WIN32
        m_titleBar->hide();  // native decorations provide the chrome
#endif
    }

    QVBoxLayout* contentLayout() const { return m_contentLayout; }
    QWidget* titleBar() const { return m_titleBar; }
    QToolButton* minimizeButton() const { return m_minimizeButton; }
    QToolButton* maximizeButton() const { return m_maximizeButton; }
    QToolButton* closeButton() const { return m_closeButton; }
    void setOutlineColor(const QColor& color) { m_outlineColor = color; }

    // 16px leading icon; a null icon hides it (custom logos welcome).
    void setTitleIcon(const QIcon& icon)
    {
        if (icon.isNull()) {
            m_titleIcon->hide();
            return;
        }
        m_titleIcon->show();
        m_titleIcon->setPixmap(icon.pixmap(16, 16));
    }

    // Toggle maximize/restore on the caption button (drag/double-click go
    // through the native HTCAPTION path already).
    void toggleMaximize()
    {
        if (isMaximized())
            showNormal();
        else
            showMaximized();
    }

protected:
#if QT_VERSION >= QT_VERSION_CHECK(6, 0, 0)
    bool nativeEvent(const QByteArray& eventType, void* message, qintptr* result) override
#else
    bool nativeEvent(const QByteArray& eventType, void* message, long* result) override
#endif
    {
        return nativeEventImpl(eventType, message, result);
    }

    void changeEvent(QEvent* event) override
    {
        QMainWindow::changeEvent(event);
        if (event->type() == QEvent::WindowTitleChange)
            m_titleLabel->setText(windowTitle());
        if (event->type() == QEvent::WindowStateChange)
            m_maximizeButton->setIcon(style()->standardIcon(
                isMaximized() ? QStyle::SP_TitleBarNormalButton
                              : QStyle::SP_TitleBarMaxButton));
    }

    void paintEvent(QPaintEvent* event) override
    {
        QMainWindow::paintEvent(event);
#ifdef _WIN32
        if (needsWin7FrameWorkaround() && m_outlineColor.isValid())
            paintOutlineBand(this, m_outlineColor);
#endif
    }

private:
    template <typename Result>
    bool nativeEventImpl(const QByteArray& eventType, void* message, Result* result)
    {
        return frameless::nativeEvent(this, eventType, message, result,
                                      [this](const QPoint& pos) { return zoneFor(pos); });
    }

    Zone zoneFor(const QPoint& pos) const
    {
        if (!m_titleBar->geometry().contains(pos))
            return Zone::Client;
        for (const QToolButton* button : {m_minimizeButton, m_maximizeButton, m_closeButton})
            if (button->geometry().translated(m_titleBar->pos()).contains(pos))
                return Zone::Client;
        return Zone::Caption;
    }

    QWidget* m_titleBar = nullptr;
    QLabel* m_titleIcon = nullptr;
    QLabel* m_titleLabel = nullptr;
    QToolButton* m_minimizeButton = nullptr;
    QToolButton* m_maximizeButton = nullptr;
    QToolButton* m_closeButton = nullptr;
    QVBoxLayout* m_contentLayout = nullptr;
    QColor m_outlineColor;
};
}  // namespace frameless
