#pragma once
#include <QElapsedTimer>
#include <QFont>
#include <QHash>
#include <QImage>
#include <QPoint>
#include <QRect>
#include <QString>
#include <QVector>
#include <QWidget>
#include <cmath>
#include <optional>

#include "cursor_state.h"
#include "ime_state.h"
#include "inline_image.h"
#include "path_detect.h"
#include "session_actions_logic.h"
#include "word_delimiters.h"

class QLineEdit;
class QLabel;
class QTimer;
class QToolButton;

// Opaque libghostty-vt handles (vendor/libghostty-vt/include).
struct GhosttyTerminalImpl;
struct GhosttyRenderStateImpl;
struct GhosttyRenderStateRowIteratorImpl;
struct GhosttyRenderStateRowCellsImpl;
struct GhosttyKeyEncoderImpl;
struct GhosttyKeyEventImpl;
struct GhosttyMouseEncoderImpl;
struct GhosttyMouseEventImpl;
struct GhosttySelectionGestureImpl;
struct GhosttySearchImpl;
struct GhosttyRenderStateImageIteratorImpl;

// Terminal widget backed by libghostty-vt 1.0.2 (static): VT parsing,
// scrollback, alt screen, render-state snapshots, selection gestures,
// search, and key/mouse/paste/focus encoders come from the library.
// This widget owns rendering (Rosé Pine Dawn), the find bar, clipboard,
// plain-text URL detection, and Ctrl+click link opening.
//
// Inline images: Kitty graphics are parsed/stored by libghostty-vt
// (placements + decoded pixels via the render state and the kitty
// graphics storage; PNG payloads decode through the sys PNG callback
// registered here). The iTerm2 protocol (OSC 1337;File=) has no
// library support, so feed() scans for it (app/inline_image.h) and
// anchors decoded images to absolute scrollback rows.
class TerminalWidget : public QWidget {
    Q_OBJECT
public:
    explicit TerminalWidget(QWidget *parent = nullptr);
    ~TerminalWidget() override;
    void feed(const QByteArray &data, bool countPerf = true);
    void resetTerminal();
    // Restore a GhosttyBinary snapshot (local runnerd attach):
    // decode via libghostty-vt snapshot decoder and swap the
    // terminal handle. Returns false on decode failure (caller
    // falls back to VT feed).
    void setGridSize(int cols, int rows);
    // Recompute cols/rows from the widget's current size (call
    // before attach so the host snapshot is made for the real
    // grid, not the 80x24 default of a not-yet-laid-out pane).
    // Immediate: flushes any coalesced resize (below) so the
    // grid is exact at attach/snapshot time, never the trailing
    // debounce value.
    void syncGrid() { syncGridToWidget(true); }
    // True while a drag-resize grid change is coalesced and not
    // yet applied (diagnostics/tests; the trailing timer or
    // syncGrid() applies the exact final size).
    bool resizePending() const { return resizePending_; }
    void scrollToBottom();
    bool restoreGhosttySnapshot(const QByteArray &data);
    int cols() const { return cols_; }
    int rows() const { return rows_; }
    // Grid this widget wants (geometry-derived), vs cols_ which
    // may be a foreign controller's host grid. Take-over sends
    // the desired size.
    int desiredCols() const;
    int desiredRows() const;
    // Snapshot restore: the host reports the last printed char before
    // the unfinished tail (for REP). libghostty-vt tracks the preceding
    // grapheme itself for everything fed through feed(), so this is
    // only kept for API compatibility / diagnostics.
    void setPrecedingChar(const QString &ch) { preceding_ = ch; }
    QString precedingChar() const { return preceding_; }
    // Terminal settings (Settings -> 终端, instant apply). Mirrors
    // the official options that map onto libghostty-vt: line
    // height, scrollback lines, cursor style (program DECSCUSR
    // wins until reset) / blink (user setting is authoritative),
    // bell, copy-on-select,
    // paste confirmation, middle-click paste. Font family/size
    // stay on setTerminalFont; host-palette following is the main
    // window's call (it owns the per-host palettes).
    struct Settings {
        double lineHeight = 1.0;   // multiplier, 1.0..1.6
        int scrollbackLines = 10000;
        int cursorStyle = 0;       // 0 block, 1 underline, 2 bar
        bool cursorBlink = false;
        int bell = 0;              // 0 sound, 1 visual flash, 2 off
        bool copyOnSelect = false;
        bool pasteConfirm = true;
        bool middleClickPaste = true;
        bool showScrollbar = false; // boss default: hidden
        // Double-click word delimiters (libghostty-vt boundary
        // codepoints); empty = library defaults.
        QString wordDelimiters = worddelimiters::defaultDelimiters();
    };
    static Settings loadSettings();
    // Process-wide settings cache behind loadSettings()
    // (refreshed by applySettings); see terminal.cpp.
    static std::optional<Settings> &settingsCache();
    void applySettings(const Settings &settings);
    // Adaptive scrollback (v0.19.0, scrollback_budget.h): the
    // user setting above is the full allowance; the main window
    // assigns each pane an effective cap -- full for current-tab
    // panes, a shared reduced pool for background/placeholder
    // panes -- and restores the full setting before a pane
    // re-attaches. Defaults to the full user setting.
    void setScrollbackBudget(int lines);
    int effectiveScrollbackLines() const {
        return effectiveScrollbackLines_;
    }
    Settings settings() const { return settings_; }
    void bellEffect(); // BEL effect per settings (library callback)
    void setTerminalFont(const QFont &font);
    QFont terminalFont() const { return font_; }
    void setAutoCopy(bool on) { autoCopy_ = on; settings_.copyOnSelect = on; }
    // Path-click / paste context (batch B item 5): only a local
    // host's paths can be opened on this machine; remote paths
    // are copied with an honest tooltip instead of guessed at.
    // Shell flavour (for quoting pasted/dropped file paths) is
    // guessed from title/runtime/cwd; unknown = agent input.
    void setPathContext(bool localHost, const QString &cwd,
                        const QString &title, const QString &runtime,
                        bool isShell);
    // Program-reported current directory (OSC 7/9/1337 via
    // libghostty-vt DATA_PWD), decoded to a plain path; empty
    // when the program never reported one. Caller falls back
    // to the overview cwd (cwd_logic::choose).
    QString reportedDirectory() const;
    // Host terminal palette (Overview.terminalPalette): the
    // colours the host answers its agents' queries with, so output
    // is drawn against the background it was styled for. An
    // invalid palette (host sent none) falls back to the built-in
    // Rosé Pine Dawn. No-op when unchanged, so overview ticks and
    // tab switches never flicker.
    void setPalette(const session_actions_logic::Palette &palette);
    // Shell sessions render SGR bold as normal weight (boss:
    // bold keywords in terminal pages; agent pages keep bold)
    // and get left/right padding (below); agent TUIs (pi) pad
    // themselves, so agent sessions get neither.
    void setSuppressBold(bool on);
    bool suppressBold() const { return suppressBold_; }
    session_actions_logic::Palette palette() const { return palette_; }
    // Open the find bar (Ctrl+Shift+F, also dispatched by the main
    // window when focus is outside the terminal).
    void openFind();
    // Suspend terminal IME while a modal-ish overlay (command
    // palette / picker) owns text input: WA_InputMethodEnabled
    // off, any live preedit dropped, and InputMethod events
    // swallowed instead of committed into the session. Boss
    // report: palette search focused, but composition/commit
    // landed in the terminal underneath (Qt::Popup top-level
    // kept the IME context on the main window).
    void setImeSuspended(bool suspended);
    bool imeSuspended() const { return ime_.suspended(); }
    // IME state machine snapshot (diagnostics/tests).
    imestate::State imeState() const { return ime_.state; }
    int cellWidthPx() const { return cellW_; }
    qreal cellWidthExactPx() const { return cellWf_; }
    int cellHeightPx() const { return cellH_; }
    bool autoCopy() const { return autoCopy_; }
    // Perf diagnostics: counters/timings accumulated only while
    // perf instrumentation is enabled (perf_log.h; zero overhead
    // when off). Read by the perf summary logger and
    // tests/perf_bench.cpp; no UI surface.
    struct PerfStats {
        qint64 feedCalls = 0, feedBytes = 0, feedNs = 0;
        qint64 paintCalls = 0, paintNs = 0;
        qint64 updateRequests = 0; // feed()-driven update() calls
        // Dirty-row rendering (v0.18.0): rows actually redrawn
        // into the frame cache, full vs partial paint counts.
        qint64 paintRows = 0, paintFull = 0, paintPartial = 0;
    };
    PerfStats perfStats() const { return perf_; }
    void resetPerfStats() { perf_ = PerfStats(); }
    // Resident memory estimate for this pane: libghostty-vt
    // primary+alternate resident + image bytes, plus decoded
    // inline/Kitty images held Qt-side. A placeholder (reset)
    // pane reports near-empty, which is the lazy-attach saving.
    qint64 estimatedMemoryBytes() const;
    // Force the next paint to redraw every row (theme/resize/
    // selection/scroll fallbacks call this internally; exposed
    // for tests and the perf bench's full-paint baseline).
    void invalidateFrameCache() { forceFullPaint_ = true; }
    // Scrollable rows currently held (scrollback + screen).
    qint64 scrollbackRows() const;
signals:
    // userInitiated: key press / IME commit / paste, as opposed
    // to automatic DA/focus/colour-scheme replies.
    void inputBytes(const QByteArray &data,
                    bool userInitiated = false);
    void gridSizeChanged(int cols, int rows);
protected:
    void paintEvent(QPaintEvent *) override;
    void keyPressEvent(QKeyEvent *) override;
    void keyReleaseEvent(QKeyEvent *) override;
    void resizeEvent(QResizeEvent *) override;
    void wheelEvent(QWheelEvent *) override;
    void mousePressEvent(QMouseEvent *) override;
    void mouseMoveEvent(QMouseEvent *) override;
    void mouseReleaseEvent(QMouseEvent *) override;
    void mouseDoubleClickEvent(QMouseEvent *) override;
    void leaveEvent(QEvent *) override;
    void dragEnterEvent(QDragEnterEvent *) override;
    void dragMoveEvent(QDragMoveEvent *) override;
    void dropEvent(QDropEvent *) override;
    void contextMenuEvent(QContextMenuEvent *) override;
    bool event(QEvent *) override;
    bool eventFilter(QObject *watched, QEvent *event) override;
    QVariant inputMethodQuery(Qt::InputMethodQuery query) const override;
    void focusInEvent(QFocusEvent *) override;
    void showEvent(QShowEvent *) override;
    void hideEvent(QHideEvent *) override;
    void focusOutEvent(QFocusEvent *) override;
private:
    struct LinkSpan {
        int row = -1, startCol = 0, endCol = 0; // viewport coords, end excl.
        QString url;  // OSC 8 / plain-text URL (empty for paths)
        QString path; // plain-text file path (empty for URLs)
        bool isPath() const { return !path.isEmpty(); }
    };

    int cols_ = 80, rows_ = 24;
    int cellW_ = 9, cellH_ = 18;
    // Exact fractional cell width (font advance). cellW_ is its
    // rounding for libghostty geometry APIs, but painting must
    // position runs on the fractional grid: with Sarasa Fixed at
    // 11pt the advance is ~7.33px, so an integer 7px grid made
    // every run drift left inside itself and jump back at the
    // next run/CJK boundary -- irregular mixed CJK/Latin gaps.
    qreal cellWf_ = 9;
    // Left/right breathing room for shell sessions so the
    // first/last glyph never touches the window border (boss
    // 2026-12-24; pwsh prints flush, pi pads itself). All grid
    // x-positions go through xPx(); cols/mouse/IME subtract it.
    // suppressBold_ is exactly "is shell session" (set from
    // pane->isShell at every attach), so it gates the padding.
    int padX() const { return suppressBold_ ? 6 : 0; }
    int xPx(int col) const { return padX() + int(std::lround(col * cellWf_)); }
    // Text runs draw at the exact fractional origin, never the
    // rounded xPx(): run segmentation changes as the fake
    // (inverse-cell) cursor moves through agent input, and a
    // rounded segment origin shifts every following glyph by
    // round(s*W)-s*W -- letters visibly yield around the cursor
    // (boss 2026-12-24). Fractional origin makes a glyph's
    // position depend only on its column, not on segmentation.
    // Cell backgrounds keep rounded rects (crisp fills).
    qreal xPxF(int col) const { return padX() + col * cellWf_; }
    QRect cellRectPx(int col, int row, int colsWide = 1) const {
        return QRect(xPx(col), row * cellH_,
                     xPx(col + colsWide) - xPx(col), cellH_);
    }
    QFont font_;
    // Effective palette; valid=false means built-in fallback.
    session_actions_logic::Palette palette_;
    bool suppressBold_ = false;
    QString preceding_;
    // The one IME state machine (ime_state.h): composition,
    // overlay suspension and the candidate anchor cell.
    imestate::ImeState ime_;
    bool autoCopy_ = false;
    Settings settings_;
    int effectiveScrollbackLines_ = 10000; // see setScrollbackBudget
    QVector<uint32_t> wordBoundary_; // cached delimiter scalars
    // Blink phase is derived from elapsed time (never a
    // toggle counter a delayed/coalesced timer can skew);
    // applySettings re-bases the epoch so the cursor shows
    // immediately after a toggle. blinkTimer_ only schedules
    // the repaint that flips the derived phase.
    qint64 blinkEpochMs_ = 0;
    QTimer *blinkTimer_ = nullptr;
    // Held-latch / pending-anchor recheck (cursor_state.h,
    // ime_state.h): one timer, re-armed by whichever state
    // machine asked for a deadline repaint/re-sample.
    QTimer *cursorRecheckTimer_ = nullptr;
    // App-drawn ("fake") cursor latch (cursor_state.h): agent
    // TUIs (pi) hide the hardware cursor (DECTCEM) and paint
    // their own inverse / bg-coloured cell at the parked
    // position. Detection is per-paint during row collection,
    // but the latch holds the render decision through
    // transient mid-redraw misses/excursions so streaming
    // cannot flicker bar<->block (boss 2026-12-25).
    cursorstate::CursorLatch cursorLatch_;
    qint64 lastCursorHeldLogMs_ = -10000; // held-log throttle
    qint64 lastImeAnchorLogMs_ = -10000;  // anchor-log throttle
    qint64 bellFlashUntilMs_ = 0;
    PerfStats perf_;
    bool localHost_ = false;
    QString cwd_;
    pathdetect::Shell shell_ = pathdetect::Shell::Unknown;

    GhosttyTerminalImpl *term_ = nullptr;
    GhosttyRenderStateImpl *render_ = nullptr;
    GhosttyRenderStateRowIteratorImpl *rowIter_ = nullptr;
    GhosttyRenderStateRowCellsImpl *rowCells_ = nullptr;
    GhosttyKeyEncoderImpl *keyEnc_ = nullptr;
    GhosttyKeyEventImpl *keyEvent_ = nullptr;
    GhosttyMouseEncoderImpl *mouseEnc_ = nullptr;
    GhosttyMouseEventImpl *mouseEvent_ = nullptr;
    GhosttySelectionGestureImpl *gesture_ = nullptr;
    GhosttySearchImpl *search_ = nullptr;
    GhosttyRenderStateImageIteratorImpl *imageIter_ = nullptr;

    // Kitty image pixel cache, keyed by image generation (globally
    // unique, never reused; pruned to the placements of each paint).
    QHash<quint64, QImage> kittyCache_;
    // Animation playback: ticked once per paint, redraw scheduled
    // for the next frame time the library reports.
    QTimer *animTimer_ = nullptr;
    QElapsedTimer animClock_;

    // iTerm2 inline images (OSC 1337), anchored to absolute rows in
    // the scrollable area (scrollbar total/offset row space).
    inlineimage::Scanner inlineScanner_;
    struct InlinePlacement {
        QImage image;
        qint64 anchorRow = 0; // absolute row of the top edge
        int col = 0;
        int widthPx = 0, heightPx = 0;
        bool altScreen = false;
    };
    QVector<InlinePlacement> inlineImages_;

    // Cursor cell (viewport coords) from the last render
    // snapshot, for painting; the IME anchor lives in ime_.
    int cursorCol_ = 0, cursorRow_ = 0;
    bool cursorInViewport_ = true;

    // Mouse interaction state.
    bool selecting_ = false;     // local selection drag in progress
    bool escReleaseSwallow_ = false; // Esc press ate selection; eat its release too
    bool ctrlCReleaseSwallow_ = false;
    bool ctrlVReleaseSwallow_ = false;
    bool mouseForward_ = false;  // forwarding press/drag/release to the app
    bool scrollbarDrag_ = false;
    int scrollbarGrabOffset_ = -1;
    QRect scrollbarThumbRect() const;
    void scrollbarScrollTo(int y, int grabOffset = -1);
    int wheelAccum_ = 0;
    QTimer *autoscrollTimer_ = nullptr;
    // Feed-driven redraw coalescing (perf): at most ~60 fps while
    // output streams; hidden panes skip update() entirely and
    // repaint on show. VT state always advances in feed().
    QTimer *feedUpdateTimer_ = nullptr;
    bool paintDirty_ = false;
    qint64 lastPaintMs_ = -1000;
    void scheduleFeedUpdate();

    // Dirty-row rendering (v0.18.0): the cell layer (bg, text,
    // box drawing, images) renders into a frame cache; a paint
    // redraws only rows libghostty-vt marked dirty since the
    // last paint (plus one neighbour row each side for glyph
    // overflow), then blits the cache and draws overlays
    // (search, hover, cursor, bell, IME preedit) on top, so
    // blink/hover/preedit paints are blit-only. Full redraw on
    // resize/grid/font/theme/palette/selection/scroll/reset/
    // restore/show, when images are present (layering spans
    // rows), when the image set appears/disappears, or when
    // the render colors changed (OSC palette). The cache is
    // dropped on hide (lazy panes hold no framebuffer).
    QImage frameCache_;
    bool frameCacheValid_ = false;
    bool forceFullPaint_ = true;
    bool lastPaintHadImages_ = false;
    quint64 lastColorsHash_ = 0;
    bool lastColorsValid_ = false;
    // Dirty rows accumulated across render-state updates since
    // the last paint: refreshCursorPosition() also updates the
    // render state (consuming terminal dirty state), so paint
    // alone cannot rely on the library's dirty flags.
    QVector<bool> pendingDirtyRows_;
    bool pendingFullDirty_ = true;
    void updateRenderState();

    // Hover link (OSC 8 or plain-text URL) under the pointer.
    LinkSpan hoverLink_;
    bool ctrlHeld_ = false;

    // Find bar (child overlay, top-right).
    QWidget *findBar_ = nullptr;
    QLineEdit *findEdit_ = nullptr;
    QLabel *findCount_ = nullptr;
    bool findOpen_ = false;

    void createTerminal();
    void applyTerminalOptions();
    void applyTheme();
    void updateCellSize();
    // Resize coalescing (v0.20.0): a window drag fires a resize
    // per mouse move; applying each one reflows libghostty-vt,
    // forces a full paint and sends a host resize per grid step.
    // Visible-widget resizes therefore coalesce: at most one
    // grid application per kResizeCoalesceMs during the drag,
    // plus a trailing application kResizeTrailingMs after the
    // last move that recomputes from the widget's final size --
    // so the settled grid (and the host viewport / prompt) is
    // exact, never an intermediate step. Hidden widgets and
    // explicit syncGrid() (attach, snapshot, font change) apply
    // immediately.
    void syncGridToWidget(bool immediate = false);
    void applyGridFromWidget();
    static constexpr int kResizeTrailingMs = 60;
    static constexpr qint64 kResizeCoalesceMs = 150;
    QTimer *resizeTimer_ = nullptr;
    bool resizePending_ = false;
    qint64 resizePendingSinceMs_ = 0;
    bool viewportPinned() const;
    bool mouseTracking() const;
    bool altScreen() const;
    bool modeEnabled(int mode) const;

    // Input encoding (library encoders; false = nothing to send).
    bool encodeKey(QKeyEvent *event, bool release, QByteArray *out);
    bool encodeMouse(int action, int button, Qt::KeyboardModifiers mods,
                     const QPointF &pos, QByteArray *out);
    void sendFocus(bool gained);

    // Selection / clipboard / paste.
    bool refreshCursorPosition(); // render-state cursor -> IME sample; true if anchor moved
    // Record one render-state cursor sample into the IME
    // state machine (anchor rules live there).
    void imeNotify(const char *why); // log + IME re-query
    bool noteCursor(bool visible, bool inViewport, int x, int y);
    // Paint-detected app-drawn cursor cell: the only trusted
    // IME anchor sample (see ime_state.h header).
    void noteDetectedFakeCursor(int x, int y);
    void setGestureWordBoundaries(void *event) const; // GhosttySelectionGestureEvent
    void gesturePress(const QPoint &pos);
    void gestureDrag(const QPoint &pos);
    void gestureRelease(const QPoint &pos);
    bool hasSelection() const;
    QString selectionText() const;
    void copySelection();
    void clearSelection();
    void pasteClipboard();
    // Bracketed-paste-aware insertion (mode 2004 respected).
    void sendPasteText(const QString &text, bool confirmMultiline);
    void insertFilePaths(const QStringList &paths);
    // Local absolute path for a detected path, or empty when it
    // cannot be mapped safely (remote host, relative w/o cwd).
    QString resolveLocalPath(const QString &path) const;
    void activateLink(const LinkSpan &link, bool reveal,
                      const QPoint &globalPos);

    // Links.
    QString rowText(int viewportRow, QVector<int> *colOfChar) const;
    LinkSpan linkAt(const QPoint &pos) const;
    void updateHover(const QPoint &pos, Qt::KeyboardModifiers mods);

    // Find bar.
    void buildFindBar();
    void restyleFindBar();
    void closeFind();
    void runSearch(bool selectFirst);
    void searchStep(bool next);
    void refreshSearchMatches();
    QVector<QRect> searchHighlightRects(bool *selectedOut,
                                        QRect *selectedRect) const;

    // Inline images.
    void placeInlineImage(const inlineimage::Parsed &parsed);
    // One image to draw this paint, in widget pixels.
    struct ImageDraw {
        QImage image;
        QRect dest;
        QRect source; // empty = whole image
        int layer = 2; // GhosttyImageLayer: 0 below bg, 1 below text,
                       // 2 above text (iTerm2 images use 2)
    };
    QVector<ImageDraw> collectImages();

    QPoint cellAt(const QPoint &pos) const;
    bool gridRefAt(const QPoint &pos, void *outRef) const; // GhosttyGridRef*
};
