// Cursor blink setting must be effective even when the program
// set a steady DECSCUSR (pi/pwsh do at startup) — boss report:
// the Settings toggle appeared dead. Blink on + steady program
// => cursor alternates; blink off + blinking program => steady.
#include <QApplication>
#include <QMouseEvent>
#include <QElapsedTimer>
#include <QtPlugin>
#if defined(RQ_HAVE_OFFSCREEN_PLUGIN) && defined(_WIN32)
Q_IMPORT_PLUGIN(QOffscreenIntegrationPlugin)
#endif
#include <cmath>
#include <cstdio>
#include "cursor_state.h"
#include "terminal.h"

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %d: %s\n", __LINE__, #cond);              \
            ++failures;                                                 \
        }                                                               \
    } while (0)

static void pump(int ms) {
    QElapsedTimer t;
    t.start();
    while (t.elapsed() < ms)
        QApplication::processEvents(QEventLoop::AllEvents, 20);
}

int main(int argc, char **argv) {
    // Fake-cursor cell predicate: inverse always counts; a bg
    // cell only when isolated (full-width bg rows park the
    // hidden cursor on a same-bg neighbour cell).
    CHECK(cursorstate::isFakeCursorCell(true, false, true, true));
    CHECK(cursorstate::isFakeCursorCell(false, true, false, false));
    CHECK(!cursorstate::isFakeCursorCell(false, true, true, false));
    CHECK(!cursorstate::isFakeCursorCell(false, true, false, true));
    CHECK(!cursorstate::isFakeCursorCell(false, false, false, false));
    QApplication app(argc, argv);
    TerminalWidget term;
    term.resize(720, 432);
    term.show();
    term.setFocus();
    QApplication::processEvents();
    CHECK(term.hasFocus());

    auto cursorCell = [&] {
        QApplication::processEvents();
        QImage img = term.grab().toImage();
        // Cursor sits after "hi" at col 2, row 0 (block style).
        return img.pixelColor(2 * term.cellWidthPx() + 2, 2);
    };

    // Blink ON, program asked steady block (CSI 2 q): must blink.
    auto settings = term.settings();
    settings.cursorBlink = true;
    settings.cursorStyle = 0;
    term.applySettings(settings);
    term.feed("hi\x1b[2 q");
    pump(50);
    QColor onPhase = cursorCell();
    pump(600); // > 530ms blink interval: phase flips
    QColor offPhase = cursorCell();
    CHECK(onPhase != offPhase);
    // Default cursor colour is brand amber (light #d97706).
    CHECK(onPhase == QColor(0xd9, 0x77, 0x06));

    // Blink ON but keyboard focus elsewhere in the window (real
    // app: titlebar/MainWindow holds it): must still blink.
    term.clearFocus();
    QApplication::processEvents();
    pump(50);
    QColor unfocusedOn = cursorCell();
    pump(600);
    QColor unfocusedOff = cursorCell();
    CHECK(unfocusedOn != unfocusedOff);
    term.setFocus();
    QApplication::processEvents();

    // Blink OFF, program asked blinking block (CSI 1 q): steady.
    settings.cursorBlink = false;
    term.applySettings(settings);
    term.feed("\x1b[1 q");
    pump(50);
    QColor a = cursorCell();
    pump(600);
    QColor b = cursorCell();
    CHECK(a == b);
    CHECK(a == onPhase); // cursor drawn in both steady frames
    CHECK(a == QColor(0xd9, 0x77, 0x06));

    // Agent TUI (pi): hardware cursor hidden, fake cursor =
    // inverse space at the parked position. Blink ON must
    // alternate that cell too (boss report v0.23.7).
    settings.cursorBlink = true;
    term.applySettings(settings);
    term.feed("\x1b[2J\x1b[Hhi\x1b[7m \x1b[27m\x1b[?25l\x1b[1;3H");
    pump(50);
    QColor fakeOn = cursorCell();
    pump(600);
    QColor fakeOff = cursorCell();
    CHECK(fakeOn != fakeOff);

    // Hidden cursor over plain text is not a fake cursor:
    // the cell must not blink (less/htop hide the cursor).
    term.feed("\x1b[2J\x1b[Hhi \x1b[?25l\x1b[1;3H");
    pump(450); // latch hold (260ms) releases: genuine plain cell
    QColor plainA = cursorCell();
    pump(600);
    QColor plainB = cursorCell();
    CHECK(plainA == plainB);

    // SGR 2 faint (pwsh PSReadLine inline prediction): the faint
    // full-block cell must be clearly lighter than the normal
    // one on the light palette (boss: hint indistinguishable).
    term.feed("\x1b[?25h\x1b[2J\x1b[H\xe2\x96\x88\x1b[2m\xe2\x96\x88\x1b[0m");
    pump(50);
    {
        QApplication::processEvents();
        QImage img = term.grab().toImage();
        int cw = term.cellWidthPx();
        QColor normal = img.pixelColor(cw / 2, 4);
        QColor faint = img.pixelColor(cw + cw / 2, 4);
        auto lum = [](const QColor &c) {
            return 0.2126 * c.redF() + 0.7152 * c.greenF() +
                   0.0722 * c.blueF();
        };
        CHECK(lum(faint) - lum(normal) > 0.25);
    }

    // Shell sessions suppress SGR bold (boss: bold keywords in
    // terminal pages; agent pages keep bold). Pixel ink is
    // font-dependent on CI (bold == plain there), so assert the
    // toggle state here; paint uses it for fontKind/box weight
    // (source-guarded in new-popup-lifetime-test).
    CHECK(!term.suppressBold());
    // Shell sessions also get 6px left/right padding (pwsh
    // prints flush to the border; pi pads itself), so the
    // same widget width yields fewer columns than an agent
    // session, and toggling back restores them.
    const int agentCols = term.cols();
    term.setSuppressBold(true);
    CHECK(term.suppressBold());
    CHECK(term.cols() < agentCols);
    term.setSuppressBold(false);
    CHECK(!term.suppressBold());
    CHECK(term.cols() == agentCols);

    // Color-scheme reporting (boss: pi did not adapt to dark).
    // OSC 11 background query and CSI ?996n must be answered
    // from the effective palette, and a program subscribed
    // via DECSET 2031 must get CSI ?997 on a light/dark flip.
    {
        QByteArray replies;
        auto repliesConn = QObject::connect(
            &term, &TerminalWidget::inputBytes,
                         [&replies](const QByteArray &d) {
                             replies += d;
                         });
        term.setPalette(session_actions_logic::oneHalfDarkPalette());
        replies.clear();
        term.feed("\x1b]11;?\x07");
        QApplication::processEvents();
        std::printf("osc11 reply: %s\n", replies.toHex().constData());
        CHECK(replies.contains("]11;rgb:"));
        replies.clear();
        term.feed("\x1b[?996n");
        QApplication::processEvents();
        CHECK(replies.contains("\x1b[?997;1n")); // dark
        term.feed("\x1b[?2031h");
        replies.clear();
        term.setPalette(session_actions_logic::Palette{});
        QApplication::processEvents();
        CHECK(replies.contains("\x1b[?997;2n")); // flip to light
        replies.clear();
        term.setPalette(session_actions_logic::oneHalfDarkPalette());
        QApplication::processEvents();
        CHECK(replies.contains("\x1b[?997;1n")); // flip to dark
        QObject::disconnect(repliesConn); // replies dies here
    }

    // Dark faint must stay readable on #40434B (boss: pi 》
    // lines unreadable at the light-tuned 0.40 blend), and a
    // click outside the selection cancels it.
    {
        term.feed("\x1b[?25h\x1b[2J\x1b[H\xe2\x96\x88\x1b[2m\xe2\x96\x88\x1b[0m");
        pump(50);
        QApplication::processEvents();
        QImage img = term.grab().toImage();
        int cw = term.cellWidthPx();
        auto lum = [](const QColor &c) {
            return 0.2126 * c.redF() + 0.7152 * c.greenF() +
                   0.0722 * c.blueF();
        };
        QColor bg = img.pixelColor(5 * cw + cw / 2, 4);
        QColor faint = img.pixelColor(cw + cw / 2, 4);
        CHECK(lum(faint) - lum(bg) > 0.25);

        term.feed("\x1b[2J\x1b[Hhello world");
        pump(50);
        auto mouse = [&term](QEvent::Type type, int x, int y,
                             Qt::MouseButtons buttons) {
            QMouseEvent ev(type, QPointF(x, y), QPointF(x, y),
                           Qt::LeftButton, buttons, Qt::NoModifier);
            QApplication::sendEvent(&term, &ev);
            QApplication::processEvents();
        };
        mouse(QEvent::MouseButtonPress, cw / 2, 4, Qt::LeftButton);
        mouse(QEvent::MouseMove, 8 * cw, 4, Qt::LeftButton);
        mouse(QEvent::MouseButtonRelease, 8 * cw, 4, Qt::NoButton);
        pump(50);
        CHECK(term.grab().toImage().pixelColor(5 * cw + cw / 2, 4) == QColor(0x47, 0x4e, 0x5d));
        // Click far outside the selection: cancels it.
        mouse(QEvent::MouseButtonPress, 20 * cw, 10 * 20,
              Qt::LeftButton);
        mouse(QEvent::MouseButtonRelease, 20 * cw, 10 * 20,
              Qt::NoButton);
        CHECK(term.grab().toImage().pixelColor(5 * cw + cw / 2, 4) != QColor(0x47, 0x4e, 0x5d));
    }

    // Fake-cursor segmentation must not shift following glyphs
    // (boss 2026-12-24: letters yield around the cursor in
    // agent input). The inverse cursor cell breaks the text
    // run; with a rounded segment origin the tail shifted by
    // round(s*W)-s*W. Pick a font size whose advance makes
    // that delta large, then compare tail ink plain vs with
    // the cursor parked mid-line.
    {
        QFont font = term.terminalFont();
        qreal bestDelta = 0;
        double bestSize = 0;
        for (double size = 9.0; size <= 18.0; size += 0.1) {
            font.setPointSizeF(size);
            qreal w = QFontMetricsF(font).horizontalAdvance('M');
            qreal delta = qAbs(std::lround(3 * w) - 3 * w);
            if (delta > bestDelta) { bestDelta = delta; bestSize = size; }
        }
        std::printf("segmentation test: size %.1f delta %.2f\n",
                    bestSize, double(bestDelta));
        if (bestDelta > 0.25) {
            font.setPointSizeF(bestSize);
            term.setTerminalFont(font);
            auto settings2 = term.settings();
            settings2.cursorBlink = false;
            term.applySettings(settings2);
            term.setPalette(session_actions_logic::Palette{});
            pump(450); // release any cursor latch hold
            term.feed("\x1b[?25l\x1b[2J\x1b[Habcdefghijklmnop");
            pump(50);
            QImage plain = term.grab().toImage();
            // Inverse cell at col 2 (fake cursor), tail from
            // col 3 is a separate run.
            term.feed("\x1b[H\x1b[2Cab\x1b[7mc\x1b[27mdefghijklmnop"
                      "\x1b[1;3H");
            pump(50);
            QImage withCursor = term.grab().toImage();
            int cw = term.cellWidthPx();
            // Compare from col 4 rightward (clear of cursor
            // cell + its bg edge), first two rows of cells.
            bool same = true;
            int diffX = -1, diffY = -1;
            for (int y = 0; y < 2 * 24 && y < plain.height(); ++y)
                for (int x = 4 * cw; x < plain.width(); ++x)
                    if (plain.pixel(x, y) != withCursor.pixel(x, y)) {
                        if (same) { diffX = x; diffY = y; }
                        same = false;
                    }
            if (!same)
                std::printf("segmentation diff at %d,%d cw=%d "
                            "plain=%08x cursor=%08x\n",
                            diffX, diffY, cw,
                            plain.pixel(diffX, diffY),
                            withCursor.pixel(diffX, diffY));
            CHECK(same);
        }
    }

    // Hyphen must be inset, not full-cell ink (boss screenshot
    // 2026-12-24: Sarasa '-' merged into the preceding CJK
    // horizontal stroke). Cell edges stay background, centre
    // carries ink.
    {
        pump(450);
        term.feed("\x1b[?25l\x1b[2J\x1b[Ha-b");
        pump(50);
        QImage img = term.grab().toImage();
        int cw = term.cellWidthPx();
        QColor bg = img.pixelColor(10 * cw, 2);
        bool edgeInk = false, centreInk = false;
        for (int y = 0; y < 40 && y < img.height(); ++y) {
            if (img.pixelColor(cw, y) != bg) edgeInk = true;
            if (img.pixelColor(2 * cw - 1, y) != bg) edgeInk = true;
            if (img.pixelColor(cw + cw / 2, y) != bg) centreInk = true;
        }
        CHECK(!edgeInk);
        CHECK(centreInk);
    }

    // Cursor STYLE setting authoritative (boss 2026-12-25:
    // always block). Hardware: DECSCUSR block from program +
    // user bar => bar (cell centre stays bg, left edge cursor
    // colour). Fake (pi inverse cell, hidden hardware): user
    // bar erases the inverse block and draws the bar.
    {
        auto st = term.settings();
        st.cursorBlink = false;
        st.cursorStyle = 2; // bar
        term.applySettings(st);
        // Explicit dark palette: defaultPalette follows the
        // system theme, which differs CI vs local.
        term.setPalette(
            session_actions_logic::oneHalfDarkPalette());
        pump(450);
        term.feed("\x1b[?25h\x1b[2J\x1b[Hhi\x1b[2 q");
        pump(50);
        QImage img = term.grab().toImage();
        int cw = term.cellWidthPx();
        QColor centre = img.pixelColor(2 * cw + cw / 2, 4);
        QColor bgc = img.pixelColor(10 * cw, 2);
        CHECK(centre == bgc); // no block fill
        // Fake cursor with bar style.
        term.feed("\x1b[2J\x1b[Hhi\x1b[7m \x1b[27m\x1b[?25l\x1b[1;3H");
        pump(50);
        img = term.grab().toImage();
        centre = img.pixelColor(2 * cw + cw / 2, 4);
        CHECK(centre == bgc); // inverse block erased
        QColor bar = img.pixelColor(2 * cw, 4);
        CHECK(bar != bgc); // bar drawn at cell left edge
        // Dark palette still active here: brand dark variant.
        std::printf("fake bar colour %s bg %s\n",
                    qPrintable(bar.name()), qPrintable(bgc.name()));
        CHECK(bar == QColor(0xf5, 0x9e, 0x0b));
        // Underline style on fake cursor: centre bg, bottom ink.
        st.cursorStyle = 1;
        term.applySettings(st);
        pump(50);
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        bool bottomInk = false;
        for (int y = 0; y < 48 && y < img.height(); ++y)
            if (img.pixelColor(2 * cw + cw / 2, y) != bgc)
                bottomInk = true;
        CHECK(bottomInk);
        st.cursorStyle = 0;
        term.applySettings(st);
        pump(50);
        img = term.grab().toImage();
        // Fake block repainted brand amber (dark variant),
        // not pi's inverse colours / WT #C678DD.
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) ==
              QColor(0xf5, 0x9e, 0x0b));
    }

    // CJK/Latin mixed segmentation: tail after a fake cursor
    // parked after CJK must pixel-match the plain line (wide
    // glyph runs must not carry following Latin at the font's
    // CJK advance).
    {
        auto st = term.settings();
        st.cursorBlink = false;
        st.cursorStyle = 0;
        term.applySettings(st);
        term.setPalette(session_actions_logic::Palette{});
        pump(450);
        term.feed("\x1b[?25l\x1b[2J\x1b[H"
                  "\xe4\xb8\xad\xe6\x96\x87" "abcdefghij");
        // Plain cell under hidden cursor: let any held fake
        // latch release (260ms) so plain has no cursor block
        // at the parked cell (col 14, inside compared range).
        pump(450);
        QImage plain = term.grab().toImage();
        term.feed("\x1b[H\xe4\xb8\xad\xe6\x96\x87"
                  "\x1b[7ma\x1b[27m" "bcdefghij\x1b[1;5H");
        pump(50);
        QImage withCursor = term.grab().toImage();
        int cw = term.cellWidthPx();
        bool same = true;
        int diffX = -1, diffY = -1;
        for (int y = 0; y < 48 && y < plain.height(); ++y)
            for (int x = 7 * cw; x < plain.width(); ++x)
                if (plain.pixel(x, y) != withCursor.pixel(x, y)) {
                    if (same) { diffX = x; diffY = y; }
                    same = false;
                }
        if (!same)
            std::printf("cjk segmentation diff at %d,%d cw=%d "
                        "plain=%08x cursor=%08x\n",
                        diffX, diffY, cw,
                        plain.pixel(diffX, diffY),
                        withCursor.pixel(diffX, diffY));
        CHECK(same);
    }


    // Cursor latch pure logic (boss 2026-12-25 streaming
    // bar<->block flicker): transient miss / visible excursion
    // holds Fake; sustained evidence releases.
    {
        using namespace cursorstate;
        CursorLatch latch;
        auto d = latch.observe(0, false, true, 5, 20, true, true, 1);
        CHECK(d.render == Render::Fake && d.event == Event::Latched);
        // Mid-redraw miss frames at 60fps: still Fake.
        for (int i = 1; i <= 6; ++i) {
            d = latch.observe(i * 16, false, true, 5, 20, true,
                              false, 1);
            CHECK(d.render == Render::Fake);
        }
        // Detection again refreshes.
        d = latch.observe(120, false, true, 5, 20, true, true, 1);
        CHECK(d.render == Render::Fake && latch.misses == 0);
        // Visible excursion to the right edge: suppressed,
        // fake stays at the latched cell.
        d = latch.observe(140, true, true, 79, 0, false, false, 1);
        CHECK(d.render == Render::Fake && d.x == 5 && d.y == 20);
        CHECK(d.recheckMs > 0);
        // Back to hidden fake: no release happened.
        d = latch.observe(160, false, true, 5, 20, true, true, 1);
        CHECK(d.render == Render::Fake && latch.latched);
        // Sustained visible (back at shell prompt): releases.
        d = latch.observe(200, true, true, 5, 20, false, false, 1);
        CHECK(d.render == Render::Fake);
        d = latch.observe(200 + kVisibleHoldMs + 10, true, true,
                          5, 20, false, false, 1);
        CHECK(d.render == Render::Hardware && !latch.latched);
        CHECK(QString(d.releaseReason) == "visible");
        // Sustained plain hidden cell AT the latch (pager):
        // releases to None.
        latch.observe(1000, false, true, 5, 20, true, true, 1);
        for (int i = 1; i <= kMissLimit; ++i)
            d = latch.observe(1000 + i * 80, false, true, 5, 20,
                              true, false, 1);
        CHECK(d.render == Render::None && !latch.latched);
        // Unlatched hardware cursor is immediate (shell).
        d = latch.observe(2000, true, true, 3, 4, false, false, 1);
        CHECK(d.render == Render::Hardware && d.x == 3);

        // Recurrence 2026-12-29: mid-frame hidden parked
        // samples inside streamed text must NOT move the
        // latched cell, however fast they arrive.
        latch.observe(3000, false, true, 5, 20, true, true, 1);
        for (int i = 1; i <= 30; ++i) {
            d = latch.observe(3000 + i * 16, false, true,
                              10 + i, i % 10, true, false, 1);
            CHECK(d.render == Render::Fake && d.x == 5 && d.y == 20);
        }
        // A transient coloured cell far away is only a
        // candidate; the stable cell keeps rendering and the
        // detection is not accepted (IME must not trust it).
        d = latch.observe(3600, false, true, 40, 3, true, true, 1);
        CHECK(d.event == Event::Candidate && !d.acceptedDetection);
        CHECK(d.render == Render::Fake && d.x == 5 && d.y == 20);
        d = latch.observe(3630, false, true, 41, 4, true, true, 1);
        CHECK(d.event == Event::Candidate && d.x == 5);
        // Genuine far move: same cell sustained confirms.
        d = latch.observe(3700, false, true, 40, 3, true, true, 1);
        CHECK(d.event == Event::Candidate && d.x == 5);
        d = latch.observe(3700 + kCandidateMs + 10, false, true,
                          40, 3, true, true, 1);
        CHECK(d.event == Event::MovedFar && d.acceptedDetection);
        CHECK(d.render == Render::Fake && d.x == 40 && d.y == 3);
        // Near move (typing) is immediate.
        d = latch.observe(3900, false, true, 41, 3, true, true, 1);
        CHECK(d.render == Render::Fake && d.x == 41 &&
              d.acceptedDetection);
        // Mere absence (parked elsewhere, no detection) holds
        // far longer than a plain-at-latch miss, then releases.
        d = latch.observe(3900 + kAbsentHoldMs - 100, false, true,
                          0, 0, true, false, 1);
        CHECK(d.render == Render::Fake && latch.latched);
        d = latch.observe(3900 + kAbsentHoldMs + 10, false, true,
                          0, 0, true, false, 1);
        CHECK(d.render == Render::None && !latch.latched);
        CHECK(QString(d.releaseReason) == "absent");
    }

    // Widget streaming flicker: bar style + fake cursor, then
    // a mid-redraw frame where the inverse cell is momentarily
    // plain, then a visible-cursor excursion frame. The input
    // cell must stay bar (centre bg) in every frame -- never
    // the inverse/brand block.
    {
        auto st = term.settings();
        st.cursorBlink = false;
        st.cursorStyle = 2; // bar (boss config)
        term.applySettings(st);
        term.feed("\x1b[?25h\x1b[2J\x1b[Hhi\x1b[7m \x1b[27m"
                  "\x1b[?25l\x1b[1;3H");
        pump(50);
        QImage img = term.grab().toImage();
        int cw = term.cellWidthPx();
        QColor bgc = img.pixelColor(10 * cw, 2);
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        // Transient plain cell (redraw split across chunks).
        term.feed("\x1b[1;3H \x1b[1;3H");
        term.repaint();
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        CHECK(img.pixelColor(2 * cw, 4) != bgc); // bar still drawn
        // Visible excursion to the right edge.
        term.feed("\x1b[?25h\x1b[1;40H");
        term.repaint();
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        CHECK(img.pixelColor(2 * cw, 4) != bgc);
        // Redraw completes: inverse cell back, still bar.
        term.feed("\x1b[1;3H\x1b[7m \x1b[27m\x1b[?25l\x1b[1;3H");
        term.repaint();
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        // Recurrence 2026-12-29: mid-frame chunk leaves the
        // hidden cursor parked inside streamed text (plain
        // cell, far from input). The bar must stay at the
        // input cell and the inverse block stay erased --
        // the old latch followed the parked position.
        for (int i = 0; i < 5; ++i) {
            term.feed(QString("\x1b[3;%1Hstreaming text")
                          .arg(5 + i).toUtf8());
            term.repaint();
            img = term.grab().toImage();
            CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
            CHECK(img.pixelColor(2 * cw, 4) != bgc);
        }
        // Transient inverse cell far away (coloured streamed
        // cell under the parked cursor): candidate only.
        term.feed("\x1b[4;30H\x1b[7mX\x1b[27m\x1b[4;30H");
        term.repaint();
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        CHECK(img.pixelColor(2 * cw, 4) != bgc);
        // Frame completes back at the input cell.
        term.feed("\x1b[1;3H\x1b[7m \x1b[27m\x1b[?25l\x1b[1;3H");
        term.repaint();
        img = term.grab().toImage();
        CHECK(img.pixelColor(2 * cw + cw / 2, 4) == bgc);
        CHECK(img.pixelColor(2 * cw, 4) != bgc);
    }

    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
