// Convert the exact state at ATTACH, not a later session_capture.
#include <ghostty/vt.h>

typedef struct {
    uint8_t *screen;
    size_t screen_len;
    uint8_t *tail;
    size_t tail_len;
    bool alternate;
} Replay;

GhosttyResult runner_snapshot(const uint8_t *bytes, size_t len, Replay *out) {
    GhosttySnapshotDecoder decoder = NULL;
    GhosttyTerminal term = NULL;
    GhosttyFormatter fmt = NULL;
    GhosttyTerminalScreen screen = GHOSTTY_TERMINAL_SCREEN_PRIMARY;
    GhosttyFormatterFormat emit = GHOSTTY_FORMATTER_FORMAT_VT;
    GhosttyFormatterExtras extras = GHOSTTY_FORMATTER_EXTRA_MODES |
        GHOSTTY_FORMATTER_EXTRA_SCROLLING_REGION | GHOSTTY_FORMATTER_EXTRA_CURSOR |
        GHOSTTY_FORMATTER_EXTRA_STYLE | GHOSTTY_FORMATTER_EXTRA_CHARSETS;
    bool retain = true, trim = false;
    GhosttyResult rc;
#define CHECK(call) do { rc = (call); if (rc != GHOSTTY_SUCCESS) goto done; } while (0)
    CHECK(ghostty_snapshot_decoder_new_buf(NULL, &decoder, bytes, len));
    CHECK(ghostty_snapshot_decoder_set(decoder, GHOSTTY_SNAPSHOT_DECODER_OPT_RETAIN_CONTINUATION, &retain));
    CHECK(ghostty_snapshot_decoder_decode(decoder, &term));
    CHECK(ghostty_terminal_get(term, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen));
    out->alternate = screen == GHOSTTY_TERMINAL_SCREEN_ALTERNATE;
    CHECK(ghostty_formatter_terminal_new(NULL, &fmt, term));
    CHECK(ghostty_formatter_set(fmt, GHOSTTY_FORMATTER_OPT_EMIT, &emit));
    CHECK(ghostty_formatter_set(fmt, GHOSTTY_FORMATTER_OPT_TRIM, &trim));
    CHECK(ghostty_formatter_set(fmt, GHOSTTY_FORMATTER_OPT_EXTRAS, &extras));
    CHECK(ghostty_formatter_format_alloc(fmt, NULL, &out->screen, &out->screen_len));
    CHECK(ghostty_terminal_continuation_alloc(term, NULL, &out->tail, &out->tail_len));
done:
    if (fmt) ghostty_formatter_free(fmt);
    if (decoder) ghostty_snapshot_decoder_free(decoder);
    if (term) ghostty_terminal_free(term);
    return rc;
}
