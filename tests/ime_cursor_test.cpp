// IME cursor-rect clamping (pure logic) + real-widget query:
// the candidate anchor must stay inside the widget even with a
// wrap-pending / hidden / stale cursor.
#include <QApplication>
#include <QInputMethodEvent>
#include <QKeyEvent>
#include <QElapsedTimer>
#include <QLineEdit>
#include <QtPlugin>
#if defined(RQ_HAVE_OFFSCREEN_PLUGIN) && defined(_WIN32)
Q_IMPORT_PLUGIN(QOffscreenIntegrationPlugin)
#endif
#include <cstdio>
#include "ime_state.h"
#include "terminal.h"

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main(int argc, char **argv) {
    // State machine unit checks (ime_state.h).
    QRect r;
    {
        imestate::ImeState st;
        CHECK(st.state == imestate::State::Idle);
        CHECK(st.cursorSample(5, 2, true, false));
        CHECK(st.anchorRect(80, 24, 9, 18, 720, 432) ==
              QRect(45, 36, 9, 18));
        // Fractional cell width (Sarasa 11pt advance ~7.33):
        // anchor x follows round(col * exact), not col * round.
        CHECK(st.anchorRect(80, 24, 7.33, 18, 720, 432).x() ==
              37); // round(5*7.33), not 5*7=35
        // Wrap-pending / out-of-viewport samples never move it.
        CHECK(!st.cursorSample(80, 0, true, true));
        CHECK(!st.cursorSample(0, 0, false, false));
        CHECK(st.anchorCol == 5 && st.anchorRow == 2);
        // Composition freezes; a far sample is only a pending
        // candidate (latest stays confirmed), and ending the
        // composition does not snap to the unconfirmed cell.
        CHECK(st.compositionStart(QStringLiteral("ni")));
        CHECK(!st.cursorSample(10, 10, true, false, 0));
        CHECK(st.anchorCol == 5 && st.latestCol == 5);
        CHECK(st.pendingValid && st.pendingCol == 10);
        CHECK(st.compositionEnd());
        CHECK(st.anchorCol == 5 && st.anchorRow == 2);
        // Suspend swallows composition; a far sample while
        // suspended is streaming noise, not latest, so resume
        // keeps the confirmed anchor (paint's trusted
        // detection moves it afterwards if the input box
        // really moved).
        st.suspend();
        CHECK(!st.compositionStart(QStringLiteral("x")));
        st.cursorSample(3, 20, true, false, 0, /*trusted=*/false,
                        /*confirmable=*/false);
        st.resume();
        CHECK(st.state == imestate::State::Idle);
        CHECK(st.anchorCol == 5 && st.anchorRow == 2);
        // Trusted far sample DURING composition (transient
        // coloured cell at the parked position) must not
        // pollute latest: compositionEnd would otherwise
        // snap the anchor there for the next composition
        // (boss 2026-12-29 candidate flicker).
        CHECK(st.compositionStart(QStringLiteral("ni")));
        st.cursorSample(79, 0, true, false, 0, /*trusted=*/true,
                        /*confirmable=*/false);
        CHECK(st.anchorCol == 5 && st.latestCol == 5);
        CHECK(st.compositionEnd());
        CHECK(st.anchorCol == 5 && st.anchorRow == 2);
        // Anchor cell survives geometry change (derived rect).
        r = st.anchorRect(40, 10, 9, 18, 360, 180);
        CHECK(r.x() + r.width() <= 360 &&
              r.y() + r.height() <= 180);
    }


    // Outlier gate (boss 2026-12-25 candidate jumped right):
    // a far transient sample is pending, rejected when the
    // cursor returns; a stable far sample confirms after
    // kConfirmMs; composition freezes the confirmed anchor.
    {
        imestate::ImeState st;
        CHECK(st.cursorSample(5, 20, true, false, 0));
        // Transient excursion to the right edge.
        CHECK(!st.cursorSample(79, 0, true, false, 100));
        CHECK(st.lastSampleEvent ==
              imestate::SampleEvent::Pending);
        CHECK(st.anchorCol == 5 && st.anchorRow == 20);
        // Composition starting now freezes (5,20), not (79,0).
        CHECK(st.compositionStart(QStringLiteral("ni")));
        CHECK(st.anchorCol == 5 && st.anchorRow == 20);
        CHECK(st.compositionEnd());
        // Cursor returns near anchor: pending rejected.
        CHECK(st.cursorSample(6, 20, true, false, 130));
        CHECK(st.lastSampleEvent ==
              imestate::SampleEvent::Rejected);
        CHECK(st.anchorCol == 6 && st.anchorRow == 20);
        // Stable far move (new prompt): pending, then confirm
        // on re-sample after kConfirmMs.
        CHECK(!st.cursorSample(2, 23, true, false, 200));
        CHECK(st.anchorRow == 20);
        CHECK(!st.cursorSample(2, 23, true, false, 240));
        CHECK(st.anchorRow == 20);
        CHECK(st.cursorSample(2, 23, true, false,
                              200 + imestate::kConfirmMs + 10));
        CHECK(st.lastSampleEvent ==
              imestate::SampleEvent::Confirmed);
        CHECK(st.anchorCol == 2 && st.anchorRow == 23);
        // Trusted sample (paint-detected app-drawn cursor
        // following scroll) applies at once despite the row
        // jump, and is logged as TrustedFar.
        CHECK(st.cursorSample(2, 18, true, false, 400, true));
        CHECK(st.lastSampleEvent ==
              imestate::SampleEvent::TrustedFar);
        CHECK(st.anchorRow == 18);
        // Small typing moves apply at once.
        CHECK(st.cursorSample(4, 18, true, false, 410));
        CHECK(st.anchorCol == 4);
    }

    // Hidden parked far sample never time-confirms (boss
    // 2026-12-28: candidate jumped elsewhere during fast
    // agent streaming). Mid-frame the hidden cursor sits
    // wherever the last write ended; however long the chunk
    // gap, re-sampling it must not move the anchor. Only a
    // visible sample confirms, or trusted detection.
    {
        imestate::ImeState st;
        CHECK(st.cursorSample(2, 21, true, false, 0));
        // Mid-frame parked at the streaming text, hidden.
        CHECK(!st.cursorSample(60, 3, true, false, 100,
                               false, false));
        CHECK(st.pendingValid);
        CHECK(!st.cursorSample(60, 3, true, false,
                               100 + imestate::kConfirmMs + 500,
                               false, false));
        CHECK(st.anchorCol == 2 && st.anchorRow == 21);
        // Composition starting now freezes the input anchor.
        CHECK(st.compositionStart(QStringLiteral("ni")));
        CHECK(st.anchorCol == 2 && st.anchorRow == 21);
        CHECK(st.compositionEnd());
        // Same cell from a visible cursor does confirm.
        CHECK(st.cursorSample(60, 3, true, false,
                              1000 + imestate::kConfirmMs + 10,
                              false, true));
        CHECK(st.anchorCol == 60 && st.anchorRow == 3);
    }

    QApplication app(argc, argv);
    struct TestTerm : TerminalWidget {
        using TerminalWidget::inputMethodQuery;
    } term;
    term.resize(720, 432);
    term.show();
    QApplication::processEvents();
    auto query = [&] {
        return term.inputMethodQuery(Qt::ImCursorRectangle).toRect();
    };
    // Fill the first line exactly: cursor wrap-pending at right.
    term.feed(QByteArray(term.cols(), 'x'));
    QApplication::processEvents();
    r = query();
    CHECK(r.x() + r.width() <= term.width());
    CHECK(r.y() + r.height() <= term.height());
    // Hide cursor (DECTCEM off) mid-typing: anchor stays put.
    term.feed("\r\nhello");
    QApplication::processEvents();
    QRect before = query();
    term.feed("\x1b[?25l");
    QApplication::processEvents();
    CHECK(query() == before);
    // Move cursor; feed refreshes anchor without waiting for paint.
    term.feed("\x1b[?25h\x1b[5;10H");
    // Far jump confirms after the outlier gate (70ms).
    {
        QElapsedTimer t; t.start();
        while (t.elapsed() < 150)
            QApplication::processEvents(QEventLoop::AllEvents, 20);
    }
    r = query();
    CHECK(r.x() == 9 * term.cellWidthPx());
    CHECK(r.y() == 4 * term.cellHeightPx());

    // Attach regression: many lines, scrolled up, then pin to
    // bottom (snapshot path) -- cursor anchor at the last row.
    for (int i = 0; i < 60; ++i)
        term.feed(QByteArray("line ") + QByteArray::number(i) + "\r\n");
    term.feed("PS C:\\> ");
    QApplication::processEvents();
    QKeyEvent pgup(QEvent::KeyPress, Qt::Key_PageUp, Qt::ShiftModifier);
    QApplication::sendEvent(&term, &pgup);
    QApplication::processEvents();
    term.scrollToBottom();
    QApplication::processEvents();
    r = query();
    CHECK(r.y() >= (term.rows() - 2) * term.cellHeightPx());
    // Grid resize (host resized echo): cursor stays in bounds.
    term.setGridSize(40, 10);
    QApplication::processEvents();
    r = query();
    CHECK(r.x() + r.width() <= 40 * term.cellWidthPx());
    CHECK(r.y() + r.height() <= 10 * term.cellHeightPx());

    // Streaming + composition (boss report): pi output moves /
    // hides / wrap-parks the cursor while the IME candidate is
    // open; the anchor must stay frozen until commit/cancel.
    {
        struct TestTerm2 : TerminalWidget {
            using TerminalWidget::inputMethodQuery;
        } t2;
        t2.resize(720, 432);
        t2.show();
        t2.setFocus();
        QApplication::processEvents();
        t2.feed("prompt> ");
        QApplication::processEvents();
        t2.repaint();
        auto query2 = [&] {
            return t2.inputMethodQuery(Qt::ImCursorRectangle)
                .toRect();
        };
        QRect anchor = query2();
        CHECK(anchor.x() == 8 * t2.cellWidthPx());
        // Open composition (pinyin preedit, candidate showing).
        QInputMethodEvent preedit(
            QStringLiteral("ni"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t2, &preedit);
        CHECK(query2() == anchor);
        // pi-like streaming: spinner rewrites, cursor hidden,
        // parked wrap-pending at the right edge, moved around.
        const char *chunks[] = {
            "\x1b[?25l\r\x1b[2K⠋ Working… 1s",
            "\r\x1b[2K⠙ Working… 2s read app/terminal.cpp:100",
            "\x1b[10;1Hstreaming tokens with some text\r\n",
            "\x1b[?25h\x1b[1;80H", // right edge
            "\x1b[?25l\x1b[24;1Hstatus line rewritten in place",
        };
        for (const char *chunk : chunks) {
            t2.feed(chunk);
            QApplication::processEvents();
            t2.repaint();
            CHECK(query2() == anchor);
        }
        // Exactly-full line: wrap-pending cursor at right edge.
        t2.feed(QByteArrayLiteral("\x1b[5;1H") +
                QByteArray(t2.cols(), 'y'));
        QApplication::processEvents();
        t2.repaint();
        CHECK(query2() == anchor);
        // Preedit grows (user keeps typing): anchor unchanged.
        QInputMethodEvent longer(
            QStringLiteral("nihao"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t2, &longer);
        CHECK(query2() == anchor);
        // Commit unfreezes: anchor follows the cursor again.
        QInputMethodEvent commit;
        commit.setCommitString(QStringLiteral("你好"));
        QApplication::sendEvent(&t2, &commit);
        t2.feed("\x1b[?25h\x1b[3;6H");
        {
            QElapsedTimer t; t.start();
            while (t.elapsed() < 150)
                QApplication::processEvents(
                    QEventLoop::AllEvents, 20);
        }
        t2.repaint();
        r = query2();
        CHECK(r.x() == 5 * t2.cellWidthPx());
        CHECK(r.y() == 2 * t2.cellHeightPx());
        // Cancel path: compose, stream, empty preedit unfreezes.
        QInputMethodEvent again(
            QStringLiteral("zhong"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t2, &again);
        QRect anchor2 = query2();
        t2.feed("\x1b[?25l\x1b[20;40Hnoise");
        QApplication::processEvents();
        t2.repaint();
        CHECK(query2() == anchor2);
        QInputMethodEvent cancel(
            QStringLiteral(""), QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t2, &cancel);
        t2.feed("\x1b[?25h\x1b[4;4H");
        {
            QElapsedTimer t; t.start();
            while (t.elapsed() < 150)
                QApplication::processEvents(
                    QEventLoop::AllEvents, 20);
        }
        t2.repaint();
        r = query2();
        CHECK(r.x() == 3 * t2.cellWidthPx());
        CHECK(r.y() == 3 * t2.cellHeightPx());
    }

    // Palette IME routing (boss report v0.23.0): while the
    // command palette owns text input, terminal IME is
    // suspended -- composition/commit must not reach the
    // session; the palette QLineEdit (same window, child
    // overlay) receives it instead. Restore re-enables.
    {
        QWidget host;
        host.resize(800, 600);
        TerminalWidget term2(&host);
        term2.resize(800, 500);
        auto *edit = new QLineEdit(&host);
        edit->setAttribute(Qt::WA_InputMethodEnabled, true);
        edit->move(100, 8);
        host.show();
        term2.setFocus();
        QApplication::processEvents();
        QByteArray sent;
        QObject::connect(&term2, &TerminalWidget::inputBytes,
                         [&sent](const QByteArray &b) { sent += b; });
        term2.setImeSuspended(true);
        CHECK(term2.imeSuspended());
        CHECK(!term2.testAttribute(Qt::WA_InputMethodEnabled));
        CHECK(edit->testAttribute(Qt::WA_InputMethodEnabled));
        edit->setFocus(Qt::OtherFocusReason);
        QApplication::processEvents();
        CHECK(QApplication::focusWidget() == edit);
        // Misrouted commit to the terminal is swallowed.
        QInputMethodEvent stray;
        stray.setCommitString(QStringLiteral("误投"));
        QApplication::sendEvent(&term2, &stray);
        CHECK(sent.isEmpty());
        // Commit to the focused edit lands in the search box.
        QInputMethodEvent commit;
        commit.setCommitString(QStringLiteral("会话"));
        QApplication::sendEvent(edit, &commit);
        CHECK(edit->text() == QStringLiteral("会话"));
        CHECK(sent.isEmpty());
        // Restore: terminal IME works again.
        term2.setImeSuspended(false);
        CHECK(term2.testAttribute(Qt::WA_InputMethodEnabled));
        QInputMethodEvent ok;
        ok.setCommitString(QStringLiteral("好"));
        QApplication::sendEvent(&term2, &ok);
        CHECK(sent == QStringLiteral("好").toUtf8());
    }

    // Hidden-cursor drift (boss report v0.23.1 screenshot):
    // pi hides the hardware cursor permanently and draws its
    // own block, parking the hidden cursor at the input line
    // (bottom). The anchor must follow that parked position,
    // not stay at the initial (0,0) top-left. Also after a
    // palette suspend/restore cycle.
    {
        struct TestTerm3 : TerminalWidget {
            using TerminalWidget::inputMethodQuery;
        } t3;
        t3.resize(720, 432);
        t3.show();
        t3.setFocus();
        QApplication::processEvents();
        // pi-like: cursor hidden from the start, input at
        // bottom row (row 21 of 24), col 2.
        t3.feed("\x1b[?25l\x1b[22;3H");
        QApplication::processEvents();
        t3.repaint();
        QRect r3 = t3.inputMethodQuery(Qt::ImCursorRectangle).toRect();
        CHECK(r3.x() == 2 * t3.cellWidthPx());
        CHECK(r3.y() == 21 * t3.cellHeightPx());
        // Composition freezes at the bottom input, not (0,0).
        QInputMethodEvent pre(
            QStringLiteral("shi"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t3, &pre);
        CHECK(t3.inputMethodQuery(Qt::ImCursorRectangle).toRect() == r3);
        QInputMethodEvent commit3;
        commit3.setCommitString(QStringLiteral("是"));
        QApplication::sendEvent(&t3, &commit3);
        // Palette cycle: suspend, input moves (inverse fake
        // cursor at the new cell), restore; detection trusts
        // the new input instead of keeping a stale rect.
        t3.setImeSuspended(true);
        t3.feed("\x1b[?25l\x1b[23;5H\x1b[7m \x1b[27m\x1b[23;5H");
        QApplication::processEvents();
        t3.setImeSuspended(false);
        t3.repaint();
        r3 = t3.inputMethodQuery(Qt::ImCursorRectangle).toRect();
        CHECK(r3.x() == 4 * t3.cellWidthPx());
        CHECK(r3.y() == 22 * t3.cellHeightPx());
    }

    // Fast streaming mid-frame parked cursor (boss 2026-12-28
    // recurrence): pi's fake cursor is latched at the bottom
    // input; a feed chunk split mid-redraw parks the HIDDEN
    // cursor up in the streaming text. That sample must not
    // move the anchor -- not at feed time, not after the
    // confirm window, and composition must freeze at the
    // input. The frame completing (inverse cell back at the
    // input, possibly scrolled) re-trusts via detection.
    {
        struct TestTerm5 : TerminalWidget {
            using TerminalWidget::inputMethodQuery;
        } t5;
        t5.resize(720, 432);
        t5.show();
        t5.setFocus();
        QApplication::processEvents();
        // Input row 21, inverse fake cursor at col 2, hidden
        // hardware cursor parked on it.
        t5.feed("\x1b[?25l\x1b[22;3H\x1b[7m \x1b[27m\x1b[22;3H");
        QApplication::processEvents();
        t5.repaint();
        QRect input = t5.inputMethodQuery(Qt::ImCursorRectangle)
                          .toRect();
        CHECK(input.x() == 2 * t5.cellWidthPx());
        CHECK(input.y() == 21 * t5.cellHeightPx());
        // Mid-frame chunk: streaming text written, hidden
        // cursor parked at row 2 col 60, frame not complete.
        t5.feed("\x1b[3;61Hstreaming tokens");
        QApplication::processEvents();
        t5.repaint();
        CHECK(t5.inputMethodQuery(Qt::ImCursorRectangle)
                  .toRect() == input);
        // Chunk gap longer than the confirm window: still put.
        {
            QElapsedTimer t; t.start();
            while (t.elapsed() < 200)
                QApplication::processEvents(
                    QEventLoop::AllEvents, 20);
        }
        t5.repaint();
        CHECK(t5.inputMethodQuery(Qt::ImCursorRectangle)
                  .toRect() == input);
        // Composition freezes at the input, not the parked cell.
        QInputMethodEvent pre5(
            QStringLiteral("ni"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t5, &pre5);
        CHECK(t5.inputMethodQuery(Qt::ImCursorRectangle)
                  .toRect() == input);
        QInputMethodEvent cancel5(
            QStringLiteral(""),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t5, &cancel5);
        // Frame completes with input scrolled to row 19:
        // detected inverse cell is trusted immediately.
        t5.feed("\x1b[22;3H\x1b[20;3H\x1b[7m \x1b[27m\x1b[20;3H");
        QApplication::processEvents();
        t5.repaint();
        QRect moved = t5.inputMethodQuery(Qt::ImCursorRectangle)
                          .toRect();
        CHECK(moved.x() == 2 * t5.cellWidthPx());
        CHECK(moved.y() == 19 * t5.cellHeightPx());
    }

    // Resize + tab switch (show/hide) during/after composition:
    // anchor cell derives the rect from current geometry.
    {
        struct TestTerm4 : TerminalWidget {
            using TerminalWidget::inputMethodQuery;
        } t4;
        t4.resize(720, 432);
        t4.show();
        t4.setFocus();
        QApplication::processEvents();
        t4.feed("\x1b[?25l\x1b[20;10H"); // hidden, row19 col9
        QApplication::processEvents();
        t4.repaint();
        QInputMethodEvent pre4(
            QStringLiteral("zhong"),
            QList<QInputMethodEvent::Attribute>());
        QApplication::sendEvent(&t4, &pre4);
        QRect before = t4.inputMethodQuery(Qt::ImCursorRectangle)
                           .toRect();
        CHECK(before.x() == 9 * t4.cellWidthPx());
        CHECK(before.y() == 19 * t4.cellHeightPx());
        // Shrink widget mid-composition: rect stays in bounds,
        // anchor cell unchanged.
        t4.resize(360, 216);
        QApplication::processEvents();
        QRect shrunk = t4.inputMethodQuery(Qt::ImCursorRectangle)
                           .toRect();
        CHECK(shrunk.x() + shrunk.width() <= 360);
        CHECK(shrunk.y() + shrunk.height() <= 216);
        QInputMethodEvent commit4;
        commit4.setCommitString(QStringLiteral("中"));
        QApplication::sendEvent(&t4, &commit4);
        // Tab switch away and back: show re-samples the cursor.
        t4.hide();
        t4.feed("\x1b[?25l\x1b[5;5H");
        t4.show();
        QApplication::processEvents();
        QRect back = t4.inputMethodQuery(Qt::ImCursorRectangle)
                         .toRect();
        CHECK(back.x() == 4 * t4.cellWidthPx());
        CHECK(back.y() == 4 * t4.cellHeightPx());
        CHECK(t4.imeState() == imestate::State::Idle);
    }

    if (!failures)
        std::printf("ime_cursor_test: all checks passed\n");
    return failures ? 1 : 0;
}
