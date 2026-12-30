// Shared session/node data + icon/status helpers for the minimal
// layout (titlebar tabs, + picker, command palette).
#pragma once

#include <QColor>
#include <QFile>
#include <QIcon>
#include <QPainter>
#include <QPixmap>
#include <QString>
#include <QStringList>
#include <QSvgRenderer>
#include <QVector>
#include <QHash>
#include <QMap>

inline QIcon runnerIcon(const char *name) {
    // Cached (v0.20.0, startup/picker): constructing a QIcon from
    // a resource re-opens the SVG/PNG engine every call, and the
    // titlebar/picker/palette ask for the same handful of icons
    // on every rebuild. QIcon is implicitly shared, so handing
    // out the cached value is cheap and safe.
    static QHash<QString, QIcon> cache;
    const QString key = QLatin1String(name);
    auto hit = cache.constFind(key);
    if (hit != cache.constEnd()) return hit.value();
    QIcon icon(QStringLiteral(":/icons/") + key);
    cache.insert(key, icon);
    return icon;
}
// Tint an SVG icon to a status color (icons are stroke paths;
// recolor by painting alpha mask). strokeWidth > 0 re-renders the
// SVG with a thicker stroke (picker icons carry status by colour
// alone, no backing chip, so the stroke itself must read).
inline QPixmap tintedPixmap(const char *name, const QColor &color,
                            int size = 16, qreal strokeWidth = 0) {
    // Cache: palette/picker build one icon per session row;
    // re-rendering the SVG each time was part of palette lag.
    static QHash<QString, QPixmap> cache;
    QString key = QStringLiteral("%1|%2|%3|%4")
                      .arg(QLatin1String(name))
                      .arg(color.rgba())
                      .arg(size)
                      .arg(strokeWidth);
    auto hit = cache.constFind(key);
    if (hit != cache.constEnd()) return hit.value();
    QPixmap src(size, size);
    src.fill(Qt::transparent);
    bool rendered = false;
    if (strokeWidth > 0) {
        QFile f(QStringLiteral(":/icons/") + QLatin1String(name));
        if (f.open(QIODevice::ReadOnly)) {
            QString svg = QString::fromUtf8(f.readAll());
            svg.replace(QStringLiteral("stroke-width=\"2\""),
                        QStringLiteral("stroke-width=\"%1\"")
                            .arg(strokeWidth));
            QSvgRenderer renderer(svg.toUtf8());
            if (renderer.isValid()) {
                QPainter rp(&src);
                renderer.render(&rp, QRectF(0, 0, size, size));
                rendered = true;
            }
        }
    }
    if (!rendered)
        src = runnerIcon(name).pixmap(size, size);
    QPixmap out(src.size());
    out.fill(Qt::transparent);
    QPainter p(&out);
    p.drawPixmap(0, 0, src);
    p.setCompositionMode(QPainter::CompositionMode_SourceIn);
    p.fillRect(out.rect(), color);
    cache.insert(key, out);
    return out;
}
// iOS status scheme.
inline QColor statusColor(const QString &status, bool unread,
                          bool flashOn) {
    if (status == "error") return QColor(0xd3, 0x2f, 0x2f);
    if (status == "needsYou" || unread) return QColor(0xe0, 0x7b, 0x00);
    if (status == "working") return QColor(0x00, 0xa6, 0x6a);
    if (status == "starting")
        return flashOn ? QColor(0x00, 0xa6, 0x6a)
                       : QColor(0xc3, 0xc6, 0xcf);
    if (status == "stopped") return QColor(0xc3, 0xc6, 0xcf);
    return QColor(0x8a, 0x8d, 0x99); // idle
}

struct ChatInfo {
    QString host, session, tab, title, status, kind, runtime, cwd,
        project;
    QString branch, commit, checkoutTop;
    // Mission membership (Overview.missions[].members/shells);
    // empty for direct chats. Visibility only: no feed/crew UI.
    QString missionId, missionTitle, handle;
    bool lead = false;
    // Archived direct session (local daemon listing only;
    // remote protocol has no archived list/unarchive).
    bool archived = false;
    bool forkable = true; // host-reported when known (local)
    // Host-reported saved-conversation availability. Older
    // hosts omit it: unknown must not be shown as either
    // preserved or fresh-process (official ended copy).
    bool resumableKnown = false;
    bool resumable = false;
    bool unread = false;
    qint64 unreadSince = 0; // daemon unread_since (local)
    bool isShell() const { return kind == "shell"; }
    bool isMissionMember() const { return !missionId.isEmpty(); }
    bool operator==(const ChatInfo &o) const {
        return host == o.host && session == o.session &&
               tab == o.tab && title == o.title &&
               status == o.status && kind == o.kind &&
               runtime == o.runtime && cwd == o.cwd &&
               project == o.project && branch == o.branch &&
               commit == o.commit && checkoutTop == o.checkoutTop &&
               missionId == o.missionId &&
               missionTitle == o.missionTitle && handle == o.handle &&
               lead == o.lead && archived == o.archived &&
               forkable == o.forkable &&
               resumableKnown == o.resumableKnown &&
               resumable == o.resumable && unread == o.unread &&
               unreadSince == o.unreadSince;
    }
    bool operator!=(const ChatInfo &o) const { return !(*this == o); }
};

// Find an element in a per-host vector map, returning a pointer
// into the map's own storage. NEVER write this as
// `for (const auto &x : map.value(host)) return &x;` --
// QMap::value() returns the QVector BY VALUE, so the element
// address points into a temporary that dies at the return:
// every caller then reads freed memory (boss crashes through
// v0.23.12: heap corruption 0xc0000374 on rapid tab switch, then
// AV reading cwd[1] in guessShell via attachPane, QString data
// pointer 0x40004 in crash-20261224-130747.dmp). The returned
// pointer is valid until the map entry is replaced (overview
// sync) -- callers must copy before any event-loop turn.
template <typename T, typename Pred>
inline const T *findInHostMap(const QMap<QString, QVector<T>> &map,
                              const QString &host, Pred pred) {
    auto it = map.constFind(host);
    if (it == map.constEnd()) return nullptr;
    for (const T &item : it.value())
        if (pred(item)) return &item;
    return nullptr;
}

// One pending mission question (Overview.missions[].asks).
// Shown in the picker; answering happens in the asker's own
// session terminal (no feed/post UI here).
struct AskInfo {
    QString question, from, prompt;
    QStringList choices;
    bool operator==(const AskInfo &o) const {
        return question == o.question && from == o.from &&
               prompt == o.prompt && choices == o.choices;
    }
    bool operator!=(const AskInfo &o) const { return !(*this == o); }
};

// One mission on a host, for picker grouping + tab tooltips.
struct MissionInfo {
    QString host, id, title, crew, state, phase, project;
    QVector<AskInfo> asks;
    QStringList memberSessions; // in roster order, shells last
    bool operator==(const MissionInfo &o) const {
        return host == o.host && id == o.id && title == o.title &&
               crew == o.crew && state == o.state &&
               phase == o.phase && project == o.project &&
               memberSessions == o.memberSessions && asks == o.asks;
    }
    bool operator!=(const MissionInfo &o) const {
        return !(*this == o);
    }
};

// Mission phase -> picker label + dot colour (same palette as
// session status: needsYou orange, failed red, working green).
inline QString missionPhaseLabel(const QString &phase,
                                 const QString &state) {
    if (phase == "needsYou") return QStringLiteral("需要决定");
    if (phase == "failed") return QStringLiteral("出错");
    if (phase == "interrupted") return QStringLiteral("已中断");
    if (phase == "working") return QStringLiteral("工作中");
    if (phase == "settled") return QStringLiteral("已完成");
    if (phase == "ended") return QStringLiteral("已结束");
    return state == "running" ? QStringLiteral("运行中")
                              : QStringLiteral("已停止");
}
inline QColor missionPhaseColor(const QString &phase,
                                const QString &state) {
    if (phase == "needsYou") return QColor(0xe0, 0x7b, 0x00);
    if (phase == "failed") return QColor(0xd3, 0x2f, 0x2f);
    if (phase == "working" ||
        (phase.isEmpty() && state == "running"))
        return QColor(0x00, 0xa6, 0x6a);
    if (phase == "interrupted") return QColor(0xe0, 0x7b, 0x00);
    return QColor(0xc3, 0xc6, 0xcf);
}

// Short route tag shown after the node name in the + picker;
// empty when not connected.
inline QString routeShortLabel(const QString &route) {
    if (route == "lan" || route == "tailscale")
        return QStringLiteral("直连");
    if (route == "relay") return QStringLiteral("中继");
    if (route == "local") return QStringLiteral("本地进程");
    return {};
}
// Tooltip spelling the route out (picker node row, tab tooltip).
inline QString routeTooltip(const QString &route,
                            const QString &endpoint) {
    if (route == "lan")
        return QStringLiteral("局域网直连 ") + endpoint;
    if (route == "tailscale")
        return QStringLiteral("Tailscale 直连 ") + endpoint;
    if (route == "relay") return QStringLiteral("经 hub 中继");
    if (route == "local")
        return QStringLiteral("本地 Runner 进程（命名管道）");
    return {};
}
