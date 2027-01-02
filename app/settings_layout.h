#pragma once

// Settings page layout helpers for content that must fit the
// page width (boss 2027-01-02: 设置/账户页内容太多，宽度不够，
// 部分内容被遮挡). The account page accumulated sections whose
// minimum widths exceeded the dialog's content area (820 dialog
// - 170 nav = 650): the enrollment section put 9 buttons in one
// row (~768px minimum) and wrap labels holding a verification
// URI / pairing link report the longest unbreakable word as
// their minimum width. The page scroll area has its horizontal
// scrollbar off (single outer scrollbar), so anything wider
// than the viewport is clipped, not scrollable.
#include <QHBoxLayout>
#include <QLabel>
#include <QPushButton>
#include <initializer_list>

namespace settings_layout {

// Word-wrapping label that never forces the page wider than
// its container: Ignored horizontal policy drops the
// longest-word minimum, and QLabel wraps long words
// (URLs, pairing links) anywhere. Height still follows
// heightForWidth, so the outer scroll area grows vertically.
inline QLabel *wrapLabel(const QString &text, QWidget *parent) {
    auto *label = new QLabel(text, parent);
    label->setWordWrap(true);
    label->setSizePolicy(QSizePolicy::Ignored,
                         QSizePolicy::Preferred);
    return label;
}

// One row of buttons, left-aligned. Callers split long button
// sets across several rows so no single row's minimum width
// exceeds the page (enrollment: 5 + 4 instead of 9).
inline QHBoxLayout *buttonRow(
    std::initializer_list<QPushButton *> buttons) {
    auto *row = new QHBoxLayout;
    for (auto *btn : buttons) row->addWidget(btn);
    row->addStretch();
    return row;
}

} // namespace settings_layout
