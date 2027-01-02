cmake_minimum_required(VERSION 3.21)
project(runner-qt CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)
set(CMAKE_AUTORCC ON)

find_package(Qt6 REQUIRED COMPONENTS Widgets Svg Network)

# Rust protocol core, built by cargo before cmake (see CI / README).
# Override with -DRQ_CORE_LIB=/path/to/librunner_qt_core.a if needed.
if(NOT RQ_CORE_LIB)
    if(WIN32)
        set(RQ_CORE_LIB "${CMAKE_SOURCE_DIR}/target/release/runner_qt_core.lib")
    else()
        set(RQ_CORE_LIB "${CMAKE_SOURCE_DIR}/target/release/librunner_qt_core.a")
    endif()
endif()

# libghostty-vt 1.0.2 static library, built by
# scripts/build-ghostty-vt.ps1 (Windows CI) / .sh (Linux) before cmake.
# Headers are vendored under vendor/libghostty-vt/include.
# Override with -DRQ_GHOSTTY_VT_LIB=/path/to/ghostty-vt-static.lib.
if(NOT RQ_GHOSTTY_VT_LIB)
    if(WIN32)
        set(RQ_GHOSTTY_VT_LIB
            "${CMAKE_SOURCE_DIR}/build/ghostty-vt/lib/ghostty-vt-static.lib")
    else()
        set(RQ_GHOSTTY_VT_LIB
            "${CMAKE_SOURCE_DIR}/build/ghostty-vt/lib/libghostty-vt.a")
    endif()
endif()
if(NOT EXISTS "${RQ_GHOSTTY_VT_LIB}")
    message(FATAL_ERROR
        "libghostty-vt static library not found: ${RQ_GHOSTTY_VT_LIB}\n"
        "Build it first: scripts/build-ghostty-vt.ps1 (Windows) or "
        "scripts/build-ghostty-vt.sh (Linux, needs zig 0.17.0).")
endif()

add_executable(runner-qt app/main.cpp app/settings.cpp app/picker.cpp app/palette.cpp app/tabs.cpp app/runnerd.cpp app/main_window.h app/terminal.cpp app/win_toast.cpp app/session_info.h app/title_tabs.h app/single_instance.h app/overview_diff.h app/icons.qrc)
target_include_directories(runner-qt PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(runner-qt PRIVATE GHOSTTY_STATIC)
target_link_libraries(runner-qt PRIVATE Qt6::Widgets Qt6::Svg Qt6::Network
                      "${RQ_CORE_LIB}" "${RQ_GHOSTTY_VT_LIB}")
# ---- exe slim (v0.20.0; NO UPX -- v0.16.4 proved it breaks
# startup with 0xc0000142 on a real machine) ----
# Whole-program optimization + dead-code elimination for the
# shipped exe only (tests keep fast incremental links):
# MSVC /GL + /LTCG, /Gy /Gw per-function/data sections so
# /OPT:REF can drop unreferenced code, /OPT:ICF folds identical
# COMDATs; GCC/Clang -ffunction-sections + --gc-sections and a
# stripped symbol table. The Rust core gets fat LTO + strip via
# [profile.release] in the workspace Cargo.toml. Qt modules are
# Widgets/Svg/Network, all used (Svg: QSvgRenderer icons;
# Network: updater + single-instance local sockets); image
# plugins JPEG/GIF/WebP are used by inline images. Plugins that
# are never used are excluded below, guarded by TARGET so a
# bundle without them still configures.
if(MSVC)
    target_compile_options(runner-qt PRIVATE /GL /Gy /Gw)
    target_link_options(runner-qt PRIVATE /LTCG /OPT:REF /OPT:ICF
                        /INCREMENTAL:NO
                        "/MAP:${CMAKE_BINARY_DIR}/runner-qt.map")
elseif(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(runner-qt PRIVATE
                           -ffunction-sections -fdata-sections)
    target_link_options(runner-qt PRIVATE
                        -Wl,--gc-sections -s)
endif()
# Unused static Qt plugins (v0.20.0): minimal platform (the app
# runs on windows/offscreen), non-Fusion styles (Fusion is
# forced in main and built into QtWidgets), image formats
# beyond the inline-image set (PNG built in; JPEG/GIF/WebP
# imported in main.cpp), the OpenSSL TLS backend (Windows
# updater HTTPS goes through Schannel), TUIO touch, and network
# -information backends (QNetworkInformation is never used).
# Everything the app needs stays: windows + offscreen platform
# (CI smoke), SVG icon engine, Schannel TLS, JPEG/GIF/WebP.
set(_unused_plugins "")
foreach(_unused_plugin IN ITEMS
        QMinimalIntegrationPlugin
        QWindowsVistaStylePlugin QModernWindowsStylePlugin
        QICOPlugin QTgaPlugin QTiffPlugin QIcnsPlugin QWbmpPlugin
        QOpensslBackendPlugin
        QTuioTouchPlugin
        QNetworkListManagerPlugin QWindowsNetworkInformationPlugin)
    if(TARGET Qt6::${_unused_plugin})
        list(APPEND _unused_plugins Qt6::${_unused_plugin})
    endif()
endforeach()
# Plugins the app must keep, named explicitly: calling
# qt_import_plugins at all can replace the default import set,
# and losing the platform plugin leaves QApplication blocked
# on a "no platform plugin" dialog at startup (CI smoke).
set(_needed_plugins "")
foreach(_needed_plugin IN ITEMS
        QWindowsIntegrationPlugin QOffscreenIntegrationPlugin
        QSvgIconPlugin QSchannelBackendPlugin
        QJpegPlugin QGifPlugin QWebpPlugin)
    if(TARGET Qt6::${_needed_plugin})
        list(APPEND _needed_plugins Qt6::${_needed_plugin})
    endif()
endforeach()
if(_unused_plugins OR _needed_plugins)
    # One call with the full lists: repeated qt_import_plugins
    # calls do not accumulate reliably.
    qt_import_plugins(runner-qt
                      INCLUDE ${_needed_plugins}
                      EXCLUDE ${_unused_plugins})
    message(STATUS "runner-qt: Qt plugins include "
                   "${_needed_plugins} exclude ${_unused_plugins}")
endif()

if(WIN32)
    file(WRITE "${CMAKE_BINARY_DIR}/runner-qt.rc"
         "IDI_ICON1 ICON \"${CMAKE_SOURCE_DIR}/app/icons/app-icon.ico\"\n")
    target_sources(runner-qt PRIVATE "${CMAKE_BINARY_DIR}/runner-qt.rc")
    # ntdll/kernel32: libghostty-vt (Zig) runtime; the rest: Rust core.
    target_link_libraries(runner-qt PRIVATE ws2_32 userenv bcrypt ntdll
                          kernel32 dwmapi comctl32 shell32 ole32 uuid
                          propsys runtimeobject dbghelp psapi)
    # (compiler_rt.obj is stripped from ghostty-vt-static.lib by
    # scripts/build-ghostty-vt.ps1: its weak helpers conflict with
    # Rust's compiler_builtins at MSVC link time, LNK1227.)
    set_target_properties(runner-qt PROPERTIES WIN32_EXECUTABLE ON)
endif()


enable_testing()

# Session title precedence: manual > agent > fallback (v0.23.0).
add_executable(session-title-logic-test tests/session_title_logic_test.cpp)
target_include_directories(session-title-logic-test PRIVATE app)
add_test(NAME session-title-logic COMMAND session-title-logic-test)

# Tab pin ordering / drag clamping (v0.22.0).
add_executable(tab-prefs-logic-test tests/tab_prefs_logic_test.cpp)
target_include_directories(tab-prefs-logic-test PRIVATE app)
add_test(NAME tab-prefs-logic COMMAND tab-prefs-logic-test)

# Settings nav shape (v0.21.0): 5 pages, merged sections.
add_executable(settings-logic-test tests/settings_logic_test.cpp)
target_include_directories(settings-logic-test PRIVATE app)
target_compile_definitions(settings-logic-test PRIVATE
    RQ_SOURCE_DIR="${CMAKE_CURRENT_SOURCE_DIR}")
add_test(NAME settings-logic COMMAND settings-logic-test)

# New-session menu lifetime regression: singleShot(0) create was
# pumped by menu.exec()'s nested loop, destroying the picker
# under its clicked() stack (crash picking cmd/PowerShell/agent,
# survived the v0.23.6 parent fix). Chosen-pattern + create.log
# rotation guards; widget sim opt-in via RQ_MENU_SIM (menu exec
# hangs under Windows offscreen).
add_executable(new-popup-lifetime-test tests/new_popup_lifetime_test.cpp)
target_include_directories(new-popup-lifetime-test PRIVATE app)
target_compile_definitions(new-popup-lifetime-test PRIVATE
    RQ_SOURCE_DIR="${CMAKE_CURRENT_SOURCE_DIR}")
target_link_libraries(new-popup-lifetime-test PRIVATE Qt6::Widgets)
if(WIN32)
    target_link_libraries(new-popup-lifetime-test PRIVATE dbghelp)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(new-popup-lifetime-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(new-popup-lifetime-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME new-popup-lifetime COMMAND new-popup-lifetime-test)

# findChat dangling-pointer regression (v0.23.13): QMap::value()
# temporary element addresses read as freed memory in
# attachPane/guessShell (boss crash dumps v0.23.12). Heap-churn
# stress + source guard.
add_executable(find-chat-lifetime-test tests/find_chat_lifetime_test.cpp)
target_include_directories(find-chat-lifetime-test PRIVATE app)
target_compile_definitions(find-chat-lifetime-test PRIVATE
    RQ_SOURCE_DIR="${CMAKE_CURRENT_SOURCE_DIR}")
target_link_libraries(find-chat-lifetime-test PRIVATE Qt6::Widgets Qt6::Svg)
add_test(NAME find-chat-lifetime COMMAND find-chat-lifetime-test)

# Pure-logic test for tab/split layout math (no Qt needed).
add_executable(tabs-logic-test tests/tabs_logic_test.cpp)
target_include_directories(tabs-logic-test PRIVATE app)
add_test(NAME tabs-logic COMMAND tabs-logic-test)

# Pure-logic test for palette fuzzy scoring / host switching.
add_executable(palette-logic-test tests/palette_logic_test.cpp)
target_include_directories(palette-logic-test PRIVATE app)
add_test(NAME palette-logic COMMAND palette-logic-test)

# Pure-logic test for auto-update version/throttle/checksum parsing.
add_executable(update-logic-test tests/update_logic_test.cpp)
target_include_directories(update-logic-test PRIVATE app)
add_test(NAME update-logic COMMAND update-logic-test)

# Pure-logic test for picker session status ordering (no Qt needed).
add_executable(session-sort-logic-test tests/session_sort_logic_test.cpp)
target_include_directories(session-sort-logic-test PRIVATE app)
add_test(NAME session-sort-logic COMMAND session-sort-logic-test)

# Pure-logic test for notification transition detection (no Qt needed).
add_executable(notify-logic-test tests/notify_logic_test.cpp)
target_include_directories(notify-logic-test PRIVATE app)
add_test(NAME notify-logic COMMAND notify-logic-test)


# Plain-text URL detection (QString only).
add_executable(url-detect-test tests/url_detect_test.cpp)
target_include_directories(url-detect-test PRIVATE app)
target_link_libraries(url-detect-test PRIVATE Qt6::Core)
add_test(NAME url-detect COMMAND url-detect-test)


# OSC 1337 inline-image scanning/sizing (QtCore only).
add_executable(inline-image-test tests/inline_image_test.cpp)
target_include_directories(inline-image-test PRIVATE app)
target_link_libraries(inline-image-test PRIVATE Qt6::Core)
add_test(NAME inline-image COMMAND inline-image-test)

# Inline images end to end: Kitty (RGBA + PNG) and OSC 1337 sequences
# fed into the real terminal widget, verified by grabbed pixels.
# Needs the libghostty-vt static lib, like the app.
add_executable(terminal-image-test tests/terminal_image_test.cpp
               app/terminal.cpp)
target_include_directories(terminal-image-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(terminal-image-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(terminal-image-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(terminal-image-test PRIVATE ntdll kernel32)
endif()
foreach(_pair IN ITEMS "QJpegPlugin JPEG" "QGifPlugin GIF"
                       "QWebpPlugin WEBP")
    string(REPLACE " " ";" _pair_list ${_pair})
    list(GET _pair_list 0 _img_plugin)
    list(GET _pair_list 1 _img_upper)
    if(TARGET Qt6::${_img_plugin})
        target_link_libraries(runner-qt PRIVATE Qt6::${_img_plugin})
        target_compile_definitions(runner-qt
                                   PRIVATE RQ_HAVE_${_img_upper}_PLUGIN)
        target_link_libraries(terminal-image-test
                              PRIVATE Qt6::${_img_plugin})
        target_compile_definitions(terminal-image-test
                                   PRIVATE RQ_HAVE_${_img_upper}_PLUGIN)
    endif()
endforeach()
# Static Qt: the offscreen platform plugin must be imported
# explicitly, or QApplication cannot start headless in CI.
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(terminal-image-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(terminal-image-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME terminal-image COMMAND terminal-image-test)

# Key encoding: Shift+Enter under Kitty flags, Ctrl+Enter LF.
add_executable(key-encoding-test tests/key_encoding_test.cpp
               app/terminal.cpp)
target_include_directories(key-encoding-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(key-encoding-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(key-encoding-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(key-encoding-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(key-encoding-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(key-encoding-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME key-encoding COMMAND key-encoding-test)

# Pure-logic test for titlebar tab width/drop math (no Qt needed).
add_executable(title-tabs-logic-test tests/title_tabs_logic_test.cpp)
target_include_directories(title-tabs-logic-test PRIVATE app)
add_test(NAME title-tabs-logic COMMAND title-tabs-logic-test)

# Pure-logic test for session actions / host palette (no Qt needed).
add_executable(session-actions-logic-test tests/session_actions_logic_test.cpp)
target_include_directories(session-actions-logic-test PRIVATE app)
add_test(NAME session-actions-logic COMMAND session-actions-logic-test)

# Perf harness (batch B item 7): background-pane attach/redraw CPU
# with pi-like streams. Manual run, prints numbers (not a ctest).
add_executable(perf-bench tests/perf_bench.cpp app/terminal.cpp)
target_include_directories(perf-bench PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(perf-bench PRIVATE GHOSTTY_STATIC)
target_link_libraries(perf-bench PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(perf-bench PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(perf-bench
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(perf-bench
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()

# Plain-text file-path detection + shell quoting (QtCore only).
add_executable(path-detect-test tests/path_detect_test.cpp)
target_include_directories(path-detect-test PRIVATE app)
target_link_libraries(path-detect-test PRIVATE Qt6::Core)
add_test(NAME path-detect COMMAND path-detect-test)

# Path click / file paste / drag-drop in the real terminal widget.
add_executable(terminal-path-test tests/terminal_path_test.cpp
               app/terminal.cpp)
target_include_directories(terminal-path-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(terminal-path-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(terminal-path-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(terminal-path-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(terminal-path-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(terminal-path-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME terminal-path COMMAND terminal-path-test)

# Agent auto-discovery catalog/PATH search (QtCore only).
add_executable(agent-discovery-test tests/agent_discovery_test.cpp)
target_include_directories(agent-discovery-test PRIVATE app)
target_link_libraries(agent-discovery-test PRIVATE Qt6::Core)
add_test(NAME agent-discovery COMMAND agent-discovery-test)

# Toast XML building (QtCore only; WinRT delivery is Windows-only).
add_executable(win-toast-test tests/win_toast_test.cpp app/win_toast.cpp)
target_include_directories(win-toast-test PRIVATE app)
target_link_libraries(win-toast-test PRIVATE Qt6::Core)
if(WIN32)
    target_link_libraries(win-toast-test PRIVATE shell32 ole32 uuid propsys runtimeobject)
endif()
add_test(NAME win-toast COMMAND win-toast-test)

# Double-click word delimiters: pure logic + real-widget selection.
add_executable(word-delimiters-test tests/word_delimiters_test.cpp)
target_include_directories(word-delimiters-test PRIVATE app)
target_link_libraries(word-delimiters-test PRIVATE Qt6::Core)
add_test(NAME word-delimiters COMMAND word-delimiters-test)

add_executable(terminal-word-test tests/terminal_word_test.cpp
               app/terminal.cpp)
target_include_directories(terminal-word-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(terminal-word-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(terminal-word-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(terminal-word-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(terminal-word-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(terminal-word-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME terminal-word COMMAND terminal-word-test)

# IME candidate anchor clamping + cursor refresh.
add_executable(ime-cursor-test tests/ime_cursor_test.cpp app/terminal.cpp)
target_include_directories(ime-cursor-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(ime-cursor-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(ime-cursor-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(ime-cursor-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(ime-cursor-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(ime-cursor-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME ime-cursor COMMAND ime-cursor-test)

# Box-drawing procedural rendering continuity.
add_executable(box-drawing-test tests/box_drawing_test.cpp app/terminal.cpp)
target_include_directories(box-drawing-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(box-drawing-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(box-drawing-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(box-drawing-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(box-drawing-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(box-drawing-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME box-drawing COMMAND box-drawing-test)

# Settings form-control geometry: uniform height/button width.
add_executable(settings-controls-test tests/settings_controls_test.cpp
               app/icons.qrc)
target_include_directories(settings-controls-test PRIVATE app)
target_link_libraries(settings-controls-test PRIVATE Qt6::Widgets Qt6::Svg)
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(settings-controls-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(settings-controls-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME settings-controls COMMAND settings-controls-test)

# Cursor blink setting vs program DECSCUSR.
add_executable(cursor-blink-test tests/cursor_blink_test.cpp
               app/terminal.cpp)
target_include_directories(cursor-blink-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(cursor-blink-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(cursor-blink-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(cursor-blink-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(cursor-blink-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(cursor-blink-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME cursor-blink COMMAND cursor-blink-test)

# Unread latch pure logic (no Qt needed).
add_executable(unread-logic-test tests/unread_logic_test.cpp)
target_include_directories(unread-logic-test PRIVATE app)
add_test(NAME unread-logic COMMAND unread-logic-test)

# Lazy attach decision logic (no Qt needed).
add_executable(memory-guard-logic-test tests/memory_guard_logic_test.cpp)
add_test(NAME memory-guard-logic COMMAND memory-guard-logic-test)

add_executable(controller-logic-test tests/controller_logic_test.cpp)
target_include_directories(controller-logic-test PRIVATE app)
add_test(NAME controller-logic COMMAND controller-logic-test)

add_executable(cwd-logic-test tests/cwd_logic_test.cpp)
target_include_directories(cwd-logic-test PRIVATE app)
add_test(NAME cwd-logic COMMAND cwd-logic-test)

add_executable(selection-geometry-logic-test
               tests/selection_geometry_logic_test.cpp)
target_include_directories(selection-geometry-logic-test PRIVATE app)
add_test(NAME selection-geometry-logic
         COMMAND selection-geometry-logic-test)
add_executable(scrollbar-logic-test tests/scrollbar_logic_test.cpp)
target_include_directories(scrollbar-logic-test PRIVATE app)
add_test(NAME scrollbar-logic COMMAND scrollbar-logic-test)


add_executable(lazy-attach-logic-test tests/lazy_attach_logic_test.cpp)
target_include_directories(lazy-attach-logic-test PRIVATE app)
add_test(NAME lazy-attach-logic COMMAND lazy-attach-logic-test)

# Pending create/split binding logic (#4, no Qt needed).
add_executable(pending-create-logic-test tests/pending_create_logic_test.cpp)
target_include_directories(pending-create-logic-test PRIVATE app)
add_test(NAME pending-create-logic COMMAND pending-create-logic-test)

# Custom shortcut binding logic (no Qt needed).
add_executable(shortcut-logic-test tests/shortcut_logic_test.cpp)
target_include_directories(shortcut-logic-test PRIVATE app)
add_test(NAME shortcut-logic COMMAND shortcut-logic-test)

# Perf toggle parsing + capped log rotation (QtCore only).
add_executable(perf-log-test tests/perf_log_test.cpp)
target_include_directories(perf-log-test PRIVATE app)
target_link_libraries(perf-log-test PRIVATE Qt6::Core)
add_test(NAME perf-log COMMAND perf-log-test)

# Dirty-row rendering: partial paint == full paint, pixel-exact.
add_executable(dirty-paint-test tests/dirty_paint_test.cpp
               app/terminal.cpp)
target_include_directories(dirty-paint-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(dirty-paint-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(dirty-paint-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(dirty-paint-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(dirty-paint-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(dirty-paint-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME dirty-paint COMMAND dirty-paint-test)

# Glyph-run cache: pixel equality vs drawText, admission, bounds,
# invalidation (QtWidgets only, header-only cache).
add_executable(glyph-cache-test tests/glyph_cache_test.cpp)
target_include_directories(glyph-cache-test PRIVATE app)
target_link_libraries(glyph-cache-test PRIVATE Qt6::Widgets)
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(glyph-cache-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(glyph-cache-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME glyph-cache COMMAND glyph-cache-test)

# Adaptive scrollback budget: plan math + real-widget retention.
add_executable(scrollback-budget-test tests/scrollback_budget_test.cpp
               app/terminal.cpp)
target_include_directories(scrollback-budget-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(scrollback-budget-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(scrollback-budget-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(scrollback-budget-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(scrollback-budget-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(scrollback-budget-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME scrollback-budget COMMAND scrollback-budget-test)

# Overview incremental diff (v0.20.0): classification + deep
# mission/archived equality. session_info.h pulls QSvgRenderer.
add_executable(overview-diff-test tests/overview_diff_test.cpp)
target_include_directories(overview-diff-test PRIVATE app)
target_link_libraries(overview-diff-test PRIVATE Qt6::Widgets Qt6::Svg)
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(overview-diff-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(overview-diff-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME overview-diff COMMAND overview-diff-test)

# Single-instance wake (v0.20.0): QLocalServer/QLocalSocket only.
add_executable(single-instance-test tests/single_instance_test.cpp app/single_instance.h)
target_include_directories(single-instance-test PRIVATE app)
target_link_libraries(single-instance-test PRIVATE Qt6::Core Qt6::Network)
add_test(NAME single-instance COMMAND single-instance-test)

# Resize debounce/coalesce (v0.20.0): real terminal widget,
# exact final grid, single host-resize emission per burst.
add_executable(resize-coalesce-test tests/resize_coalesce_test.cpp
               app/terminal.cpp)
target_include_directories(resize-coalesce-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(resize-coalesce-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(resize-coalesce-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(resize-coalesce-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(resize-coalesce-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(resize-coalesce-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME resize-coalesce COMMAND resize-coalesce-test)

# Emoji/symbol cell fitting: classification, fit math, digit
# position after ⚡ (real terminal widget).
add_executable(emoji-fit-test tests/emoji_fit_test.cpp
               app/terminal.cpp)
target_include_directories(emoji-fit-test PRIVATE include app
                           vendor/libghostty-vt/include)
target_compile_definitions(emoji-fit-test PRIVATE GHOSTTY_STATIC)
target_link_libraries(emoji-fit-test PRIVATE Qt6::Widgets Qt6::Svg
                      "${RQ_GHOSTTY_VT_LIB}")
if(WIN32)
    target_link_libraries(emoji-fit-test PRIVATE ntdll kernel32)
endif()
if(TARGET Qt6::QOffscreenIntegrationPlugin)
    target_link_libraries(emoji-fit-test
                          PRIVATE Qt6::QOffscreenIntegrationPlugin)
    target_compile_definitions(emoji-fit-test
                               PRIVATE RQ_HAVE_OFFSCREEN_PLUGIN)
endif()
add_test(NAME emoji-fit COMMAND emoji-fit-test)

# DPI-change refresh decision (200% remote return font restore).
add_executable(dpi-logic-test tests/dpi_logic_test.cpp)
target_include_directories(dpi-logic-test PRIVATE app)
add_test(NAME dpi-logic COMMAND dpi-logic-test)

# runnerd management decisions (boss 2026-12-31).
add_executable(runnerd-logic-test tests/runnerd_logic_test.cpp)
target_include_directories(runnerd-logic-test PRIVATE app)
add_test(NAME runnerd-logic COMMAND runnerd-logic-test)

# Terminal launch decision: native program/args/label on
# 本机+own daemon vs joined-command injection elsewhere.
add_executable(terminal-launch-logic-test
               tests/terminal_launch_logic_test.cpp)
target_include_directories(terminal-launch-logic-test PRIVATE app)
add_test(NAME terminal-launch-logic
         COMMAND terminal-launch-logic-test)
