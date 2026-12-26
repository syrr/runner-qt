// Titlebar chat tabs (design A): status-coloured type icon
// (agent sparkle / terminal >_) + chat name + node name + close,
// in a horizontally scrolling strip. The + / settings / caption
// buttons live outside this widget and never move. Dragging a tab
// shows an insertion line and reorders on release; middle-click
// closes; right-click asks the owner for a context menu.
//
// Single custom-painted widget, deliberately: the previous
// QScrollArea + child-widget-per-tab strip rendered fine offscreen
// on Linux but showed no tabs at all on the boss's Windows machine
// (v0.11.0/v0.11.1, drag fixed, tabs still invisible) even after
// pinning item/content heights. With no child widgets, no scroll
// area viewport and no layout inside the strip, there is no
// geometry/visibility chain left to collapse: setTabs() stores the
// data and paintEvent draws it. A small diagnostic log (tab count,
// strip geometry, scroll offset) is appended to
// <AppData>/title-tabs.log whenever that signature changes, so if
// tabs ever vanish again the log says whether data, geometry or
// painting is at fault.
#pragma once

#include <QColor>
#include <QDateTime>
#include <QDir>
#include <QFile>
#include <QFontMetrics>
#include <QMouseEvent>
#include <QPainterPath>
#include <QPainter>
#include <QStandardPaths>
#include <QTextStream>
#include <QVector>
#include <QWheelEvent>
#include <QWidget>
#include <functional>
#include <vector>

#include "tab_prefs_logic.h"
#include "ui_theme.h"
#include "title_tabs_logic.h"

// Shared vertical inset for titlebar highlight backgrounds
// (active/hover tab, +/settings/caption buttons): painted bg is
// inset this much top and bottom within the 38px titlebar so
// tabs and top-right buttons share one visual height; hit areas
// stay full height.
inline constexpr int kTitleBarHighlightInset = 4;

struct TitleTabInfo {
    QString title;   // chat name
    QString node;    // node name, smallFont after the title,
                     // coloured per host (design A)
    QColor nodeColor; // host colour for node text; invalid = muted
    QString tooltip;
    QColor color;    // status colour of the type icon
    bool isShell = false; // terminal >_ icon, else agent sparkle
    bool active = false;
    bool bold = false; // unread / needsYou
    bool pinned = false;    // pinned tabs stay left (v0.22.0)
};

class TitleTabBar : public QWidget {
    Q_OBJECT
public:
    std::function<void(int)> activated;
    std::function<void(int)> closeRequested;
    std::function<void(int, int)> moved; // from, to
    std::function<void(int, const QPoint &)> contextMenu;

    explicit TitleTabBar(QWidget *parent = nullptr) : QWidget(parent) {
        setObjectName("titleTabBar");
        setMouseTracking(true);
        setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Fixed);
        setMinimumWidth(0);
    }

    QSize sizeHint() const override {
        return {totalWidth(), 38};
    }
    QSize minimumSizeHint() const override { return {0, 38}; }

    // True when `pos` (this widget's coordinates) is over an
    // actual tab. The empty remainder of the strip is titlebar
    // drag area, not client area: the strip stretches across most
    // of the titlebar, so treating all of it as client made the
    // window undraggable.
    bool isOverTab(const QPoint &pos) const {
        return tabAt(pos) >= 0;
    }

    void setTabs(const QVector<TitleTabInfo> &tabs) {
        tabs_ = tabs;
        widths_.clear();
        for (const auto &info : tabs_)
            widths_.append(measureWidth(info));
        int active = -1;
        for (int i = 0; i < tabs_.size(); ++i)
            if (tabs_[i].active) active = i;
        if (active >= 0 && active != lastActive_) {
            lastActive_ = active;
            ensureVisible(active);
        }
        if (active < 0) lastActive_ = -1;
        clampOffset();
        updateGeometry();
        update();
        logState("setTabs");
    }

    // Diagnostic snapshot, also called by the owner on show.
    void logState(const char *why) {
        QString sig = QString("%1 tabs=%2 geom=%3x%4@%5,%6 vis=%7 "
                              "offset=%8 total=%9")
                          .arg(why)
                          .arg(tabs_.size())
                          .arg(width()).arg(height())
                          .arg(x()).arg(y())
                          .arg(isVisible() ? 1 : 0)
                          .arg(offset_).arg(totalWidth());
        // Geometry at setTabs time is pre-layout during startup;
        // the signature dedup keeps the log to real changes.
        QString key = sig.section(' ', 1);
        if (key == lastLogKey_) return;
        lastLogKey_ = key;
        QString dir = QStandardPaths::writableLocation(
            QStandardPaths::AppDataLocation);
        if (dir.isEmpty()) return;
        QDir().mkpath(dir);
        QFile file(dir + "/title-tabs.log");
        // Cap: restart the log instead of growing forever.
        if (file.size() > 64 * 1024) file.remove();
        if (!file.open(QIODevice::Append | QIODevice::Text)) return;
        QTextStream out(&file);
        out << QDateTime::currentDateTime().toString(Qt::ISODate)
            << ' ' << sig << '\n';
    }

protected:
    void paintEvent(QPaintEvent *) override {
        QPainter p(this);
        // Titlebar background: paint it ourselves so the strip is
        // never at the mercy of stylesheet background propagation
        // (custom QWidget subclasses don't get QSS backgrounds
        // without WA_StyledBackground).
        p.fillRect(rect(), uitheme::titleBg()); // amber-tinted titlebar
        int x = -offset_;
        for (int i = 0; i < tabs_.size(); ++i) {
            QRect r(x, 0, widths_[i], height());
            if (r.right() >= 0 && r.left() < width())
                paintTab(p, r, tabs_[i], i);
            // Separator only between two non-active tabs: the
            // current tab shows none on either side. Geometry is
            // unchanged (the 1px slot at the tab's right edge is
            // always reserved), so switching tabs cannot jitter.
            if (i + 1 < tabs_.size() &&
                title_tabs_logic::showSeparator(tabs_[i].active,
                                                tabs_[i + 1].active))
                p.fillRect(QRect(r.right(), r.top() + 7, 1,
                                 r.height() - 14),
                           uitheme::titleLine());
            x += widths_[i];
        }
        if (dragging_ && dragTarget_ >= 0) {
            int ix = tabLeft(dragTarget_) - offset_;
            if (dragTarget_ > dragFrom_) ix += widths_[dragTarget_] - 2;
            // Brand amber, matching active-tab underline /
            // window frame / pin (boss: drag line still green
            // after the orange theme -- it was the one chrome
            // indicator left on the green accent).
            p.fillRect(QRect(ix, kTitleBarHighlightInset, 2,
                         height() - 2 * kTitleBarHighlightInset),
                   uitheme::amber());
        }
        // Thin overlay scrollbar when tabs overflow (sits above
        // the bottom separator line).
        int total = totalWidth();
        if (total > width() && width() > 0) {
            int thumbW = qMax(32, width() * width() / total);
            int maxOff = total - width();
            int thumbX = maxOff > 0
                             ? (width() - thumbW) * offset_ / maxOff
                             : 0;
            p.fillRect(QRect(thumbX, height() - 4, thumbW, 3),
                       uitheme::sep());
        }
        // One long separator along the titlebar bottom (matching
        // #titleBar border-bottom outside the strip), continuous
        // across: the active highlight is inset, so it no longer
        // merges into the terminal and needs no interruption.
        p.fillRect(QRect(0, height() - 1, width(), 1),
                   uitheme::titleLine());
    }

    void resizeEvent(QResizeEvent *event) override {
        QWidget::resizeEvent(event);
        clampOffset();
        logState("resize");
    }
    void showEvent(QShowEvent *event) override {
        QWidget::showEvent(event);
        logState("show");
        update();
    }
    void wheelEvent(QWheelEvent *event) override {
        int delta = event->angleDelta().y() != 0
                        ? event->angleDelta().y()
                        : event->angleDelta().x();
        offset_ -= delta / 2;
        clampOffset();
        update();
        event->accept();
    }
    void leaveEvent(QEvent *) override {
        hover_ = -1;
        closeHover_ = false;
        update();
    }
    void mouseMoveEvent(QMouseEvent *event) override {
        int idx = tabAt(event->pos());
        bool ch = idx >= 0 &&
                  title_tabs_logic::showClose(tabs_[idx].active) &&
                  closeRect(idx).contains(event->pos());
        if (idx != hover_ || ch != closeHover_) {
            hover_ = idx;
            closeHover_ = ch;
            setToolTip(idx >= 0 ? tabs_[idx].tooltip : QString());
            update();
        }
        if (pressing_ && !dragging_ &&
            (event->pos() - pressPos_).manhattanLength() > 6)
            dragging_ = true;
        if (dragging_) {
            // Drag never crosses the pinned/unpinned boundary.
            std::vector<bool> pinned;
            for (const auto &t : tabs_) pinned.push_back(t.pinned);
            dragTarget_ = tab_prefs_logic::clampDropIndex(
                dragFrom_, dropTarget(event->pos().x() + offset_),
                pinned);
            update();
        }
    }
    void mousePressEvent(QMouseEvent *event) override {
        int idx = tabAt(event->pos());
        if (idx < 0) return;
        if (event->button() == Qt::MiddleButton) {
            if (closeRequested) closeRequested(idx);
            return;
        }
        if (event->button() == Qt::RightButton) {
            if (contextMenu)
                contextMenu(idx, event->globalPosition().toPoint());
            return;
        }
        if (event->button() != Qt::LeftButton) return;
        if (title_tabs_logic::showClose(tabs_[idx].active) &&
            closeRect(idx).contains(event->pos())) {
            if (closeRequested) closeRequested(idx);
            return;
        }
        pressing_ = true;
        dragging_ = false;
        dragFrom_ = idx;
        dragTarget_ = idx;
        pressPos_ = event->pos();
        if (activated) activated(idx);
    }
    void mouseReleaseEvent(QMouseEvent *event) override {
        if (event->button() != Qt::LeftButton) return;
        if (dragging_ && dragTarget_ >= 0 && dragTarget_ != dragFrom_ &&
            moved)
            moved(dragFrom_, dragTarget_);
        pressing_ = false;
        dragging_ = false;
        dragFrom_ = -1;
        dragTarget_ = -1;
        update();
    }

private:
    int measureWidth(const TitleTabInfo &info) const {
        QFont f = font();
        f.setBold(true);
        QFontMetrics fm(f);
        QFont smallFont = font();
        smallFont.setPointSizeF(smallFont.pointSizeF() * 0.85);
        int content = 28 +
                      fm.horizontalAdvance(info.title) +
                      (info.node.isEmpty()
                           ? 0
                           : QFontMetrics(smallFont).horizontalAdvance(
                                     info.node) + 6) +
                      28;
        return title_tabs_logic::tabWidthWithNode(
            content, !info.node.isEmpty());
    }
    int totalWidth() const {
        int total = 0;
        for (int w : widths_) total += w;
        return total;
    }
    int tabLeft(int index) const {
        int x = 0;
        for (int i = 0; i < index && i < widths_.size(); ++i)
            x += widths_[i];
        return x;
    }
    int tabAt(const QPoint &pos) const {
        if (pos.y() < 0 || pos.y() >= height()) return -1;
        int x = pos.x() + offset_;
        int left = 0;
        for (int i = 0; i < widths_.size(); ++i) {
            if (x >= left && x < left + widths_[i]) return i;
            left += widths_[i];
        }
        return -1;
    }
    QRect closeRect(int index) const {
        int left = tabLeft(index) - offset_;
        return QRect(left + widths_[index] - 26, (height() - 20) / 2,
                     20, 20);
    }
    int dropTarget(int x) const {
        std::vector<int> lefts, rights;
        int left = 0;
        for (int w : widths_) {
            lefts.push_back(left);
            rights.push_back(left + w);
            left += w;
        }
        return title_tabs_logic::dropIndex(lefts, rights, x);
    }
    void clampOffset() {
        int maxOff = qMax(0, totalWidth() - width());
        offset_ = qBound(0, offset_, maxOff);
    }
    void ensureVisible(int index) {
        if (width() <= 0) return; // pre-layout; resize clamps later
        int left = tabLeft(index);
        int right = left + widths_[index];
        if (left - offset_ < 24) offset_ = qMax(0, left - 24);
        else if (right - offset_ > width() - 24)
            offset_ = right - width() + 24;
        clampOffset();
    }
    void paintTab(QPainter &p, const QRect &r,
                  const TitleTabInfo &info, int index) {
        if (info.active) {
            // Highlighted background only (terminal colour), no
            // accent line; vertically inset so the tab's visual
            // height matches the top-right buttons.
            p.fillRect(r.adjusted(0, kTitleBarHighlightInset, 0,
                                  -kTitleBarHighlightInset),
                       uitheme::activeTabBg());
            // Amber underline marks the active tab (brand
            // colour, flat 2px, inside the highlight band).
            p.fillRect(QRect(r.left() + 6,
                             r.bottom() - kTitleBarHighlightInset - 1,
                             r.width() - 12, 2),
                       uitheme::amber());
        } else if (index == hover_) {
            p.fillRect(r.adjusted(0, kTitleBarHighlightInset, 0,
                                  -kTitleBarHighlightInset),
                       uitheme::tabHoverBg());
        }
        const qreal cy = r.top() + r.height() / 2.0;
        int iconX = r.left() + 9;
        if (info.pinned) {
            // Pin marker: amber triangle in the tab's top-left
            // corner, overlay only -- occupies no layout space,
            // so pinning never shifts icon/title (boss
            // refinement of design A).
            p.setRenderHint(QPainter::Antialiasing, true);
            p.setPen(Qt::NoPen);
            p.setBrush(uitheme::amber());
            const qreal tx = r.left(), ty = r.top() + kTitleBarHighlightInset;
            p.drawPolygon(QPolygonF{{tx, ty}, {tx + 10, ty}, {tx, ty + 10}});
        }
        // Type icon in the status colour (design A, replaces the
        // separate status dot): agent = four-point sparkle,
        // terminal = >_ prompt. Drawn, not an icon font, so the
        // colour is exact at 14px.
        p.setRenderHint(QPainter::Antialiasing, true);
        const qreal ix = iconX + 7, iy = cy;
        if (info.isShell) {
            QPen pen(info.color, 2.0);
            pen.setCapStyle(Qt::RoundCap);
            pen.setJoinStyle(Qt::RoundJoin);
            p.setPen(pen);
            p.setBrush(Qt::NoBrush);
            p.drawPolyline(QPolygonF{{ix - 5, iy - 4.5},
                                      {ix - 0.5, iy},
                                      {ix - 5, iy + 4.5}});
            p.drawLine(QPointF(ix + 1.5, iy + 4.5),
                       QPointF(ix + 6, iy + 4.5));
        } else {
            p.setPen(Qt::NoPen);
            p.setBrush(info.color);
            QPainterPath star;
            const qreal R = 7, rIn = 2.2;
            star.moveTo(ix, iy - R);
            star.quadTo(ix + rIn, iy - rIn, ix + R, iy);
            star.quadTo(ix + rIn, iy + rIn, ix, iy + R);
            star.quadTo(ix - rIn, iy + rIn, ix - R, iy);
            star.quadTo(ix - rIn, iy - rIn, ix, iy - R);
            p.drawPath(star);
        }
        int x = iconX + 19;
        int closeW = 24;
        QFont f = font();
        f.setBold(info.bold || info.active);
        p.setFont(f);
        QFontMetrics fm(f);
        QFont smallFont = font();
        smallFont.setPointSizeF(smallFont.pointSizeF() * 0.85);
        QFontMetrics sfm(smallFont);
        // Truncation: icon/close fixed, node elides first and
        // hides below 150px, title elides last.
        int avail = qMax(0, r.width() - (x - r.left()) - closeW - 4);
        int nodeNatural = info.node.isEmpty()
                              ? 0
                              : sfm.horizontalAdvance(info.node) + 6;
        // Node slot: expansion past the base cap is earmarked
        // for the node name (boss: "DE.." too truncated).
        int nodeW = title_tabs_logic::nodeSlotWidth(
            avail, fm.horizontalAdvance(info.title), nodeNatural,
            r.width());
        int titleW = qMax(0, avail - nodeW);
        p.setPen(info.active || info.bold ? uitheme::fg()
                                          : uitheme::fg2());
        // Baseline from ascent/descent (no leading): AlignVCenter
        // centres the full line box, and YaHei's asymmetric
        // leading left the glyphs visibly off-centre.
        auto baseline = [cy](const QFontMetrics &m) {
            return cy + (m.ascent() - m.descent()) / 2.0;
        };
        QString shownTitle =
            fm.elidedText(info.title, Qt::ElideRight, titleW);
        p.drawText(QPointF(x, baseline(fm)), shownTitle);
        if (nodeW > 6) {
            p.setFont(smallFont);
            p.setPen(info.nodeColor.isValid() ? info.nodeColor
                                              : uitheme::muted());
            // Right-aligned against the close button (boss:
            // host label stays right, near the x, instead of
            // trailing the title wherever it ends).
            int nx = x + avail - (nodeW - 6);
            p.drawText(QPointF(nx, baseline(sfm)),
                       sfm.elidedText(info.node, Qt::ElideRight,
                                      nodeW - 6));
        }
        // Close x: only on the current tab (boss, 2026-12-26).
        // The fixed slot stays reserved on inactive tabs so
        // switching cannot shift layout, but nothing is drawn
        // or hit-tested there. Red fill on close hover.
        if (title_tabs_logic::showClose(info.active)) {
            QRect close = closeRect(index);
            bool ch = index == hover_ && closeHover_;
            if (ch) p.fillRect(close, QColor(0xe8, 0x11, 0x23));
            QPointF cc = QRectF(close).center();
            QPen pen(ch ? QColor(Qt::white) : uitheme::muted(), 1.3);
            pen.setCapStyle(Qt::RoundCap);
            p.setPen(pen);
            const qreal half = 4;
            p.drawLine(cc + QPointF(-half, -half),
                       cc + QPointF(half, half));
            p.drawLine(cc + QPointF(-half, half),
                       cc + QPointF(half, -half));
        }
    }

    QVector<TitleTabInfo> tabs_;
    QVector<int> widths_;
    int offset_ = 0;
    int lastActive_ = -1;
    int hover_ = -1;
    bool closeHover_ = false;
    bool pressing_ = false, dragging_ = false;
    int dragFrom_ = -1, dragTarget_ = -1;
    QPoint pressPos_;
    QString lastLogKey_;
};
