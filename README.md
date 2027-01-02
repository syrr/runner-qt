# runner-qt

> **Disclaimer:** runner-qt is a simplified, personal customized
> client built for personal use only. It is **not affiliated with,
> endorsed by, or part of the official Runner project/repository**
> (yicheng47/runner). For the official client, use Runner itself.

A Qt desktop client for Runner, with a UI owned by its user instead of
the upstream GPUI app. Rust protocol core + Qt Widgets UI.

Minimal layout (v0.11.0, replacing the former left/right
sidebars): titlebar chat tabs over a full-window terminal;
sessions are opened from the + picker. Mission member
sessions and pending asks are visible (no feed/crew editing UI).
Frameless window + dialogs via `app/FramelessWin.h`.

## runner-term：Windows Terminal 本机和远端会话

独立 Windows 客户端，使用本机官方 `runnerd` 的命名管道，不启动守护进程，不读写 RunnerQt 的 `state.json`。本机无需配对；连接远端前先用官方 Runner 配对。已核对 Runner 0.22.3，管道为私有协议。

运行 CI 的 `runner-term-windows` 产物只需单个 exe。源码构建需在 x64 MSVC 开发环境先执行 `./scripts/build-ghostty-vt.ps1`，再执行 `cargo build --locked --release --bin runner-term`。本机的二进制快照由静态链接的 libghostty-vt 转为 VT，实时数据沿用同一次订阅，不轮询屏幕。无需 Qt。

```powershell
runner-term                               # 先选节点（本机置顶），再选会话
runner-term --list                        # 本机和已配对的远端节点
runner-term --node local                  # 跳过节点选择，直接显示本机会话
runner-term --node local --list           # 查看本机会话 ID
runner-term --node "Office PC" --session <ID或唯一前缀>
runner-term --node local --new pi --cwd D:\Code
runner-term --node local --shell --cwd "D:\My Projects"
runner-term --node "Linux" --new pi --cwd /home/me/code
```

会话菜单输入 `sh` 或 `pi` 即可新建，也可以直接输入 `pi D:\Code`、`sh D:\My Projects`、`pi /home/me/code`。第一个空格后的整段文字作为目标节点的工作目录传入，不在客户端执行命令。其他 Agent 用 `+ codex` 等。命令行 `--cwd` 只适用于新建，不会改变已有会话的目录。

输入序号选择，输入文字过滤，空行重置，`q` 退出。节点可用名称或唯一指纹前缀。已停止的会话先询问是否恢复；已结束的 Shell 请重新创建。标签标题为 `[本机] 会话标题` 或 `[节点名] 会话标题`，请允许 Windows Terminal 接受应用标题。

连接会**接管所选终端的输入和尺寸**，只连接可信节点。`Ctrl+C` 发送给会话，`Ctrl+]` 分离，不结束会话。连接中断后重新选择会话。

Windows Terminal 设置 → 打开 JSON 文件，在 `profiles.list` 中追加以下配置（按安装位置修改路径），用 `wt -p Runner` 打开。发布 zip 内含 `runner-term.exe`，CI 另提供独立的 `runner-term-windows` 产物；不随 Qt 客户端自动更新。

```json
{
    "name": "Runner",
    "commandline": "\"%USERPROFILE%\\.local\\bin\\runner-term.exe\"",
    "closeOnExit": "graceful"
}
```

## Status (prototype 0.23.10)

Working (pending device verification on Windows):
- Shortcuts own settings page (v0.23.10): nav is now
  终端 / 智能体 / 账户 / 通知 / 快捷键 / 关于; the 快捷键 page
  carries the full table below, About no longer shows a short
  list or a "完整快捷键表见 README" link.
- Settings reorder (v0.23.9, scheme B): nav was
  终端 / 智能体 / 账户 / 通知 / 关于 (Agents renamed 智能体).
  The Terminal page leads with grouped terminal settings
  （字体与配色 -> 光标 -> 选择与粘贴 -> 其他）, then terminal
  types, with 外观与启动 last. Notification event toggles are
  indented under the master in urgency order with sound
  separated; About carries a 诊断 section
  （通知身份 + 性能日志）.
- Agent fake-cursor blink (v0.23.8): agent TUIs (pi) hide the
  hardware cursor and draw their own inverse cell, which never
  blinked under the user's cursor-blink setting. That cell now
  blinks (off phase erases to plain text); a hidden cursor over
  plain text (less/htop) still does not.
- Create-flow crash fix + diagnostics (v0.23.7): menu actions
  only record the chosen work and run after menu.exec()
  returns (singleShot(0) was pumped by exec's nested loop,
  destroying the picker under its clicked() stack -- the
  create-terminal/agent crash that survived v0.23.6). Every
  create step logs to %APPDATA%\syrr\RunnerQt\create.log
  (capped); an unhandled-exception filter writes a minidump
  (crash-*.dmp) beside it.
- Fractional cell width (v0.23.5): painting positions text
  runs on the font's exact advance (e.g. Sarasa Fixed 11pt
  ~7.33px) instead of a rounded integer grid, which made
  mixed CJK/Latin spacing drift inside a run and jump at
  run boundaries. Cursor, IME anchor, mouse cell, search
  highlights and images use the same fractional grid.
- Tab design A (v0.23.4): the status dot is gone; the type
  icon carries the status colour (agent sparkle, terminal >_),
  name first with the node name as small suffix. Truncation:
  icon/close keep fixed slots (close faint on inactive tabs),
  node elides first and hides below 150px, title elides last;
  tooltip carries full title/type/node/status. Pin is an
  amber triangle in the top-left corner (overlay, no layout
  space),
  unread = orange icon + bold, active = highlight + bold.
- Switcher order (v0.23.4): Ctrl+Shift+K, the palette Chats
  submenu and the palette root session list put already-open
  sessions first, most-recently-used first (tab order for panes
  never focused this run); unopened sessions follow,
  status-sorted across nodes. Mission asks sit between the two
  groups, archived restore entries last. The + picker is
  unchanged (node-grouped, status-sorted, already-open greyed).
- IME state machine (v0.23.3): consecutive candidate-window
  bugs (right-edge jump, streaming flash, palette commit into
  session, top-left drift) were layered patches with scattered
  flags; now one state machine (app/ime_state.h: Idle /
  Composing / Suspended, anchor as a cell, derived rect) owns
  composition, overlay suspension and the anchor. Transitions
  log to %APPDATA%\syrr\RunnerQt\ime.log (capped, no composed
  text) for drift reports.
- IME anchor drift fix (v0.23.2): pi hides the hardware
  cursor and draws its own block, parking the hidden cursor
  at the input line; the IME anchor only sampled visible
  cursors, so it stayed at (0,0) and the candidate window
  drifted to the top-left. Anchor now follows the parked
  (hidden) cursor, re-samples at composition start, and
  re-queries after a palette overlay closes.
- Palette IME routing (v0.23.1): Ctrl+Shift+H/K/P palette
  (and the + picker) are child overlays of the main window,
  not Qt::Popup top-levels -- the popup kept the Windows
  IME context on the main window, so composition/commit
  landed in the terminal underneath while the search box
  had keyboard focus. Terminal IME is suspended while an
  overlay is open (late commits swallowed), restored on
  close; click-outside closes via the app event filter.
- Session title follows agent (v0.23.0): the tab/picker/
  palette name follows the agent/host-reported session
  title from overview updates (remote and local). Manual
  rename (right-click -> 重命名…) is now a local override
  persisted per session (host+session, QSettings
  tabs/prefs) that sticks over agent title changes;
  clearing the rename input or "恢复跟随会话标题"
  returns to following. The override is not sent to the
  host -- overwriting the agent title there would make
  clearing meaningless. Precedence (manual > agent >
  fallback) is pure logic in app/session_title_logic.h,
  unit-tested.
- Tab pin (v0.22.0): right-click a tab (or a picker
  session) to pin/unpin it -- pinned tabs stay left (amber
  pin marker), drag-reorder never crosses the
  pinned/unpinned boundary, and a newly opened pinned
  session joins the pinned prefix. The palette marks pinned
  sessions 已固定. Pin persists per session (host+session,
  QSettings tabs/prefs) across tab close and restart;
  ordering/clamping rules are pure logic in
  app/tab_prefs_logic.h, unit-tested. (Colour labels were
  removed in v0.23.38; legacy prefs are stripped on load.)
- Settings simplification (v0.21.0, terminal types moved
  v0.23.6): nav 7 -> 5 pages -- Appearance and terminal
  types (PowerShell/cmd/custom shells) live on the Terminal
  page, 智能体 (detected + custom) stands alone; the merged
  Terminal page scrolls.
  The low-frequency "Windows 通知设置" and "创建/修复通知
  快捷方式" buttons are gone: the WinRT toast shortcut is
  created/repaired automatically just after startup
  (idempotent, off the ctor path; first toast re-ensures).
  About shows only common shortcuts and links the full
  table below (## Shortcuts). Nav shape is data in
  app/settings_logic.h, unit-tested; palette settings
  entries follow the same list.
- Exe slim + overview/startup/resize/single-instance (v0.20.0):
  no UPX (proved 0xc0000142); instead MSVC /GL+/LTCG with
  /Gy /Gw + /OPT:REF,ICF for the shipped exe, Rust fat LTO +
  one codegen unit + stripped symbols, and unused static Qt
  plugins excluded (minimal platform, non-Fusion styles,
  ICO/TGA/TIFF/ICNS/WBMP image formats, OpenSSL TLS backend --
  updater HTTPS uses Schannel -- TUIO, network-information;
  windows+offscreen platform, SVG icon engine, Schannel and
  JPEG/GIF/WebP inline-image plugins stay). Qt modules stay
  Widgets/Svg/Network, all used. Overview ticks are now
  incremental (app/overview_diff.h): synthesis stays
  authoritative, but notifications observe only added/changed
  sessions, pane sync skips unchanged sessions (attach retry,
  prune-guard expiry and unread-while-viewed still checked
  every tick), palette applies only on change, and the
  titlebar/picker rebuild only when chats/missions/archived/
  palette actually changed -- an identical tick is synthesis +
  diff only. Startup: QNetworkAccessManager is lazy (updater
  only), the WinRT shortcut check defers to the first toast
  (process AUMID still set at startup), terminal settings load
  once per process instead of per pane, runnerIcon is cached,
  and the duplicate window-icon decode is gone; perf log gains
  a startup line (windowCtorMs). Resize: drag bursts coalesce
  (throttled ~6/s during a long drag, trailing application
  60 ms after the last move recomputes from the final widget
  size, so the settled grid and host viewport are exact);
  attach/snapshot/font/show flush immediately. Single
  instance: a second launch wakes the existing window over a
  QLocalServer pipe and exits (the
  update-restart launch waits to take over instead of waking
  the old process; Windows primary ownership is a named mutex
  because named pipes allow multiple servers). Measured (CI):
  exe 62.6 -> 62.2 MiB (65,272,320 bytes), zip 28,327,269 ->
  28,168,364 bytes; startup windowCtorMs=11 in the offscreen
  smoke (the first-launch wake probe must not retry -- that
  cost a measured 440 ms); long-drag resize test: 20 steps
  coalesced to 3 grid emissions, final grid exact.
- Glyph cache + adaptive scrollback (v0.19.0): text runs are
  shaped once with QTextLayout and their QGlyphRuns cached in
  one shared LRU (4096 entries / 8 MiB estimated, all panes);
  repaints draw cached glyphs instead of re-shaping via
  drawText. Admission is immediate on full paints and two-hit
  on dirty-row paints, so streaming one-off text (counters,
  spinners) stays on drawText and never churns the cache.
  Invalidated on terminal-font, palette/theme (incl. OSC
  palette) and device-pixel-ratio changes. CJK, emoji/ZWJ,
  combining marks and ligatures keep exact drawText shaping
  (pixel-equality tested, incl. DPR 1.25/2); box/block drawing
  stays procedural. An alpha atlas was rejected: it loses Qt's
  gamma-corrected blending against the cell background.
  Measured (Linux VM, perf-bench K/I): rich-content full paint
  4.76 -> 2.94 ms, log-content full paint 2.16 -> 1.70 ms,
  one-row partial 0.50 -> 0.43 ms. Scrollback: current-tab
  panes (both split halves) keep the full user setting;
  background/placeholder panes share a reduced pool
  (per pane min(256, setting, min(setting, 8192)/background
  panes)), so the total retained-line cap is at most
  2*setting + min(setting, 8192) however many tabs are open.
  Activation/attach restores the full setting before the
  snapshot arrives; settings changes rebalance every pane.
  Measured (perf-bench L, 8 panes fed 1 MiB each): cap lines
  80000 -> 11792, resident estimate 78.81 -> 12.50 MiB.
  libghostty-vt prunes at page granularity, so a 256-line cap
  retained 417 rows in tests (cap + screen + page slack).
- Input fast path + dirty-row rendering + IME freeze (v0.18.0):
  key input goes Qt -> core as raw bytes (new rq_input ABI 3,
  no QJsonObject/base64/QJsonDocument per key; host/session
  UTF-8 cached per pane), adjacent queued inputs for one
  session coalesce into one wire frame in the core (no timer,
  ordering vs resize/attach preserved, 256 KiB cap). Remote:
  remote wire JSON built directly (base64 once, one
  allocation), relay socket now TCP_NODELAY (Nagle added up to
  ~40 ms to key frames), channel poll adaptive 1 ms active /
  10 ms idle (was flat 15 ms). Local: daemon frames and UI
  commands share one channel, so input wakes the loop
  immediately (was drained only on a 250 ms frame timeout);
  INPUT frames written raw as before. Measured (Linux VM):
  Qt bridge construction 4.97 us -> 0 per 1 B key (27.5 us ->
  0 per 4 KiB paste); core wire build 1.69 us/18 allocs ->
  0.08 us/1 alloc per 1 B (6.9 us/20 -> 2.5 us/1 per 4 KiB).
  Rendering: cell layer renders into a frame cache, paints
  redraw only libghostty-vt dirty rows (+-1 neighbour for
  glyph overflow) and blit; search/hover/cursor/bell/IME
  preedit are overlays, so blink paints are blit-only. Full
  redraw on resize/grid/font/theme/palette/selection/scroll/
  reset/restore/show, with images present (layering spans
  rows), image-set transitions, or OSC color changes; cache
  dropped on hide (lazy panes hold no framebuffer).
  Partial-vs-full pixel equality regression-tested
  (tests/dirty_paint_test.cpp: text/box/CJK, streaming
  scroll, selection, search, blink, scrollback, palette,
  resize, Kitty image + delete, IME preedit/commit,
  hide/show). Measured 120x40: one-row change paint
  2.28 -> 0.41 ms (3 rows vs 37), nothing-dirty repaint
  1.98 -> 0.17 ms. IME: candidate anchor freezes at the
  last stable cursor cell for the whole composition --
  streaming output (cursor hidden/moved/wrap-parked at the
  right edge) neither moves it nor notifies the IME, and
  the preedit overlay stays at the frozen anchor; commit/
  cancel unfreezes. Simulated streaming+composition in
  tests/ime_cursor_test.cpp.
- Lazy attach + perf log (v0.17.0): only the current tab's panes
  (both split halves) attach; restored/background tabs are
  detached placeholders (terminal reset, scrollback freed,
  "未加载（切换到此标签时加载）") that attach on activation and
  repaint from the host snapshot -- local GhosttyBinary or remote
  VT replay, same paths as reopening. Switching away detaches
  (closeSession) and drops scrollback/selection/find state, so
  switching back costs a snapshot. Status/unread/notifications
  keep flowing via overview/status (independent of attach);
  markViewed still fires only on actual viewing. Reconnect,
  overview sync and status-resume attach current-tab panes only;
  in-flight snapshot/output for a backgrounded pane is dropped;
  closing a background tab sends no closeSession. Hidden perf
  instrumentation: env RUNNER_QT_PERF=1 (0 forces off) or
  Settings -> 关于 -> 性能日志 (default off, zero overhead while
  off -- no timers, no feed/paint timing, no summary timer).
  While on, %APPDATA%\syrr\RunnerQt\perf.log gets startup
  (tabs/panes/visible/background placeholders), attach/detach/
  snapshot (bytes, attach->snapshot ms), tab-switch and overview
  (chats, ms) lines plus a 5 s summary + per-pane lines
  (feed/paint calls/bytes/ms deltas, grid, scrollback rows,
  libghostty-vt resident memory estimate, attached vs
  placeholder); capped at 1 MiB, rotating to perf.log.1.
  Measured (tests/perf_bench.cpp, offscreen Linux VM): 8 panes
  holding scrollback after 1 MiB-class bursts = 73.51 MiB
  estimated, background 7 reset to placeholders = 7.20 MiB
  (saved 66.31 MiB, reset 5 ms); startup attach panes 8 -> 1
  (2 when the active tab is split); perf-off feed/paint counters
  stay 0. Background output feed/paint is now zero by
  construction (previously ~7.6 us/chunk feed, 0 paints).
- Box-drawing fix (v0.16.4): table borders (─│┌┬...) and block
  elements are drawn procedurally filling the whole cell, like
  Ghostty, instead of via font glyphs whose advance differs from
  the cell width and left per-cell gaps (borders looked dashed).
  Light/heavy/double/dashed/diagonal and block/shade/quadrant
  ranges covered; continuity regression-tested offscreen.
- UPX removed (v0.16.5): v0.16.4's UPX -9 packed exe passed CI
  offscreen smoke but failed to start on a real Windows machine
  (0xc0000142, DLL initialization failed). CI now ships the exe
  uncompressed. Bigger icon (v0.16.4) kept:
  Taskbar/app icon redrawn bigger: chevrons span ~76% of the
  canvas (was ~45% inside a dark tile that blended into dark
  taskbars), brightest chevron lifted to #f59e0b; titlebar
  brand-mark enlarged to match. Regenerate with
  scripts/make-icon.py.
- Attach size fix (v0.16.3): pwsh prompt/cursor split after
  connect -- local attach now carries the pane's real grid,
  resizes sent before the daemon assigns a subscriber are
  remembered and flushed with the snapshot instead of dropped,
  snapshot handling syncs the grid, pins to bottom and
  re-asserts the viewport, and host "resized" events are adopted.
- IME anchor fix (v0.16.2): candidate window no longer jumps to
  the window's right edge on remote sessions -- cursor position
  refreshes on feed/focus (not only paint), wrap-pending/hidden/
  scrolled cursors keep a clamped last-known-good cell inside the
  widget.
- Word delimiters (v0.16.1): Settings -> 终端 -> 双击选词分词符
  (Windows Terminal wordDelimiters style), defaulting to
  space ,(){}[]'"，。"";：；【】｛｝（）; wired to libghostty-vt's
  native selection-gesture boundary codepoints, reset button,
  empty = library defaults. Triple-click line selection unchanged.
- Palette speed + hierarchy (v0.16.0): Ctrl+Shift+P shows
  instantly (items built after show; agent discovery cached
  60 s instead of a full PATH scan per host; tinted icons
  cached). Palette root is a menu (switch session / Computers /
  Chats / Settings / New second-level lists, Esc/Backspace back)
  with sessions+actions still directly searchable.
  Ctrl+Shift+K switches session (official Runner), Ctrl+Shift+H
  computers. Local-process sessions restored from GhosttyBinary
  snapshot while hidden now repaint on tab switch. Taskbar icon
  artwork fills the canvas (multi-size ICO 16-256). Settings
  controls unified (QDoubleSpinBox styled like QSpinBox, fixed
  240px form controls).
- WinRT toast + settings parity (v0.15.0): notifications are real
  Windows toasts (Action Center) via raw WinRT COM -- no C++/WinRT
  dependency in the static build. Identity is a Start Menu shortcut
  `RunnerQt.lnk` carrying AppUserModelID `syrr.RunnerQt`, created on
  first run and repairable in Settings -> 关于； that shortcut is the
  only shell state written (no registry keys, no COM activator, so
  clicking a toast after the app exited launches the exe without a
  session argument). Clicking while running foregrounds the window
  and opens the session; any WinRT failure falls back to an in-app toast. Settings now apply instantly everywhere (no OK/Cancel,
  no hint paragraphs) and mirror the official options in scope:
  terminal font/size, line height, cursor style/blink (program
  DECSCUSR still wins until reset), scrollback presets, bell
  (sound/visual/off), follow-host palette, copy-on-select, paste
  confirmation, middle-click paste; per-kind notification toggles
  + sound + Windows notification settings; restore-tabs toggle.
  Agents page auto-discovers the official catalog (Claude Code,
  Codex, Antigravity, pi, Copilot, Cursor, OpenCode, Grok, TRAE,
  oh-my-pi) from PATH/PATHEXT + known per-user install dirs,
  refreshed on Settings open, with detected path / not-found and
  enable toggles (disabled agents leave every picker). The picker
  new-session menu and command palette list enabled agents,
  filtered to detected ones for the local/self node; remote nodes
  keep all enabled (remote protocol has no installed-runtime
  list). Custom agents/terminals unchanged.
- File paths + perf (v0.14.0): Ctrl+click a path in terminal
  output (Windows drive/UNC/Unix/~/relative, `:line:col` suffix
  stripped, quoted paths may contain spaces; unquoted stop at
  whitespace) — local-host paths that exist here open, Ctrl+Shift+
  click reveals in Explorer, right-click offers open/reveal/copy;
  remote or non-existent paths are copied with a tooltip saying
  so (never guessed/mapped). Hover shows the action. Pasting
  files copied in Explorer, or drag-dropping files onto the
  terminal, inserts shell-quoted paths (PowerShell single-quote /
  cmd double-quote / POSIX single-quote guessed from session
  title/runtime/cwd; agent sessions get POSIX-style quoting) via
  bracketed paste when the program enabled it. Known limit: cmd
  still expands %VAR% inside double quotes.
  Perf measured first (tests/perf_bench.cpp, offscreen Linux VM,
  120x40, pi-like streams): 7 background (hidden-tab) panes fed
  600 chunks each = 0 paints, ~7 us/chunk (~0.1% of a core at
  20 chunks/s/pane); 1 MiB burst x7 hidden ~80 ms feed; 512 KiB
  attach replay ~2.5 ms. The measured problem was the visible
  pane: full repaint ~7.6 ms (one drawText+QString per cell), so
  streaming at 20 chunks/s cost ~15% of a core in paint alone.
  Fixes: text runs batched by style (~2.1-2.5 ms/repaint, ~3x),
  feed-driven redraw coalesced to ~60 fps (600-chunk burst:
  600 paints -> 1), hidden panes skip update()/search refresh
  and repaint on show (VT state always advances).
- Mission visibility + host palette + session actions (v0.13.0):
  Overview.missions member sessions/shells and pending asks show
  in the + picker (mission header with phase, ask rows opening
  the asker's session), command palette, tab tooltips and the
  existing needsYou status/notification chain (an ask forces its
  asker to needsYou; zero extra requests — remote overview
  already carries missions; local node synthesizes them via
  mission_list + mission_status on the pipe, capped at 50).
  Terminal colours follow Overview.terminalPalette per host/pane
  (background/foreground/cursor/cursor-accent/selection/ANSI 16,
  dark/light scheme report follows luminance; unchanged palettes
  never repaint); hosts without one (older hosts, local daemon —
  it has no palette getter) keep Rosé Pine Dawn. Picker/tab
  context menus gain Fork / Restart / Stop (confirm when
  destructive) via remote fork/restart/stop or local
  session_fork/session_restart/session_stop; restart retargets
  the open tab. Archived-session restore is local-only
  (session_list_archived + session_unarchive, picker 已归档
  section): the remote protocol has no archived listing or
  unarchive action, so remote nodes don't offer it. Shells never
  offer fork/restart; mission members don't offer archive
  (that is crew editing).
- Delegate by default (companion mode removed 2026-12-29):
  the GUI holds no account credential of its own. The own
  daemon can enroll its own identity with the hub when
  explicitly started in Settings -> 账户 -> 自有身份注册
  (device-code flow: user code + browser approval + account
  confirmation; default not enrolled, companion host
  default off, credential only in the daemon identity
  store). Enrolling adds this machine to the account as a
  second computer, separate from the official Runner login.
  The 本机 node and all remote nodes ride the local runnerd
  over its named pipe as client "runner-qt" (never "app").
  runnerd management (2026-12-31): the pipe is probed first
  and an answering daemon is left alone; otherwise RunnerQt
  starts runnerd.exe from beside its own exe, copying it
  (plus ConPTY companions) from an official Runner install
  when missing there, or -- explicit Settings -> 账户 action
  only -- downloads the official upstream installer (no
  standalone runnerd.exe asset exists upstream), verifies
  its SHA-256, silently installs it and copies the daemon
  binary over. Settings -> 账户 shows process/IPC status
  and offers start / takeover restart (refused by runnerd
  while the official app is connected). Remote access uses only the allowlisted
  use-level ops (`remote_status`, `remote_computers`,
  `remote_overview`, `remote_follow`, `remote_request`,
  `remote_pair`); account/trust/route management stays in the
  official Runner. Local sessions list / attach
  (GhosttyBinary snapshot restore) / input / resize / create
  chat+shell / archive / rename / resume / status +
  notifications. Daemon restart / update takeover reconnects
  and re-attaches open tabs.
  本机 toggle in Settings -> 账户 (default on; off stops the
  local overview/notifications, delegate remote keeps working
  over the same pipe). The delegate self computer is the same
  node as 本机: while 本机 is on it is never followed as a
  remote, so sessions/notifications keep one identity.
- Titlebar tabs + session picker: tabs (status dot, chat name,
  node name, close ×) scroll horizontally in the titlebar with
  the + button fixed left of Settings; + opens a picker popover
  (search, nodes grouped local -> online paired -> online
  unpaired -> offline with 直连/中继/离线 labels, sessions
  status-sorted with iOS status colors, already-open marked,
  node-row + creates pi/Codex/Claude Code/custom agent preset or
  PowerShell/cmd/custom terminal). No Files/Changes panel
  (remote protocol has no file-list/diff request; upstream
  desktop shows "files aren't available here" for remote nodes
  too, yicheng47/runner#1778)
- Center terminal: **libghostty-vt 1.0.2** (static, Zig-built in CI
  from the official tarball + deps, sha256-verified; headers vendored
  under `vendor/libghostty-vt/`, search/selection/input_encode/
  kitty_graphics features on) — full VT parsing, scrollback
  (10000 lines), alt
  screen, host terminal palette (Rosé Pine Dawn fallback), IME commit + candidate rect,
  snapshot replay, device-query replies (DA/CPR/OSC) via write-pty,
  OSC 52 clipboard write, focus reporting
- Terminal interaction: selection (drag / double-click word /
  triple-click line / Ctrl+Shift+A, Shift forces local selection
  while mouse reporting is on, drag autoscroll), copy Ctrl+Shift+C
  (Ctrl+C stays SIGINT; optional auto-copy in Settings -> 终端）,
  paste Ctrl+V (Ctrl+Shift+V also) / right-click menu / middle-click with
  bracketed paste and multi-line confirmation, Ctrl+Shift+F find bar
  (Ctrl+F passes through to the VT)
  (library search over scrollback, match count, highlights,
  Enter/Shift+Enter, Esc closes), links (OSC 8 + plain-text URL
  detection, Ctrl+click opens, hover underline/pointer), mouse
  reporting + wheel forwarding via the library encoders
  (SGR/X10/UTF8/URxvt/SGR-Pixels), Shift+wheel / Shift+PageUp/Down
  local scrollback
- Inline images in the terminal: Kitty graphics protocol via
  libghostty-vt (placements, layers/z-order, source rects, virtual
  placeholder placements, animation ticking, delete commands,
  scrollback movement all from the library; raw RGB/RGBA/gray and
  PNG payloads — PNG decoded through the library's sys callback
  with QImage; direct transmission only, file/temp/shared-memory
  media stay at the library's secure defaults) plus iTerm2
  OSC 1337;File=...;inline=1 (no library support, so the widget
  scans the stream itself: width/height in cells/px/%, aspect
  preservation, doNotMoveCursor, any QImage-decodable format,
  anchored to absolute scrollback rows; limits: ED clear and
  resize reflow don't move/remove OSC 1337 images, anchors can
  drift after the 10000-line scrollback trims, at most 32 kept).
  Sixel is not supported by libghostty-vt 1.0.2 and is not drawn
- Resume stopped sessions; markViewed on open
- Session tabs + split view: clicking a session in the picker
  opens/focuses its tab (one pane per session window-wide); tabs
  show status dot + chat name + node name, close via × /
  middle-click / Alt+W (detach only, the session keeps running;
  Ctrl+W passes through to the VT for delete-word — Alt+W
  reserved knowingly for close-tab),
  drag to reorder, Ctrl+Tab / Ctrl+Shift+Tab cycle. Each tab can
  split into two panes side by side or stacked (tab/picker
  context menu, Ctrl+Shift+\ / Ctrl+Shift+- with a session
  chooser; a session open in another tab moves
  into the split, splitting an already-split tab replaces the
  unfocused pane). Split panes have a header strip (status dot,
  title, close-pane ×), the focused pane gets an accent top
  border, Ctrl+Shift+W closes the focused pane, Ctrl+Shift+[ / ]
  switch pane focus, tab context menu can unsplit / close others.
  Only the current tab's panes stay attached (lazy attach,
  v0.17.0 above); background tabs are placeholders whose
  status/unread still update. Open tabs, split arrangement/sizes, active tab
  and focused pane persist in QSettings and restore on restart —
  panes whose session no longer exists are pruned when their
  host's overview arrives, offline hosts keep their tabs waiting
- Command palette + host switcher + shortcut parity:
  `Ctrl+Shift+P` opens a frameless fuzzy palette over every
  session on every node (title/project/cwd, status hint) and
  actions (switch node, new pi/Codex/Claude Code/custom agent preset
  or PowerShell/cmd/custom terminal per online node, split,
  close tab/pane, unsplit, close other tabs, tab/pane cycling,
  terminal find, session picker, settings, shortcut list, test
  notification, refresh nodes); `Ctrl+Shift+H` is the host
  switcher (node order: local -> online paired -> online
  unpaired -> offline) — Enter focuses the node's active/open
  session, else the session most needing attention
  (needsYou/unread, error, working, starting, idle, stopped);
  offline/unpaired/empty nodes toast (unpaired starts PIN
  pairing); `Alt+1`..`Alt+9` and `Ctrl+1`..`Ctrl+9` jump to the tab with that
  1-based index (9 is the ninth tab, not the last). Both popups
  are keyboard-first (type to filter, arrows or Ctrl+N/P, Enter,
  Esc, click-outside closes). Reserved shortcuts are dispatched
  centrally before the focus widget, so the terminal cannot
  swallow them, while non-reserved keys (plain Ctrl+letter such
  as Ctrl+C/D/L/P) still reach the terminal untouched; in an
  editable text field only palette/host/settings fire,
  and a modal dialog disables the main-window shortcuts. The
  full list lives in Settings -> 关于
- Auto-update via GitHub Releases (syrr/runner-qt): startup check
  at most once a day (toggle in Settings -> 关于， default on;
  offline fails silently) plus manual check there and
  in the command palette. A rate-limited (403/429) or unreachable
  direct GitHub API check automatically falls through the mirrors
  prefixing the same API URL (gh-proxy.com, gh-proxy.org,
  ghfast.top); mirror responses must carry the canonical official
  asset URLs and their hash is re-fetched from the published
  .sha256 asset (direct first). A check that finds a newer release
  downloads it immediately (a dismissed version is skipped by
  the startup check; a manual check overrides) through the
  domestic mirrors (gh-proxy.com, gh-proxy.org, ghfast.top) with direct-GitHub fallback, with the
  progress bar + cancel inline in Settings -> 关于 (no download
  button, no progress dialog) and a banner (dismiss per version)
  plus Settings badge; the zip must match the published SHA-256
  (asset digest / runner-qt-windows.zip.sha256 / release notes)
  or it is discarded. Nothing installs silently: after download
  + verify a 「重启」 button appears in Settings -> 关于 (banner:
  重启更新); clicking it replaces the exe (old kept as
  runner-qt.exe.old-v<version> for manual rollback; any failure
  before the new exe runs renames it back) and restarts
- Own-daemon tray icon (status / open GUI / stop daemon); closing the
  GUI leaves the daemon running
- Windows notifications (WinRT toast) on session transitions across
  paired nodes: task complete (working/starting -> idle or new
  unread), needsYou, error. Fed by the existing overview/status
  events only (no extra hub requests); first sight is baseline (no
  replay), duplicates deduped, the session being viewed does not
  notify, click opens the session. Toggle + test button in
  Settings -> 通知 (default on, instant save)

Stubbed / missing:
- No Files/Changes view (protocol limit above, #1778); no markdown preview
- Mission/crew sessions are not listed
- This machine itself （本机） shows no chats: the client never
  serves as a host, same as the iOS client

Hub communication is the official Runner's: RunnerQt makes
no hub requests of its own. Delegate directory/overview/
follow/request/pair calls go through the local runnerd pipe
within the desktop client's scope; no extra polling.

## State file

Only the 本机 on/off preference lives in
`%APPDATA%\RunnerQt\state.json` (Windows) /
`~/.config/RunnerQt/state.json` (Linux), mode 0600 on Unix.
Override with `RUNNER_QT_STATE`. A legacy companion state
file is migrated on load: identity/credential/pairings are
stripped from disk (the old RunnerQt device itself must be
removed in the official Runner/account; qt cannot unregister
it under the delegate allowlist).

## Pairing flow

1. Sign in and manage nodes in the official Runner; keep it
   running. RunnerQt lists its delegate directory.
2. In the + picker, click an unpaired online node → enter the
   6-digit PIN from that host's Runner Settings → Remote access
   (delegate `remote_pair`). Unpairing is official-Runner only.
3. Click a chat in the picker to attach; node-row + creates one
   on that node (choose agent/terminal, then confirm the
   auto-filled working directory); right-click a chat (picker
   or tab) to rename/archive/resume.

## Build (Windows)

CI does this; locally:

```powershell
.\scripts\build-ghostty-vt.ps1   # downloads Zig 0.17.0 + libghostty-vt 1.0.2, builds static lib
cargo build --release
cmake -S . -B build -G Ninja -DCMAKE_PREFIX_PATH=<vcpkg_installed>\x64-windows-static-md
cmake --build build
```

Qt comes from the prebuilt static bundle
[o3ku/qt-static](https://github.com/o3ku/qt-static) in CI.
CI artifact: `runner-qt-windows.zip` (single static exe).

## UI

Light theme after upstream Runner Light. Shortcuts:
`Ctrl+Shift+P` command palette, `Ctrl+Shift+H` host switcher,
`Alt+1`..`Alt+9` / `Ctrl+1`..`Ctrl+9` jump to tab by index, `Ctrl+,` opens
settings (UI/terminal font, notifications, account/nodes,
custom agent presets/terminals, persisted); `Ctrl+Tab` /
`Ctrl+Shift+Tab` cycle session tabs, `Alt+W` closes the tab,
`Ctrl+Shift+Z` restores the most recently closed tab (repeat to walk
back through close history, splits included; in-memory only),
`Ctrl+Shift+X` stops the focused session (with confirmation,
removing its tab; the session is kept) and
`Ctrl+Shift+R` resumes it when stopped (official Runner parity),
`Ctrl+Shift+\` / `Ctrl+Shift+-` split right/down,
`Ctrl+Shift+W` closes the focused pane, `Ctrl+Shift+[` /
`Ctrl+Shift+]` switch pane focus, `Ctrl+Shift+F` terminal find.
`Ctrl+W` / `Ctrl+F` pass through to the VT.
Settings -> 关于 shows the common ones; the full table is
below. Window geometry and the
tab/split layout persist across restarts.

## Shortcuts

| Shortcut | Action |
|---|---|
| Alt+T（可自定义） | 新建 cmd 终端标签（设置 → 快捷键可改/禁用；另可绑定新建 shell / pi） |
| Ctrl+Shift+P | 命令面板（菜单：切换会话 / Computers / Chats / 设置 / 新建） |
| Ctrl+Shift+K | 切换会话（分组面板：已打开 / 本机 / 各节点） |
| Ctrl+N | 新建会话（+ 同面板，按节点分组：智能体 / 终端） |
| Ctrl+Shift+H | 切换节点（本机 → 在线已配对 → 在线未配对 → 离线） |
| Alt+1…9 / Ctrl+1…9 | 跳到第 1…9 个标签（按标签顺序，9 是第九个） |
| Ctrl+Tab / Ctrl+Shift+Tab | 下一个 / 上一个标签 |
| Alt+W | 关闭当前标签（仅分离，不结束会话） |
| Ctrl+Shift+Z | 恢复最近关闭的标签（连按逐个恢复，含分屏；仅本次运行内） |
| Ctrl+Shift+X | 停止当前会话并关闭其标签（与官方 Runner 一致；停止前确认（设置可关闭），会话保留） |
| Ctrl+Shift+R | 恢复当前会话（已停止时；与官方 Runner 一致） |
| Ctrl+Shift+\\ | 向右分屏（选择会话） |
| Ctrl+Shift+- | 向下分屏（选择会话） |
| Ctrl+Shift+W | 关闭当前分屏（仅分离） |
| Ctrl+Shift+[ / Ctrl+Shift+] | 上一个 / 下一个分屏焦点 |
| Ctrl+, | 设置 |
| Ctrl+Shift+F | 终端查找（查找框内再按全选；Enter / Shift+Enter 上 / 下一个匹配；Esc 关闭） |
| Ctrl+Shift+C / Ctrl+V | 终端复制（有选区）/ 粘贴（Ctrl+Shift+V 亦可）|
| Ctrl+Shift+A | 终端全选 |
| Shift+PageUp / Shift+PageDown | 终端本地滚动回溯 |
| Ctrl+点击 | 打开终端中的链接 |
| ↑ / ↓ 或 Ctrl+N / Ctrl+P | 命令面板 / 节点切换 / 会话选择器中移动选择 |
| Enter / Esc | 命令面板 / 节点切换 / 会话选择器中确认 / 关闭 |
| 拖动标签 | 重新排序标签（固定标签保持在左侧，拖动不跨界）；标签横向滚动，+ 固定在设置左侧 |
| 右键标签 | 固定/取消固定、分屏、关闭等 |
| 中键点击标签 | 关闭该标签（仅分离） |

`Ctrl+W` / `Ctrl+F` pass through to the VT (VT-first).

## Attribution

Frameless chrome uses `app/FramelessWin.h` (supplied by the project
owner; Win7-11 snap/shadow, frameless dialogs). It reads glyph
colors from `app/Theme.h`.

Icons in `app/icons/` (app icon + Lucide-style SVGs) are taken from
upstream [yicheng47/runner](https://github.com/yicheng47/runner)
assets (MIT, Copyright (c) 2026 Yicheng Wang; see NOTICE).

Terminal emulation is [libghostty-vt](https://ghostty.org) 1.0.2
(MIT; headers vendored under `vendor/libghostty-vt/` with its
LICENSE, static library built in CI from the official release
tarball).

## UI (minimal layout, confirmed 2026-12-20)

- Titlebar: logo / chat tabs (horizontal scroll; status dot +
  chat name + node name + ×, active tab terminal background with
  accent top line, drag to reorder) / + fixed immediately left
  of Settings / Settings / Windows caption buttons. Empty
  titlebar strip drags the window, double-click maximizes.
- + picker: right-aligned popover under +, search box, nodes
  grouped local → online paired → online unpaired → offline
  （直连/中继/离线 labels), sessions status-sorted
  (needsYou/unread, working/starting, idle, error, stopped
  last), already-open marked 已打开； node-row + opens the
  new-session menu (pi / Codex / Claude Code + custom agent presets,
  PowerShell / cmd + custom terminals) flying out to the left.
- Empty state: centered "+ 打开会话" with shortcut hints.
  Split, command palette, host switcher and notifications are
  shortcut-only (no visible UI). No statusbar, no enrollment
  gate: the window opens directly; enrollment is an explicit
  Settings action, never automatic.
- Custom agents/terminals are defined in Settings （无边框，
  Runner-style nav): agents carry name/runtime/command/args/working
  dir/model (command/args go through a host role, since StartChat
  cannot carry them); terminals carry name/path-or-script/args.
  Protocol limit: StartShell cannot select a shell, so cmd/custom
  terminals start the host default shell and run the command in it.
