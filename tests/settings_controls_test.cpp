// Settings form-control geometry (boss screenshot: combo/spin
// right-side icons looked larger than the input and widths
// differed). All form controls share one height, one right-button
// width; spin boxes must not grow taller than combos.
#include <QApplication>
#include <QComboBox>
#include <QDoubleSpinBox>
#include <QFontComboBox>
#include <QFormLayout>
#include <QLineEdit>
#include <QSpinBox>
#include <QStyle>
#include <QStyleFactory>
#include <QStyleOptionComboBox>
#include <QStyleOptionSpinBox>
#include <QPixmap>
#include <QHeaderView>
#include <QScrollArea>
#include <QScrollBar>
#include <QTableWidget>
#include <QVBoxLayout>
#include <QColor>
#include <QtPlugin>
#if defined(RQ_HAVE_OFFSCREEN_PLUGIN) && defined(_WIN32)
Q_IMPORT_PLUGIN(QOffscreenIntegrationPlugin)
#endif
#include <cstdio>
#include "light_style.h"
#include "settings_layout.h"
#include "settings_logic.h"
#include "settings_table.h"

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %d: %s\n", __LINE__, #cond);              \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    if (QStyle *fusion = QStyleFactory::create("Fusion"))
        app.setStyle(fusion);
    QFont font;
    font.setFamilies({"Microsoft YaHei", "Noto Sans CJK SC",
                      "DejaVu Sans"});
    font.setPointSize(10);
    app.setFont(font);
    app.setStyleSheet(kLightStyle);

    QWidget w;
    auto *form = new QFormLayout(&w);
    form->setContentsMargins(20, 16, 20, 16);
    auto *fam = new QFontComboBox(&w);
    fam->setFixedWidth(settings_logic::kInputWidth);
    auto *size = new QSpinBox(&w);
    size->setFixedWidth(settings_logic::kInputWidth);
    size->setValue(11);
    auto *lh = new QDoubleSpinBox(&w);
    lh->setFixedWidth(settings_logic::kInputWidth);
    lh->setDecimals(2);
    lh->setValue(1.0);
    auto *cur = new QComboBox(&w);
    cur->setFixedWidth(settings_logic::kInputWidth);
    cur->addItems({"a", "b"});
    auto *edit = new QLineEdit(&w);
    edit->setFixedWidth(settings_logic::kInputWidth);
    form->addRow("font", fam);
    form->addRow("size", size);
    form->addRow("line", lh);
    form->addRow("cursor", cur);
    form->addRow("edit", edit);
    w.resize(520, 300);
    w.show();
    QApplication::processEvents();

    // One width (300px, boss 2026-12-28) for every input,
    // wide enough for long font family names.
    CHECK(settings_logic::kInputWidth == 300);
    CHECK(fam->width() == 300 && size->width() == 300 &&
          lh->width() == 300 && cur->width() == 300 &&
          edit->width() == 300);
    // (No font-metric assert: advance varies by platform font;
    // boss chose 300px from the device screenshot.)
    // One height for every control, spin included.
    CHECK(fam->height() == size->height());
    CHECK(size->height() == lh->height());
    CHECK(lh->height() == cur->height());
    CHECK(cur->height() == edit->height());

    // One right-button width: combo drop-down == spin up/down.
    QStyleOptionComboBox co;
    co.initFrom(cur);
    QRect arrow = cur->style()->subControlRect(
        QStyle::CC_ComboBox, &co, QStyle::SC_ComboBoxArrow, cur);
    QStyleOptionSpinBox so;
    so.initFrom(size);
    QRect up = size->style()->subControlRect(
        QStyle::CC_SpinBox, &so, QStyle::SC_SpinBoxUp, size);
    QRect down = size->style()->subControlRect(
        QStyle::CC_SpinBox, &so, QStyle::SC_SpinBoxDown, size);
    CHECK(arrow.width() == up.width());
    CHECK(up.width() == down.width());
    // Button strip stays INSIDE the 1px frame on every side: it
    // must not paint over the right/top/bottom border (boss
    // screenshot v0.16.10), and spin halves tile the inner height.
    CHECK(arrow.y() == 1 && arrow.height() == cur->height() - 2);
    CHECK(arrow.x() + arrow.width() == cur->width() - 1);
    CHECK(up.y() == 1 && down.y() + down.height() == size->height() - 1);
    CHECK(up.x() + up.width() == size->width() - 1);
    CHECK(down.x() + down.width() == size->width() - 1);
    CHECK(up.height() + down.height() == size->height() - 2);
    // Rendered pixels: right border column is frame colour, not
    // button-strip background, at mid height.
    QPixmap shot = cur->grab();
    QColor edge = shot.toImage().pixelColor(cur->width() - 1,
                                            cur->height() / 2);
    CHECK(edge == QColor("#c6c9d1"));
    // Settings tables never scroll themselves (boss
    // 2026-12-29: 设置/智能体 double vertical scrollbar): the
    // table fits header + all rows, only the outer page
    // frame scrolls, and height tracks row insert/remove.
    {
        auto *page = new QWidget; // scroll area owns it
        auto *pageLayout = new QVBoxLayout(page);
        auto *table = new QTableWidget(0, 2, page);
        table->setHorizontalHeaderLabels({"a", "b"});
        table->verticalHeader()->hide();
        table->verticalHeader()->setDefaultSectionSize(28);
        settings_table::fitToContent(table, 150);
        pageLayout->addWidget(table);
        pageLayout->addStretch(1);
        QScrollArea scroll;
        scroll.setWidgetResizable(true);
        scroll.setFrameShape(QFrame::NoFrame);
        scroll.setHorizontalScrollBarPolicy(
            Qt::ScrollBarAlwaysOff);
        scroll.setWidget(page);
        scroll.resize(520, 300);
        for (int r = 0; r < 12; ++r) table->insertRow(r);
        scroll.show();
        QApplication::processEvents();
        CHECK(table->verticalScrollBarPolicy() ==
              Qt::ScrollBarAlwaysOff);
        CHECK(table->horizontalScrollBarPolicy() ==
              Qt::ScrollBarAlwaysOff);
        CHECK(!table->verticalScrollBar()->isVisible());
        CHECK(table->height() ==
              settings_table::contentHeight(table));
        CHECK(table->height() > 300);
        CHECK(scroll.verticalScrollBar()->maximum() > 0);
        int tall = table->height();
        table->insertRow(12);
        CHECK(table->height() == tall + 28);
        table->removeRow(12);
        CHECK(table->height() == tall);
        while (table->rowCount() > 1) table->removeRow(0);
        CHECK(table->height() == 150); // min height floor
    }
    // Account page fits the dialog content width (boss
    // 2027-01-02: 设置/账户页宽度不够，部分内容被遮挡;
    // then simplified to two modes the same day). Dialog
    // 820 - nav 170 = 650 for the page; the page scroll
    // area's horizontal scrollbar is off, so the content
    // minimum width must not exceed 650. Wrap labels
    // holding a verification URI / pairing link
    // (longest-word minimum) must wrap, and the
    // simplified button rows must fit.
    {
        auto *page = new QWidget; // scroll area owns it
        auto *pageLayout = new QVBoxLayout(page);
        pageLayout->setContentsMargins(20, 16, 20, 16);
        auto *detail = settings_layout::wrapLabel(
            "授权页面：https://runner.yeelinks.com.cn/device"
            "?user_code=ABCD-EFGH&extra="
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", page);
        pageLayout->addWidget(detail);
        auto *link = settings_layout::wrapLabel(
            "runner://pair?v=1&fp=300c9c9603b92a4b39ed&k="
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOP"
            "QRSTUVWXYZ0123456789-_abcdefghijklmnopqrstuv",
            page);
        pageLayout->addWidget(link);
        // Mode selector (300px input) + simplified rows:
        // enrollment intermediate buttons, daemon restart,
        // pairing link.
        auto *mode = new QComboBox(page);
        mode->setFixedWidth(settings_logic::kInputWidth);
        mode->addItems({"内置 daemon", "官方 daemon"});
        pageLayout->addWidget(mode);
        QVector<QPushButton *> buttons;
        for (const char *text :
             {"开始注册", "打开授权页面", "取消", "确认账号",
              "拒绝", "注销", "重启内置 daemon",
              "生成配对链接", "复制链接", "关闭窗口",
              "设置配对 PIN", "解锁 PIN"})
            buttons.append(new QPushButton(
                QString::fromUtf8(text), page));
        pageLayout->addLayout(settings_layout::buttonRow(
            {buttons[0], buttons[1], buttons[2], buttons[3],
             buttons[4], buttons[5]}));
        pageLayout->addLayout(settings_layout::buttonRow(
            {buttons[6]}));
        pageLayout->addLayout(settings_layout::buttonRow(
            {buttons[7], buttons[8], buttons[9]}));
        pageLayout->addLayout(settings_layout::buttonRow(
            {buttons[10], buttons[11]}));
        // Tall enough that the outer frame must scroll.
        for (int i = 0; i < 40; ++i)
            pageLayout->addWidget(settings_layout::wrapLabel(
                "说明文字说明文字说明文字说明文字说明文字"
                "说明文字说明文字说明文字说明文字", page));
        pageLayout->addStretch(1);
        CHECK(page->minimumSizeHint().width() <= 650);
        QScrollArea scroll;
        scroll.setWidgetResizable(true);
        scroll.setFrameShape(QFrame::NoFrame);
        scroll.setHorizontalScrollBarPolicy(
            Qt::ScrollBarAlwaysOff);
        scroll.setWidget(page);
        scroll.resize(650, 600);
        scroll.show();
        QApplication::processEvents();
        CHECK(page->width() == scroll.viewport()->width());
        CHECK(detail->width() <= 610);
        CHECK(link->width() <= 610);
        // Long words wrap instead of clipping: both labels
        // are taller than one line.
        CHECK(detail->height() >
              detail->fontMetrics().height());
        CHECK(link->height() > link->fontMetrics().height());
        for (auto *btn : buttons)
            CHECK(btn->x() + btn->width() <= page->width());
        CHECK(scroll.verticalScrollBar()->maximum() > 0);
        CHECK(!scroll.horizontalScrollBar()->isVisible());
    }
    std::printf("height=%d buttonW=%d\n", cur->height(), arrow.width());
    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
