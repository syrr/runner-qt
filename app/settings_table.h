#pragma once

// Settings tables live inside a page-level QScrollArea (boss
// 2026-12-29: 设置/智能体 showed two vertical scrollbars, one
// on the table and one on the outer frame). A table therefore
// never scrolls itself: both scrollbar policies are off and
// its height fits header + every row, so the outer frame is
// the only scroller on every settings page. Height tracks
// row insert/remove (custom agent/terminal CRUD, detected
// agents, node table rebuilds).
#include <QHeaderView>
#include <QTableWidget>
#include <algorithm>

namespace settings_table {

inline int contentHeight(QTableWidget *table) {
    int height = 2 * table->frameWidth();
    if (!table->horizontalHeader()->isHidden())
        height += table->horizontalHeader()->sizeHint().height();
    for (int r = 0; r < table->rowCount(); ++r)
        height += table->rowHeight(r);
    return height;
}

inline void fitToContent(QTableWidget *table, int minHeight = 0) {
    table->setVerticalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    table->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    table->setSizePolicy(QSizePolicy::Expanding,
                         QSizePolicy::Fixed);
    auto update = [table, minHeight] {
        table->setFixedHeight(
            std::max(minHeight, contentHeight(table)));
    };
    QObject::connect(table->model(),
                     &QAbstractItemModel::rowsInserted, table,
                     [update](const QModelIndex &, int, int) {
                         update();
                     });
    QObject::connect(table->model(),
                     &QAbstractItemModel::rowsRemoved, table,
                     [update](const QModelIndex &, int, int) {
                         update();
                     });
    update();
}

} // namespace settings_table
