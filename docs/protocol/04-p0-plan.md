# 04 · P0 自有 daemon 计划（同 exe `--daemon` + 本机 PTY）

> 范围：`runner-qt.exe --daemon` 作为自有本机 daemon，经 ConPTY 直接跑
> pi / cmd / 自定义终端预设（例：`cmd /k init.bat`）；GUI 换本机后端、UI 不变。
> 本文是评估与实施计划，不含代码改动。路径均相对仓库根。

## 0. 结论先行

1. **后端边界已经存在，就是 Rust core 的 C ABI**：`rq_init / rq_command /
   rq_input` + JSON 事件回调（`include/runner_qt_core.h`、`core/src/lib.rs`）。
   Qt 侧只认 JSON 命令/事件（`app/main_window.h` 的 `sendCommand/sendInput`、
   `app/main.cpp` 的 `MainWindow::onEvent`）。P0 不需要动 UI 结构，只需在
   core 内把 `host == "local"` 的命令/输入改路由到自有 daemon 客户端，
   事件仍以现有形状（`overview/snapshot/output/result/hostState/closed/
   error/status`）回灌。
2. **P0 只换本机节点，远程 delegate 不动**。远程节点仍经官方 runnerd 的
   `remote_*` allowlist（`core/src/local.rs` 的 `DELEGATE_ALLOWED_REMOTE_OPS`）。
   全量换后端意味着自研 hub/配对/中继，不在 P0；且本机换掉后远程仍需官方
   pipe，两条后端在 core 内并存是 P0 的必然形态（见 §3 路由）。
3. **daemon 协议复用 rq JSON 形状，不复用官方 runnerd wire**。官方 wire 的
   服务端要实现 overview 五件套 + mission fan-out + ghostty 快照等一整套
   ops（`core/src/local.rs` `Session::request_overview/handle_cmd`，2187 行起），
   自有 daemon 直接发 UI 形状的 `overview/snapshot/output` 远小于此。
   帧格式复用现有 `Frame` codec（`core/src/local.rs:263`，u32 长度 + kind 字节）。
4. **ConPTY 无现成 crate 可用**（见 §6）：`Cargo.lock` 里只有
   serde/serde_json/base64/windows-sys 等 22 个包，`vendor/` 只有
   libghostty-vt 头文件。P0 用已有依赖 `windows-sys 0.52`（只加 feature，
   不加 crate）或与 `win_pipe` 同风格的 raw FFI，二选一，推荐前者。
5. **最大的三个风险**：pi 在 Windows 上多半是 `.cmd` shim、CreateProcess
   不能直接跑批处理；快照只能先做原始 VT ring buffer 回放，alt-screen
   TUI（pi）截断后回放会花屏，靠 attach 时 resize 触发重绘兜底；
   agent 状态（working/needsYou/unread）自有 daemon 无观测来源，P0 只能
   降级，通知随之降级。详见 §7。

## 1. 现状架构

### 1.1 进程与构建

- 单 exe：`CMakeLists.txt` 把 `app/*.cpp` + Rust core 静态库
  （`target/release/runner_qt_core.lib`）+ libghostty-vt 静态库链成
  `runner-qt`，Windows 上 `WIN32_EXECUTABLE ON`（GUI 子系统，无控制台）。
- Rust workspace 只有一个成员 `core`（根 `Cargo.toml`），
  `core/Cargo.toml`：`crate-type = ["staticlib", "rlib"]`，依赖仅
  serde/serde_json/base64，Windows 目标加 `windows-sys 0.52`
  （features 仅 `Win32_Foundation`、`Win32_System_Console`）和 build-dep `cc`
  （给 runner-term 编 snapshot.c，`core/build.rs`）。
- `core/src/bin/runner-term/` 是独立控制台客户端，复用
  `core/src/local/term.rs` 的 `Client`（`core/src/lib.rs` 里
  `pub use local::term`）。它直连官方 runnerd，P0 不碰，但 core 改动
  不能破坏它的编译与 `--help` smoke（`.github/workflows/windows.yml`）。
- 入口 `app/main.cpp` 的 `main()`：第一件事构造 `QApplication`，随后
  single-instance（`app/single_instance.h`，命名 mutex + QLocalServer 唤醒）、
  建 `MainWindow`、`window.ensureRunnerdAtStartup()`（官方 runnerd 管理）、
  `rq_init(eventCallback, &window)`、`app.exec()`。
  **`--daemon` 分支必须插在 `QApplication` 之前**，否则 daemon 会先被
  single-instance 唤醒逻辑吞掉（第二个进程唤醒 GUI 后退出），且会白白
  初始化 Qt GUI/插件。

### 1.2 core（Rust）

| 文件 | 职责 |
|---|---|
| `core/src/lib.rs`（425 行） | C ABI 三件套；`Core` 单例（回调、pre-init 事件队列、local 线程通道）；输入合并器 `InputCoalescer`；delegate 远程消息构造 `remote_message`；命令分发：`setLocalEnabled` 与 legacy companion 命令在此拦截，其余全部 `send_local` |
| `core/src/local.rs`（3451 行） | 全部后端：官方 runnerd pipe 客户端（`win_pipe` overlapped raw FFI，691 行起；endpoint `\\.\pipe\com.wycstudios.runnerd`，859 行）、帧 codec、delegate 目录/概览/attach、本地 overview 合成 `synthesize_overview`（533 行）、attach/snapshot/output/resized/closed 事件合成、`Session::handle_cmd`（2187 行）按 host 分发 local/delegate |
| `core/src/local/term.rs`（470 行） | runner-term 专用的一次性 pipe 客户端 |
| `core/src/state.rs`（293 行） | 持久化仅 `local_enabled` 一个字段（`%APPDATA%\RunnerQt\state.json`，原子写、损坏保留原文件） |

关键点：`local.rs` 的 `Session` 同时承载「本机官方 daemon 会话」和
「delegate 远程」两种角色，靠 `host == LOCAL_HOST ("local")` 在
`handle_cmd/handle_delegate_cmd`（2187/2112 行）分叉。P0 的路由切分点
就在这里之上（lib.rs）或这里之内（见 §3）。

### 1.3 app（Qt Widgets）

- `app/main_window.h`（1862 行）：`MainWindow` 声明 + 共享逻辑；
  `sendCommand`（JSON → `rq_command`）、`sendInput`（raw → `rq_input`）；
  自定义预设定义 `CustomAgent{name,runtime,workingDir,model}` /
  `CustomTerminal{name,command,args}` 及 QSettings 读写（`custom/agents`、
  `custom/terminals`）。
- `app/main.cpp`（4436 行）：`onEvent` 事件总分发、`onNodes/onOverview`
  （overview 形状解析：projects/sessions/tabs/missions/archived）、
  `createAgent/createCustomAgent/createTerminal`、attach/detach、通知、更新。
- `app/picker.cpp` / `app/palette.cpp`：新建会话面板。行 payload 只有
  类型 + 名字：agent 行 payload=runtime（如 `pi`），终端行 payload=`""`
  （主机默认 shell）/`"cmd"`/自定义终端名；cwd 在第二步选
  （`enterPickerCwdStep/confirmPickerCwd`）。**预设的完整定义不在
  payload 里**，靠名字回查 `loadCustomTerminals()`。
- `app/agent_discovery.h`：本机 agent 探测（PATH+PATHEXT+常见安装目录），
  catalog 含 pi 等 10 个 runtime，`Detected{spec,path,enabled}`——
  **pi 的已解析绝对路径 GUI 手里已经有**，P0 应直接用它（见 §4.3）。
- `app/settings.cpp`：终端类型表（内置行「主机默认 shell」「cmd」+
  自定义行）、账户页（本机开关、runnerd 进程管理、委托节点表）。
- `app/runnerd.cpp` + `app/runnerd_logic.h`：官方 runnerd 的
  probe/spawn/copy/download/restart。spawn 姿势可复用：
  `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`
  （失败退一档），且已有 Temp 目录运行的特殊处理（exe 在 7z Temp 解压
  目录时 daemon 副本放 app-data bin）。
- `app/terminal.h/.cpp`：终端控件，libghostty-vt 渲染；
  `feed(QByteArray)` 吃 VT 字节，`restoreGhosttySnapshot` 吃官方
  ghostty 二进制快照。snapshot 事件 `format:"vt"` 走
  resetTerminal+feed 路径（`app/main.cpp` snapshot 分支），
  **自有 daemon 发 vt 格式快照即可，控件零改动**。

### 1.4 现有预设的实际执行方式（P0 要消灭的 hack）

官方 StartShell 不能选 shell（`app/settings.cpp` 终端类型说明、
`app/main.cpp` `createTerminal` 注释）。现状：

- `cmd` / 自定义终端：先 `createShell` 开默认 shell（通常 PowerShell），
  把命令字符串存 `pendingShellCommand_`，等 snapshot 到达后延时 300ms
  把 `command + args + "\r"` 当键盘输入打进去（`maybeSendPendingShellCommand`）。
  后果：命令回显在 pwsh 里、退出 cmd 回到 pwsh、cwd/引号靠 shell 解析、
  300ms 竞态。
- pi 等 agent：`createChat{runtime}` 交官方 runnerd 按 runtime 启动，
  model/effort 一并传过去（`core/src/local.rs` `handle_cmd` createChat）。
- 自定义 agent：只有 name+runtime+cwd+model，无 command/args
  （boss 裁定：不绕 CreateRole，`app/main_window.h` 236 行注释）。

P0 的价值正在于：daemon 直接以预设程序为 PTY 子进程，`cmd /k init.bat`
就是字面意义的进程，不再借道 pwsh 打字。

## 2. 后端边界在哪

三层边界，P0 只动最下面一层：

```
Qt UI (picker/palette/tabs/terminal/settings)
  │  JSON 命令 {cmd,host,...} / JSON 事件 {event,host,...} / rq_input raw
  ▼
core C ABI (include/runner_qt_core.h, core/src/lib.rs)   ← 边界 A（不动）
  │  LocalCmd::Cmd(Value) / LocalCmd::Input(host,session,bytes)
  ▼
core 后端线程 (core/src/local.rs Session)                ← 边界 B（P0 切分点）
  │  官方 wire 帧 / remote_* allowlist
  ▼
官方 runnerd pipe
```

- 边界 A 已是干净的命令/事件面：命令集见 `include/runner_qt_core.h`
  注释（createChat/createShell/openSession/closeSession/resize/
  takeControl/deleteChat/resumeSession/forkSession/restartSession/
  stopSession/markViewed/setLocalEnabled/setLocalPalette/…），
  事件集见 `MainWindow::onEvent`。UI 对「本机」的耦合只剩文案与语义：
  「本地 Runner 未运行，请打开官方 Runner」类 toast
  （`ensureConnected`、picker 空行）、账户页 runnerd 管理区、
  `orderedHosts()` 本地合成 `local` 节点行、controller 横幅/接管尺寸、
  archived/mission/fork 等官方语义。P0 逐项映射见 §4.5。
- 边界 B 内部 `handle_cmd` 已按 host 分叉，但 local 与 delegate 共用
  同一条官方 pipe、同一个 `Session` 状态机（overview gate、attach 表、
  pending 请求表）。P0 不拆 `Session`，而是在 lib.rs 层新增一条
  own-daemon 客户端线程，`host=="local"` 且后端=own 时命令/输入走新
  线程；官方线程只剩 delegate 角色（需一个 `serve_local: bool` 开关
  关掉它的本地 overview/hostState/attach，避免两个 `local` 事件源打架）。

## 3. P0 最小切片

### 3.1 做什么（in）

1. **同 exe daemon 模式**：`runner-qt.exe --daemon` 在 `QApplication`
   之前分流，进 Rust `rq_daemon_main()`，无窗口、无 Qt 初始化；
   命名管道服务端 + 会话表 + ConPTY 子进程。附 `--daemon-stop`
   （连 pipe 发 shutdown 后退出）供设置页与测试清理。
2. **本机 PTY 会话**：新建三类预设——
   - pi（agent 行，runtime=pi；其余已探测 agent 同路径顺带可用，
     但验收只要求 pi）；
   - cmd（内置终端行，`cmd.exe`）；
   - 自定义终端预设（`command + args`，例 `cmd` + `/k init.bat`），
     直接作为 PTY 子进程启动，不再打字注入。
   主机默认 shell 行映射到 pwsh→powershell→cmd 依次探测（小增量，
   避免该行在 own 后端下变死行；是否接受此映射需 boss 确认，见 §8）。
3. **会话基本面**：create/open(attach)/input/resize/close(detach)/
   stop（杀进程树）/delete（移除行）/resume（同预设同 cwd 重启新进程）；
   overview 事件（sessions+tabs 合成，projects/missions/archived 为空）；
   snapshot（vt ring buffer 回放）+ output 增量；closed 事件；
   GUI 关闭后 daemon 与会话存活，GUI 重开 reattach 恢复画面。
4. **后端开关**：默认仍官方；`RUNNER_QT_OWN_DAEMON=1` 环境变量或
   设置页开关切到 own（持久化进 `core/src/state.rs` 新字段
   `local_backend`）。切换只影响本机节点；远程 delegate 照常。
5. **daemon 生命周期**：GUI 侧 core 客户端 connect-or-spawn
   （spawn 自身 exe `--daemon`，姿势抄 `app/runnerd.cpp` 的
   `spawnDaemon`）；单 daemon（命名 mutex + pipe 首实例）；
   HELLO 版本握手，版本不一致只报错不自动杀（会话在里面）。

### 3.2 不做什么（out，明确降级或报错）

- 远程节点、hub、配对、iOS 可见性：own 会话只在本机 GUI 可见，
  官方 Runner/iOS 看不到（与官方本机会话的可见性不同，须在设置页写明）。
- mission/project/archived/fork：overview 对应字段为空；
  `forkSession` 返回 error 事件（UI 已有 error toast 路径）；
  `deleteChat` 对 chat 不再归档、直接关并移除行；
  `unarchiveSession/deleteArchivedSession` 返回 error。
- agent 状态观测：status 只产出 `starting/idle/stopped/error`，
  无 `working/needsYou`，`unread` 恒 false、`markViewed` 为 no-op ack。
  通知（完成/需要决定）随之基本失效——这是 P0 最大的体验降级，
  靠输出活动推断 working 的启发式留到 P1 评估（误报会污染通知）。
- model/effort：`createChat` 携带的 model 在 own 后端被忽略
  （pi 的模型参数拼法未查证，不猜）；自定义 agent 预设的 model
  字段在 own 后端下无效，设置页需标注或 P1 再议。
- `setLocalPalette`：no-op（无官方 daemon 可写；own 会话的配色由
  GUI 终端控件 palette 决定，本来就不依赖 daemon）。
- controller/接管尺寸：own 会话恒 `controller:{kind:"you"}`，
  `takeControl` 等价 resize，横幅永不出现（是简化，不是缺失）。
- daemon 崩溃/重启后的会话恢复、会话元数据落盘：不做。daemon 死 =
  会话全死，GUI 收到 disconnected 后按现有重连路径处理。
- Unix PTY：不做。daemon 模块 `#[cfg(windows)]`，非 Windows 返回
  不支持错误；core 在 Linux 上仍须能编译/跑单测（开发机与
  `cargo test` 的 cfg 桩）。

### 3.3 协议（GUI core ↔ own daemon）

- 传输：命名管道 `\\.\pipe\syrr.RunnerQt.daemon.<home-hash>`
  （hash 方式抄 `app/single_instance.h` 的 `defaultName()`，per-user 隔离），
  `PIPE_REJECT_REMOTE_CLIENTS` + 仅当前用户 ACL（见 §7 安全项）。
- 帧：复用 `Frame`（u32 LE 长度含 kind 字节 + kind + payload，
  `core/src/local.rs:263`）。kind 只需四种：
  `HELLO/WELCOME`（版本、daemon pid、exe 路径）、
  `CMD`（payload = 现有 rq 命令 JSON 原样，host 恒 local）、
  `INPUT`（payload = session 长度前缀 + raw 字节，抄 `session_payload`）、
  `EVENT`（payload = 现有 rq 事件 JSON 原样）。
  这样 daemon 的命令分发与事件合成直接对着 UI 已消费的形状写，
  core 客户端只是转发 + spawn/重连，`emit()` 不变。
- output 事件沿用 base64-in-JSON（现状即如此，`local.rs` OUTPUT 分支），
  daemon 侧按 ≤64KiB 或 8–16ms 合并后发，避免 pi 流式输出打爆 GUI
  事件队列（`app/main.cpp` 有 `g_pendingGuiEvents` 背压计数可观测）。

### 3.4 预设解析（关键设计）

现状 payload 只有名字，daemon 不该反查 QSettings。改法：GUI 在
`createAgent/createTerminal`（`app/main.cpp`）对 `host=="local"` 且
own 后端时，把已解析的启动规格塞进命令 JSON，其余 host 完全不变：

```json
{"cmd":"createChat","host":"local","runtime":"pi",
 "program":"C:\\...\\pi.cmd","args":"","cwd":"D:\\Code","cols":…,"rows":…}
{"cmd":"createShell","host":"local",
 "program":"cmd","args":"/k init.bat","cwd":"…","label":"<自定义名>"}
```

- pi：`program` = `agent_discovery::discover()` 已探测到的绝对路径
  （GUI 每次新建时解析，daemon 长驻导致的 PATH 过期问题随之消失；
  daemon 的 env 仍是 spawn 时的，见 §7）。
- cmd 内置行：`program="cmd"`、`args=""`；自定义终端：
  `program=t.command`、`args=t.args`（原样尾巴，不做 shell 词法解析，
  保持现有自由文本语义）；label = 预设名（作会话初始标题）。
- daemon 侧启动规格处理（纯函数、可单测）：
  1. `program` 无路径分隔符时按 PATH+PATHEXT 解析（daemon 自带一份
     小实现；`app/agent_discovery.h` 是 Qt/C++，不能复用）；
  2. 解析结果扩展名 `.bat/.cmd` → 包装为
     `cmd.exe /d /c "<program>" <args>`（CreateProcess 不能直接执行
     批处理；pi shim 大概率走这条）；
  3. 否则命令行 = `"<program>"`（按 Windows 引号规则转义）+ 空格 + `args` 原样；
  4. cwd 为空 → 用户 home；cwd 不存在 → error 事件
     （tag=startChat/startShell，UI 的 pendingCreates 才能正确消费）。
- own 后端下跳过 `pendingShellCommand_` 打字注入（仅 local+own；
  官方/远程路径保持原样）。

### 3.5 命令映射表（host=local, own 后端）

| rq 命令 | daemon 行为 |
|---|---|
| createChat / createShell | 按 §3.4 spawn PTY；回 `result{tag:startChat/startShell,result:{session}}` + overview |
| openSession | attach：回 snapshot(vt, controller=you) 后续 output；同会话旧 attach 被替换 |
| closeSession | detach（会话继续跑） |
| resize / takeControl | `ResizePseudoConsole`（clamp 同现状 20–512 / 8–256）+ 回 resized |
| input / rq_input | 写 ConPTY 输入管道（每会话写队列保序） |
| stopSession | 关 job object 杀进程树；回 closed + overview(stopped) |
| deleteChat | 活着先杀，再移除会话行；回 overview（不归档） |
| resumeSession / restartSession | 同 program/args/cwd 重启（新进程，旧输出清 ring）；回 result{tag:resume/restart} |
| forkSession / unarchive / deleteArchived | error 事件（明确文案） |
| markViewed / setLocalPalette | no-op |
| refreshNodes | own 客户端回 hostState(connected/disconnected)；nodes 仍由 delegate 线程发（官方不在时不发，`orderedHosts()` 本地合成 local 行、picker 不依赖 nodes 事件） |

会话标题：初始 = label/runtime；OSC 0/2 标题扫描更新留 P1
（终端控件目前不回報标题，overview title 是唯一来源，P0 静态标题可接受，
但 pi 会话标题不再跟随 agent，须知会 boss）。

### 3.6 快照与输出

- 每会话 ring buffer 存原始 PTY 输出，上限建议 4MiB（可调；
  现有内存守卫背景见 `local.rs` MAX_SNAPSHOT_BYTES 注释的 60G 事故，
  上限必须有且截断要对齐到行/转义序列边界附近，至少不能截在
  UTF-8 多字节中间喂给控件——控件 feed 对非法字节的容忍度需实测）。
- attach 时：先按 pane 尺寸 resize PTY（触发 TUI 重绘），再发
  snapshot（ring 内容，format=vt，unfinishedLen=0），之后增量 output。
  alt-screen 截断花屏靠 resize 重绘覆盖；cmd 这类主屏靠 ring 回放。
- P1 方向（不在 P0）：daemon 内嵌 libghostty-vt 做真快照
  （vendor 头文件已在 `vendor/libghostty-vt/include`，runner-term 的
  `snapshot.c` 是恢复侧先例）。但 core 静态库引用 ghostty 符号会
  牵动 `cargo test` 链接与 CMake 链接顺序，P0 不碰。

## 4. 文件增改清单

### 新增

| 文件 | 内容 | 量级 |
|---|---|---|
| `core/src/daemon/mod.rs` | pipe 服务端、会话表、命令分发、overview/snapshot/output 事件合成、ring buffer | ~700 行 |
| `core/src/daemon/pty_win.rs` | ConPTY spawn/resize/close、job object、reader/writer 线程、启动规格解析（§3.4 纯函数） | ~450 行 |
| `core/src/daemon/pipe_win.rs` | CreateNamedPipeW overlapped 服务端（现有 `win_pipe` 只有客户端 CreateFileW 一侧）+ ACL | ~200 行 |
| `core/src/own_client.rs` | GUI 侧客户端线程：connect-or-spawn、CMD/INPUT 转发、EVENT 转 emit、断线重连、hostState | ~350 行 |
| `app/preset_logic.h` + `tests/preset_logic_test.cpp` | GUI 侧启动规格拼装纯逻辑（program/args/label 选择）及单测；CMakeLists 加一个 test target | ~150 行 |

### 修改

| 文件 | 改动 |
|---|---|
| `app/main.cpp` | `main()` 头部 `--daemon/--daemon-stop` 分流（QApplication 之前）；createAgent/createTerminal 对 local+own 塞 program/args/label 并跳过 pendingShellCommand；ensureConnected/picker 空行文案按后端区分；own 时不自动拉起官方 runnerd（delegate 需要时再说，见 §7） |
| `app/main_window.h` | 后端状态成员（own/official）；其余不动 |
| `app/settings.cpp` | 账户页加后端开关 + own daemon 状态/停止/重启；终端类型说明文案按后端改（own 时 cmd/自定义是原生进程）；model 字段 own 下无效标注 |
| `app/picker.cpp` / `app/palette.cpp` | 预期零改动（payload 已够，解析在 main.cpp）；仅空行文案若在 picker 内则同步 |
| `core/src/lib.rs` | 路由：host=local 且 own → own_client 线程；`setLocalBackend` 命令；导出 `rq_daemon_main`；input 路由 |
| `core/src/local.rs` | `serve_local` 开关：own 时官方线程只做 delegate（不发 local hostState/overview、不接 local attach）；`Frame/session_payload` 提为 pub(crate) 复用 |
| `core/src/state.rs` | `local_backend: "official"\|"own"` 字段（默认 official，旧文件兼容） |
| `core/Cargo.toml` | windows-sys 加 features（如 `Win32_System_Threading`、`Win32_System_Pipes`、`Win32_Security`——确切 feature 名实施时以 0.52 文档/编译探针为准，未查证） |
| `include/runner_qt_core.h` | `rq_daemon_main` 声明 + 命令集注释补充 |
| `CMakeLists.txt` | 仅新增 preset-logic-test target；exe 源文件不变（daemon 在 core 静态库里） |
| `.github/workflows/windows.yml` | daemon smoke：起 `--daemon`、`--daemon-stop` 退出码；或以 Rust 集成测试替代（见 §8） |
| `README.md` | 后端开关与降级说明（可随 P0 末尾补） |

不动：`app/terminal.*`、`app/tabs.cpp`、`app/runnerd.cpp`（官方管理原样）、
`core/src/local/term.rs` 与 runner-term。

## 5. 实施顺序（每步可独立验证）

1. **daemon 骨架 + cmd PTY**：`--daemon` 分流、pipe 服务端、HELLO、
   createShell(cmd)/attach/input/resize/output/closed；
   用 Rust 集成测试（进程内起 daemon 线程 + 客户端）验证 echo。
   此步 GUI 还不接。
2. **GUI 路由 + 开关**：own_client 线程、lib.rs 路由、state 字段、
   env 开关；GUI 以 own 后端开 cmd 会话、关 GUI 重开 reattach。
3. **预设全量**：pi（shim 包装）、自定义终端 `cmd /k init.bat`、
   cwd、label、跳过打字注入；preset_logic 单测。
4. **生命周期与设置页**：stop/delete/resume、job 杀树、
   设置页开关与 daemon 状态/停止、文案。
5. **降级面收口**：fork/archive 等 error 路径、官方后端回归、
   delegate 共存（官方在/不在两种情况）、CI smoke。

## 6. ConPTY 选项（已核查 Cargo.lock / vendor）

核查结果：`Cargo.lock` 共 22 个包——base64、cc、find-msvc-tools、itoa、
memchr、proc-macro2、quote、runner-qt-core、serde、serde_core、
serde_derive、serde_json、shlex、syn、unicode-ident、windows-sys 0.52.0、
windows-targets 及其 8 个平台包、zmij。**没有 portable-pty / conpty /
wezterm 系任何 PTY crate**。`vendor/` 只有 `libghostty-vt`（头文件 +
LICENSE + vendor.json），无 ConPTY 伴随文件；官方 daemon 的
`conpty.dll/OpenConsole.exe` 伴随拷贝逻辑在 `app/runnerd_logic.h`
的 `companionNames()`，那是给官方 runnerd 的，own daemon P0 用
系统 inbox ConPTY（Win10 1809+），不带伴随文件。

| 选项 | 评价 |
|---|---|
| **windows-sys 0.52 加 feature（推荐）** | 已在 lock 内，加 feature 不新增 crate、`Cargo.lock` 预期不变（实施时验证）；`Win32_System_Console` 已启用，runner-term 的 `console.rs` 已在用它。CreatePseudoConsole/ResizePseudoConsole/ClosePseudoConsole 与 PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE 的确切 feature 归属未查证，实施第一步用编译探针确认；CreateProcessW/属性列表/job object 预计还需 Threading 等 feature |
| raw FFI extern "system" | 零依赖、与 `core/src/local.rs` 的 `win_pipe` 及 `app/runnerd.cpp` 的 Pipe 同风格；但 STARTUPINFOEX/属性列表/job 结构体布局手写易错。windows-sys feature 若缺失或别扭时的退路 |
| 新增 portable-pty 等 crate | 不在 lock/vendor，引入一串新依赖（且含 Unix 实现），与 exe 瘦身（根 Cargo.toml fat LTO 注释）和离线可复现构建相悖；P0 不引入。boss 若放行新依赖再另行评估，未查证其当前版本/维护状态 |
| 伴随 conpty.dll/OpenConsole.exe（sideload） | 官方 runnerd 的做法，渲染/兼容性可能优于 inbox；但要解决来源、版本、拷贝与更新，P0 不做。inbox conhost 与 pi TUI 的兼容性列入真机验证（§8） |

## 7. 风险

1. **pi shim**：pi 在 boss 机器上的实际形态（.exe / .cmd / .ps1）
   未查证。若是 `.ps1`，cmd 包装跑不了，需 powershell 包装；
   若是 `.cmd`，`/d /c` 包装后 Ctrl+C 语义、退出码、标题都经 cmd
   中转。实施前先在 boss 机器确认 `where pi` 与文件类型（真机项）。
2. **快照花屏**：ring 截断落在 alt-screen 中段时回放必然错位，
   resize 重绘对 pi 是否足够（它是否全量重绘）未查证；cmd 长输出
   截断后 scrollback 不完整是预期降级。真快照（ghostty 服务端）
   是 P1 的主要候选。
3. **状态/通知降级**：working/needsYou/unread 缺失直接影响 tab 颜色、
   任务栏闪动、toast（`app/main.cpp` 通知链依赖 overview/status）。
   own 会话「跑完了」GUI 不知道。P0 接受并明示，或 P1 做输出静默
   启发式——后者误报风险高，不进 P0。
4. **pipe 安全**：daemon 命令含任意 program/args，等价任意代码执行。
   pipe 必须仅当前用户 ACL + 拒绝远程客户端 + 首实例防抢占；
   HELLO 校验版本与 exe 路径。残余风险：同用户下的其他进程本就能
   以 boss 身份执行，ACL 只防跨用户/沙箱进程，P0 接受此边界并写明。
5. **exe 被 daemon 锁住**：daemon 是同一 exe 长驻进程，GUI 更新替换
   exe 文件会失败或新 GUI 连旧 daemon（版本握手拦截、提示手动停
   daemon 后果是会话全灭）。Temp 解压运行同理（官方 runnerd 已有
   此坑的处置，own daemon 无副本可放）。更新流程 `applyUpdate` 的
   `--rq-restarted` 与 daemon 共存需真机验证。
6. **长驻 daemon 的环境过期**：env/PATH/cwd 基准是 daemon spawn 时刻；
   GUI 传绝对 program 路径只解决一半，pi 子进程读到的 env 仍是旧的。
   P0 接受；设置页提供「重启 daemon」作为逃生口（杀会话需确认）。
7. **进程树残留**：pi 会派生子进程；job object kill-on-close 能兜底
   大部分，但 breakaway 子进程逃逸。stop/delete/daemon 退出三条
   路径都要走 job 关闭，并真机核对任务管理器无残留。
8. **输出洪流背压**：pi 流式输出经 base64 JSON 事件进 GUI，
   合并策略不当会重演事件队列堆积（已有 g_pendingGuiEvents 计数）。
   daemon 侧合并 + ring 上限 + attach 外不发 output 三件套缺一不可。
9. **delegate 共存噪声**：own 本机 + 官方不在时，delegate 的
   refreshNodes 会报「本地 Runner 未运行」类错误（`local.rs`
   local_thread 断线分支）。需抑制：own 模式下远程目录失败只在
   账户页呈现、不 toast 本机用户。官方在时则两边 overview 的
   self 节点去重逻辑（`orderedHosts/hostIsLocalDuplicate`）要复核：
   own 的 local 会话 id 与官方 self 会话 id 不重叠，去重靠 selfId
   的路径仍成立，但须回归测试。
10. **编码**：cmd/init.bat 的代码页（GBK bat 文件、chcp）与 ConPTY
    UTF-8 输出之间的转换由 conhost 负责，boss 的 init.bat 实际
    内容/编码未查证，真机验证项。
11. **GUI 子系统 exe 做 daemon**：无控制台，stdout/stderr 无处去；
    日志写 `%APPDATA%\syrr\RunnerQt\daemon.log`（ capped，抄
    `local.rs` 的 `diag()`）；崩溃无 minidump（create_log 的
    handler 在 GUI 路径），daemon 崩溃只能靠日志与 GUI 断线感知。
    静态 Qt 的全局构造在 daemon 进程里仍会跑（链接决定），
    常驻内存含未触碰的 Qt 页，量级未查证，真机看工作集。

## 8. 测试计划

### 单元（cargo test --release，CI 已有此步）

- 启动规格解析：PATH+PATHEXT 解析、.bat/.cmd 包装、引号转义、
  `cmd` + `/k init.bat` 拼装、cwd 缺失报错（纯函数，Linux 可跑）。
- ring buffer：上限截断、UTF-8 边界、attach 快照内容。
- overview 合成形状：与 `synthesize_overview` 输出同构
  （sessions/tabs 字段齐全，missions/archived 空数组），
  保证 `onOverview` 零改动可吃。
- 帧 codec 复用既有测试；命令映射表逐项（fork 等 error 路径）。
- `tests/preset_logic_test.cpp`：GUI 侧 program/args/label 选择。

### Windows 集成（CI windows-2022 新增）

- 进程内起 daemon（线程）+ own_client：createShell 跑
  `cmd /c echo` 类短命令，断言 output 含预期、closed 到达；
  `cmd /k` + 临时 init.bat fixture，断言 bat 输出与 cwd 生效；
  假 pi fixture（.cmd shim echo + 读一行输入）验证 shim 包装与 input。
- resize 后 output 不中断；stop 后进程树无残留（查 pid 存活）；
  daemon-stop 后 pipe 消失、二次 `--daemon` 单实例行为。
- 既有全量回归：`cargo test --release`、Qt 逻辑测试、
  offscreen exe smoke + single-instance smoke（workflow 现有步骤）
  在 official 默认后端下全绿；own 后端至少跑 exe smoke 不崩。

### 真机验证（boss 的 Win10，CI 不能替代）

1. `where pi` 形态确认；own 后端新建 pi：交互、IME、粘贴、
   Ctrl+C、resize 重绘、流式输出不卡。
2. 自定义终端 `cmd /k init.bat`：bat 执行、留在 cmd、cwd 正确、
   中文输出不乱码。
3. GUI 关闭重开：会话存活、reattach 画面可用（pi alt-screen 重点）；
   切 tab（lazy detach/attach）画面恢复。
4. stop/delete/resume；任务管理器无 pi/cmd 残留进程。
5. 切回 official 后端：本机官方会话与远程 delegate 全部如旧；
   own 模式下官方 runnerd 不在时无错误 toast 骚扰。
6. 更新/替换 exe 时 daemon 锁文件与版本握手提示的表现；
   daemon 工作集内存量级。

## 9. 待 boss 裁定

1. 主机默认 shell 行在 own 后端映射 pwsh→powershell→cmd 是否接受，
   还是该行在 own 下隐藏/禁用。
2. status 降级（无 working/needsYou/通知）P0 是否可接受，
   还是 P0 就要输出静默启发式。
3. 后端开关放设置页账户区是否合适；默认 official、手动切 own
   的推进方式是否同意。
4. pi 的 model/effort 在 own 后端 P0 忽略是否可接受
   （或提供 pi 的模型参数拼法）。
