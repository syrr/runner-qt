# 03 · Session / PTY / Status 模型（上游 Runner）

> 范围：上游 Runner 中一个 session 从 PTY spawn、输出转发、attach 快照、
> viewport 控制，到 OSC 7501 program-status 与 pi 状态桥的完整模型。
> 本文只描述上游行为，不规定 runner-qt 的实现；对 qt 的含义集中在 §9。
>
> **来源与可信度**：基于本地检出 `~/workspace/runner-analysis`
> （commit `80920b65ddf83f84938bdf5897883f6ff4e200d7`，2026-12-14，
> workspace version `0.21.4`）的源码阅读。引用格式为
> `crates/.../file.rs`（相对该检出根目录），并尽量给出符号名而非行号，
> 以便上游重构后仍可定位。标注 **【未查证】** 的内容在该检出中找不到
> 依据（例如 issue #1556 的原文、pi 本体发射 OSC 7501 的实现），
> 不应当作已确认的上游契约。未做真机/运行验证；凡涉及 Windows ConPTY
> 实际行为、pi/pi-subagents 实际发射内容者，均属源码推断。

## 0. 总览：三层状态，不要混为一谈

一个 session 同时有三套正交的状态，分别由不同层拥有：

| 层 | 类型 | 取值 | 拥有者 | 持久化 |
|---|---|---|---|---|
| DB 行状态 | `SessionStatus` | `running` / `stopped` / `crashed` | `SessionManager` forwarder 对账 | `sessions.status` |
| 生命周期 + 观测 | `AgentStatus { lifecycle, observation, … }` | `Lifecycle`: `starting`/`resuming`/`running`/`stopped`/`error`；`Activity`: `working`/`idle`/`ready`/`unavailable` | daemon 内 `SessionModel` reducer | 否（`unread_since` 除外，见 §8） |
| 忙闲投影 | `SessionActivityState` | `busy` / `idle` | 同上 reducer 的投影 | mission 事件日志中的 `session_status` 行 |

来源：`crates/runner-core/src/protocol/model.rs`（`SessionStatus`）、
`crates/runner-core/src/protocol/status.rs`（`Lifecycle`/`Activity`/
`AgentStatus`/`AgentObservation`）、
`crates/runner-core/src/protocol/session.rs`（`SessionActivityState`）、
`crates/runner-daemon/src/session/state/mod.rs`（`SessionModel` reducer）。

数据流（单 session）：

```text
agent 进程 ──PTY──▶ PtyRuntime reader 线程 ──RuntimeOutput──▶ forwarder 线程
                                                              │
              ┌───────────────────────────────────────────────┤
              ▼                                               ▼
   TerminalModel (libghostty-vt, daemon 内)        SessionModel reducer
   · 解析 VT / OSC 7501 / OSC 133                   · 生命周期/活动/未读
   · 产出 snapshot + ProgramStatus Update           · 消费 hook 事件、7501、忙闲
              │                                               │
              ▼                                               ▼
   attach: snapshot(seq) + TerminalFrame 流        AgentStatus 发布给客户端
```

关键点：**终端模型在 daemon（runnerd）内**，不是只在桌面 app 内。
`TerminalModel` 是单 owner actor（FIFO 命令通道），attach 时由它编码
快照；客户端持有的是 `TerminalMirror`。PTY 原始字节同时喂给模型并
以带序号的 frame 转发给订阅者。来源：
`crates/runner-terminal/src/terminal/model.rs`、
`crates/runner-daemon/src/session/manager/output.rs`
（`ingest_output_for_launch`）、
`crates/runner-daemon/src/session/manager/terminal.rs`。

---

## 1. PTY / ConPTY spawn

### 1.1 运行时抽象

`SessionRuntime` trait 是 manager 与「谁拥有终端进程」之间的接缝，
当前唯一实现是进程内的 `PtyRuntime`（基于 `portable-pty` 0.9，
`crates/runner-daemon/Cargo.toml`）。`SpawnSpec` 携带
command/args/cwd/env/env_remove、mission 标志、shim/bundled bin 目录、
login-shell PATH、初始尺寸与 cell 尺寸；runtime 不读 DB。
返回 `RuntimeSession { runtime: "native-pty", session_id }` 与
`OutputStream`（`RuntimeOutput` 的 mpsc 接收端）。
来源：`crates/runner-daemon/src/session/runtime.rs`、
`crates/runner-daemon/src/session/pty_runtime.rs`（文件头注释）。

`RuntimeOutput` 变体：`Stream(Vec<u8>)`（原始 PTY 字节）、
`AgentEvent`（hook/状态桥事件）、`ConversationStart(String)`
（原生会话 key）、`TerminalEvent`（忙闲/就绪启发）、
`StatusBridgeFailed`、`StatusTransition`（合成忙闲）。

### 1.2 spawn 步骤（`PtyRuntime::spawn_with_base_command`）

1. **PATH 合成**：`launch::compose_path` 按 shim_dir / bundled_bin_dir /
   shell_path / HOME / 继承 PATH 的优先级合成；`spec.env` 中保留名
   （如 `PATH`）被忽略，非法 env 名直接报错，`env_remove` 在 Windows
   上按大小写不敏感匹配删除。
2. **初始尺寸必须已解析**：`spec.initial_size` 为 `None` 直接 panic
   （`expect("SessionManager must resolve the initial PTY size")`）；
   manager 侧缺省 `DEFAULT_PTY_SIZE = (80, 24)`
   （`crates/runner-daemon/src/session/manager/mod.rs`，direct/mission/
   fork 三条路径一致）。cell 像素尺寸经 `pty_pixel_size` 换算
   （cols×cell_w、rows×cell_h，钳制 `u16::MAX`；cell 未知则像素为 0）。
3. **打开 PTY**：`native_pty_system().openpty(PtySize { rows, cols,
   pixel_width, pixel_height })`。Unix 上即 POSIX PTY；Windows 上即
   ConPTY（见 §1.3）。
4. **环境注入**：在 portable-pty 基础环境（本进程变量 + Windows 注册表
   系统/用户变量）之上叠加 `spec.env`，再写 `PATH`、Unix 下的 `PWD`
   （保留 symlink cwd）、以及 `COLUMNS`/`LINES`（让 Node 系 TUI 在
   SIGWINCH 到达前就拿到初始网格）。
5. **Windows 批处理适配**：`launch::adapt_windows_batch_command`
   处理 `.bat`/`.cmd` 命令的启动方式。
6. **状态桥先于子进程注册**：若 runtime 有 `status_hooks()` 且 env 中
   有 hook generation，则先注册 receiver 并 `start_receiver`；
   hook 被禁用时 watcher 被包成 `IdentityWatcher`（只保留身份/key
   捕获，不产生状态）。spawn 后把子进程 pid 通知 watcher
   （`watcher.spawned(pid)`）。
7. **spawn 子进程**：`pair.slave.spawn_command(cmd)` 后立即 drop slave
   句柄，否则 master 永远观察不到 EOF。
8. **进程树收养**：`ProcessTree::adopt(pid)` 并 `attach_pty(master)`；
   收养失败则杀掉刚 spawn 的子进程并报错（Unix `child.kill()`，
   Windows `kill_process(pid)`），不留半成品。
9. **reader + idle monitor 线程**：见 §1.4。handle 以 session_id 为键
   存入 `HashMap`；`SessionEntry` 的引用计数决定何时从 map 移除
   （reader 线程与 `OutputStream` 都 drop 后才移除，以便 manager 在
   退出后仍能读 exit code；同 id respawn 替换条目时旧条目不删新条目）。

每 session 的 handle 持有：master、writer、（Unix）killer、child 槽、
`exit_code` 原子量（`i32::MIN` 为未设置哨兵）、`alive` 原子量、
`last_resize` 时刻、`IdleDetector`、pid、process tree、命令摘要。

### 1.3 ConPTY（Windows）

- **侧载优先**：打包脚本 `script/windows/conpty.ps1` 从 Microsoft
  Terminal 发布包下载 ConPTY NuGet（版本 `1.24.260303001`，校验
  SHA-256 与 Microsoft Authenticode 签名），把 `conpty.dll` 与
  `OpenConsole.exe` 放到可执行文件旁；`script/bundle-windows.ps1`
  在打包时调用它。运行时 spawn 时只打一行日志说明用的是侧载
  ConPTY 还是系统 inbox conhost（以 exe 旁是否存在 `conpty.dll`
  判断，`pty_runtime.rs` 中 `LOG_CONPTY`）——即选择由
  portable-pty/系统加载规则决定，Runner 本身不显式加载。
  【未查证】portable-pty 内部如何定位侧载 DLL，不在本仓库内。
- **输出管道保留**：ConPTY 在 master 关闭前保留输出管道，reader
  必须持续 drain；idle monitor 退出时（Windows）主动 drop master
  以解除保留（`idle_monitor_thread` 尾部）。reader 在 Windows 上
  即使 channel 发送失败也不 break（`emit_read_chunk` 的
  `!cfg!(windows)` 条件），同理。
- **resize 重绘**：ConPTY 任何 resize 都全量重绘，agent 会重印整个
  历史。因此 manager 侧：无变化的 resize 请求不下发；Windows 上
  仅 cell 尺寸变化时只更新 daemon 模型与 mirror、不 resize ConPTY
  （`output.rs::resize_controlled` 中 `skip_conpty_cell_only`）。
- **Ctrl+C**：daemon 以新进程组启动并清除忽略 Ctrl+C 的标志，
  使 ConPTY 子进程能正常收到 Ctrl+C 而 daemon 本身受保护
  （`crates/runner-daemon/src/daemon/windows_shutdown.rs`）。
- **stop**：Windows 无 SIGHUP 语义，直接终止 job object
  （`ProcessTree::terminate`），以 `WINDOWS_KILL_GRACE = 2s` 轮询
  根进程退出；无 job 则报错。Unix 则先 SIGHUP（killer.kill），
  `HUP_GRACE = 6s`（测试 250ms；按 claude-code 自身关停 failsafe
  定尺寸），超时后对进程组 SIGKILL，`KILL_GRACE = 250ms`；
  停止前先快照后代进程，成功后 `reap_descendants` 收尾，
  避免 agent 死后子进程被 reparent 而逃逸。

### 1.4 reader / idle monitor / forwarder

- **reader 线程**（`pty-reader-<id>`）：64 KiB 缓冲读 master；
  每块先过 `IdleDetector::on_output` 算启发事件，但**先发原始字节、
  后发启发事件**（`emit_read_chunk`），保证 OSC 7501 先被
  `TerminalModel` 解析装好 wait，再让 Ready/Idle 发布，避免竞态。
  EOF/错误后 join monitor、置 `alive=false`、reap 子进程记录
  exit code（`wait()` 失败则 exit_code 保持未设置，manager 按
  crashed 处理）、释放 PTY（drop writer+master）。
- **idle monitor 线程**（`pty-idle-<id>`，50ms 轮询）：驱动
  `IdleDetector::tick`（静默 `DEFAULT_IDLE_THRESHOLD = 2s` 后
  Busy→Idle；resize 后 500ms `RESIZE_GRACE` 内的重绘字节只刷新
  计时、不翻 Busy）；同时 drain hook watcher 事件并转发为
  `AgentEvent`/`ConversationStart`。hook 桥在首次输出后 60s
  （`HOOK_STARTUP_TIMEOUT`）仍无状态且已静默，则判定桥失效：
  program-status 为主的 runtime 发 `ProgramIdentityUnavailable`，
  其余发 `StatusBridgeFailed`，回落到字节活动基线。
  注意：已 resume 且静止的 agent 在下一轮前不报告，故超时后仍
  继续 drain，首个报告即把状态交还 hook。
- **forwarder 线程**（manager 侧，spawn/direct/resume 共用，
  `output.rs::start_forwarder_thread`）：合并至多 1 MiB
  （`MAX_OUTPUT_BURST`）的连续 `Stream` 块后 `ingest_output`；
  路由 `AgentEvent`/`ConversationStart`/`StatusTransition`；
  channel 关闭后查 runtime 最终状态对账 DB（见 §2.3）。
  `kill` 通过 stop flag 让它在约 500ms 内退出并 join。

字节活动基线细节：`IdleDetector` 初始为 Busy；有 terminal adapter
时由 adapter 决定活动字节数（OSC 7501 runtime 的
`ProgramStatusTerminal` 用 `ActivityFilter` 剔除合法 7501 序列，
使状态探针/报告本身不唤醒静默回落，见 §5.4）；shell session 读
OSC 133 命令标记，一旦见到 `133;D`（命令结束）便只跟随标记
（C=Busy、D=Idle），输出/静默/resize 不再影响。输入侧记录
Ctrl+C/Esc 中断键（`pending_cancel` 位标志）供 hook drain 消费。

---

## 2. Session 生命周期与状态

### 2.1 创建与安装 handle

三条创建路径（mission slot、direct chat、fork/resume）最终都：
建 DB 行（`status=running`）→ 组 `SpawnSpec` → `runtime.spawn` →
`install_handle`（`manager/attach.rs`）。`install_handle` 在
terminal-control 锁下：读 DB 中的 terminal binding 与 control group
（见 §4），复用或新建 `TerminalModel`，继承 group 的 controller，
把 runtime 的 `StatusSemantics` 写进 `SessionModel`
（program-status authority / root filter / transcript outcomes /
cancel interrupt / idle completes / suppress child tasks /
native attention / pending first turn），应用
`SessionEvent::Attached`（重置 reducer，保留 `unread_since`），
对账 spawn 期间被推入的尺寸请求，然后发布 spawned 事件并
`publish_initial`。同一 session 同一时刻只有一个 live handle；
generation 以 handle 的 stop flag 指针区分，旧 generation 的迟到
事件/对账不得触碰新 generation。

### 2.2 状态观测的来源与优先级

`AgentObservation { activity, source, outcome, interactions, detail,
program_status, background }`（`protocol/status.rs`）：

- `source`：`hook`（原生 hook 报告）/ `baseline`（字节活动、
  标题、就绪启发，以及——注意——OSC 7501 报告也以 `baseline`
  发布，7501 是附加证据 `program_status` 字段，不新增 source
  取值，以兼容旧客户端）/ `unavailable`。
- `interactions` 非空即 `needs_you`，`reason` 为
  `approval`/`answer`/`unknown`。
- `outcome`：`completed`/`interrupted`/`failed`，是上一轮的结果，
  与当前 `activity` 正交。
- `background=true`：agent 结束本轮但留有会唤醒它的后台工作。
- `program_status: { message, background_tasks }`：7501 证据，
  `background_tasks=0` 时不序列化（见 §6）。

reducer（`SessionModel::apply`）的仲裁要点：

- **hook 一旦 armed**（收到 `source=hook` 的观测），program-status
  与字节基线都不再改状态（`hook_status_armed` 门控
  `apply_program_status`）；桥失效（`BridgeFailed`）后解除。
  对 pi 这意味着：pi 的 hook 扩展只发身份/确认/等待类事件
  （§7），不发 hook 观测，故 7501 始终是 pi 的状态权威——
  【未查证】此推论未在 pi 专用测试中直接断言，是由
  `pi_status.rs` 的事件集合 + reducer 门控推导。
- **program-status authority** 的 runtime（pi、claude-code、codex、
  grok、opencode、trae、antigravity、generic 声明式等）：
  7501 root 报告驱动 activity/outcome/wait；字节基线只在其缺席
  时兜底。authority 与否由 `StatusSemantics` 决定，
  `program_status_authoritative()` 当前直接返回该标志
  （与 hook 开关无关，`runtimes/status.rs`）。
- **submit-busy**：本地提交先乐观置 Busy，10s
  （`SUBMIT_TURN_START_WINDOW`）内无轮次证据则回退 Idle
  （`input-timeout`）；有 hook/7501 证据时输出本身不证明轮次。
- `Lifecycle`：`Attached` 后为默认 `starting`；首次观测发布时
  转 `running`（`publish_snapshot`/`transition`）；`resuming`
  用于 resume 流程的中间态【未查证：具体置位点未逐一追踪】；
  `Exited { crashed }` → `error`（非零/未知退出）或 `stopped`
  （正常/被 kill），并记录 `exit_code`/`error_since`；
  `Detached { stopped: true }`（kill 路径）→ `stopped`。
  处于 `stopped`/`error` 后，迟到的 7501/hook 事件一律忽略
  （序号门控之外还有 lifecycle 门控）。

### 2.3 退出对账（forwarder 收尾）

channel 关闭后：查 `runtime.status()` 取 exit code →
`runtime.stop()` 兜底 → 判定 `final_status`：exit 0 或被
intentional kill → DB `stopped`，否则 `crashed`（exit code
未知也算 crashed）→ 写 DB（`repo::session::set_exit_status`）→
发 `session/exit` 事件 → 释放 handle。特殊情形：

- **resume 早期失败**：resume 后很快非零退出且探针确认原生会话
  已不存在 → 清除 `agent_session_key` 并警告，下次全新启动；
  探针说存在或未查证则保留 key（早期退出本身不证明会话被拒）。
- **startup error 分类**：10s 内非零退出且未开始轮次时，用
  启动输出尾巴（8 KiB）经 adapter 分类出 `StartupError`。
- **shell 行关闭**：非 mission 的 shell session 退出且未设
  `resume_on_launch` 时直接关行并 `forget_session_state`
  （释放 terminal、清 seq/尺寸）；agent 行保留以便 resume。
- **kill**（`manager/lifecycle.rs::kill`）：先标 `killed`
  （使非零退出归类为 stopped 而非 crashed），`runtime.stop`
  失败则回滚标记且 handle 原样保留可重试；成功后才摘 handle、
  清 7501 记录、`Detached { stopped: true }`、置 stop flag、
  join forwarder——返回即保证无 live session。迟到的
  「retained late handle」另有重试停止机制。

### 2.4 daemon 重启

启动时 `cleanup_stale_running_rows_on_startup` 把 DB 中仍为
`running` 的行降为 `stopped`（pid 保留作诊断），
`resume_on_launch` 的 claimed 标记回退为 pending 以便重新认领；
Unix 另有孤儿进程清扫：按记录 pid 查命令行、与记录的
runtime/command 匹配才 SIGKILL，1s 内确认；Windows 因 job
句柄随旧进程关闭，只清 stale pid。随后 `resume_on_launch`
的 session 被重新 spawn（新 PTY、同一行 id 与
`agent_session_key`）。来源：`pty_runtime.rs` 尾部、
`manager/resume.rs`、`repo/session.rs::cleanup_stale_running`。

---

## 3. Attach：snapshot / replay

### 3.1 模型与序号

daemon 内每 session 一个 `TerminalModel`（libghostty-vt
`vt-1.0.2` 的安全包装，`crates/runner-terminal`），scrollback
缺省 10,000 行（`DEFAULT_SCROLLBACK_LINES`，
`vt/terminal.rs`）。manager 为每 session 维护单调递增的
`output_seq`：每块输出（graphics 拆分时每帧）、每次 resize、
每次 controller 变化都 +1。订阅者收到
`TerminalFrame::{Output{seq,bytes}, Resized{seq,cols,rows,cell,controller}, Resync}`。

### 3.2 attach 原子性

`attach_terminal[_with_visibility|_with_history]` 与 companion
attach 共用 `enqueue_attach_locked`（`manager/terminal.rs`）：
**在 `SessionState` 锁内**先向模型 FIFO 通道投递 snapshot 请求
（以当前 `output_seq` 为 seq），再把新订阅者加入 subscribers，
然后**释放锁**才等 snapshot 编码完成（`finish_attach_off_lock`）。
因此 snapshot 恰好覆盖 `seq` 及之前的状态，订阅队列只会收到
`seq` 之后的 frame，不重不漏。detach 按 subscriber id 移除并
关队列；visibility 变化时若期间跳过了 graphics，补发 `Resync`。

帧队列有界：64 帧 / 128 MiB（`TERMINAL_QUEUE_MAX_BYTES`）；
溢出或收到 `Resync` 时队列塌缩为单个 `Resync` 并关闭——
消费者必须重新 attach 拿新 snapshot，而不是试图补帧。
graphics（Kitty）帧对 companion/不可见订阅者剥离命令后转发，
可见桌面订阅者收原文（`push_graphics_frame`）。

### 3.3 两种 snapshot 格式

`TerminalSnapshot { seq, activity, format, unavailable, cols, rows,
cell_width, cell_height, controller, title_stack, bytes/stream,
unfinished_len, preceding_char }`
（`crates/runner-core/src/protocol/terminal.rs`）：

| | `GhosttyBinary`（tag 1） | `Vt`（tag 0，缺省） |
|---|---|---|
| 用途 | 本地桌面 attach（`attach_terminal`） | companion/浏览器（`attach_*_with_history`，history 上限 5000 行） |
| 编码 | libghostty-vt 二进制快照（双屏、scrollback、模式、调色板、previous_codepoint、未完成序列 continuation），无损 | Ghostty Formatter 输出的 VT 字节 + continuation 尾巴，按 history 截断 scrollback |
| `title_stack` | 携带 OSC 22/23 标题栈 | 空 |
| `unfinished_len`/`preceding_char` | 0 / None（已含在二进制内） | continuation 长度与前一字符，解码时分段喂入 |

编码在模型 actor 线程内完成（`ModelCommand::SnapshotBinary` /
`SnapshotVt`）。二进制编码流式写出：超过 4 MiB
（`SNAPSHOT_SPILL_THRESHOLD`）溢出到匿名临时文件（Unix 0600
unlink / Windows delete-on-close），以 `SnapshotStream` 传递，
避免 daemon 持有数百 MB 堆缓冲；客户端侧 staging 上限
RAM 4 MiB、总 staged 768 MiB，溢出只失败该 attachment。

**unavailable 语义**：模型无法在该 seq 序列化（如未完成 VT
序列超过 continuation 保留上限）时返回 `unavailable=true` 的
空 snapshot 并置 `resync_pending`；mirror 必须保留已有同步
视图、等解析回到 ground 后随之而来的 `Resync`，不得清屏。
wire 上 unavailable 以 format tag 的 `0x80` 位表示。

### 3.4 wire 与 replay

本地 IPC wire（`crates/runner-core/src/protocol/wire.rs`）：
帧类型 `ATTACH=8`、`SNAPSHOT=9`（头：subscriber、seq、activity
四元组、format tag、cols/rows、cell、unfinished_len、
preceding_char、JSON meta{controller,title_stack}，均为小端）、
`SNAPSHOT_DATA=18`（分块体）、`SNAPSHOT_ERROR=21`、
`OUTPUT=10`、`RESIZED=11`、`RESYNC=12`、`DETACH=17`、
`SET_VISIBILITY=20`；单帧上限 64 MiB，终端块 64 KiB。
大 snapshot 因此走「头 + 多个 DATA 块」的流式路径，
客户端 staging 见 §3.3。

客户端 mirror（`TerminalMirror`，`crates/runner-terminal/src/terminal.rs`）
以 snapshot 的 seq 为基线应用后续 frame；`Resync` 触发重新
attach（generation 机制丢弃过期的 resync 结果）；unavailable
或损坏的 snapshot 不得弄空白已同步的 mirror，有界重试解码。

**replay**（`crates/runner-terminal/src/replay.rs`）是无头
`Terminal`：`from_snapshot` 按 format 重建（binary 走
`decode_snapshot_reader`，保留 continuation、压缩 history；
VT 走分段 advance + 恢复 preceding_char），
`encode_binary_snapshot` 导出完整状态；fixture 回放
（`replay_bytes`/`replay_fixture`）供回归测试。它证明
snapshot 是自包含的：不需要原始 PTY 字节流即可重建终端。

注意：**snapshot 不落盘**。daemon 重启后终端内容不恢复，
session 靠原生会话 resume 重新产生输出（§2.4、§8）。

---

## 4. Viewport 控制（controller）

### 4.1 谁拥有尺寸与输入

每 session 有一个 controller，wire 形式
`TerminalController::{Desktop, Browser{channel,name}, None}`
（`protocol/terminal.rs`，camelCase tag）。语义：

- `Desktop`：桌面 app 拥有 viewport，可 resize、可输入（缺省）。
- `Browser{channel,name}`：某个 companion/浏览器 channel 拥有。
- `None`：无人拥有（浏览器释放后），桌面 resize 不再生效，
  直到 take-back。

控制以 **control group** 为单位传播：group 是 session 所在的
tab（DB nodes 表查得的全部 session）或单 session
（`session:{id}`）。group controller 记在 `ControlState.groups`，
新 spawn 的 session 继承 group 当前 controller；tab 布局变化
时 `reconcile_tab_control` 重新对齐。controller 变化通过一帧
`Resized`（尺寸不变、controller 变）广播给订阅者，snapshot
头也携带当前 controller。

### 4.2 resize 仲裁（`ResizeControl::apply` + `resize_controlled`）

- **Desktop resize**：仅当当前 controller 就是 Desktop 时生效，
  否则静默忽略（返回 Ok）。这是「终端被别处控制」时桌面
  窗口尺寸不抢夺的机制。
- **TakeBack**（`take_back_terminal`）：无条件把 group 与本
  session 的 controller 设为 Desktop 并按桌面尺寸 resize。
- **Browser resize**（`browser_resize`，尺寸钳制
  cols 20..=512、rows 8..=256）：
  - `take=true`：无条件夺取 group 控制权；
  - `viewport=false`（非 viewport 型请求，如显式接管）且 group
    空闲（None 或已是本 channel）时夺取；
  - `viewport=true` 且未 take：仅当已是本 channel 拥有时
    resize 才生效；controller 为 None 时 viewport 请求
    **不**自动夺取（`apply` 中 `!viewport && controller==None`
    才给）——即「无人控制时浏览器 viewport 不自动接管，
    须显式 take」。
- 生效后：先 resize PTY（killed/resuming 时跳过；Windows
  cell-only 跳过见 §1.3），失败则回滚 controller 并报错；
  再 resize daemon 模型、广播 `Resized` frame、记录
  `last_requested_size/cell`。无变化（尺寸与 controller 都
  没变）直接返回，不惊动 ConPTY 与 mirror。
- **尺寸持久化**：resize 后经 settle worker 防抖
  （`resize_settle_ms`）把最终 cols/rows 写
  `sessions.last_cols/last_rows`；kill/resume 在途时推迟
  settle，rollback 后重新武装。spawn 时若期间有新请求尺寸，
  install 时对账（§2.1）。
- cell 尺寸：任一轴为 0 表示未知（保留现值），非零钳制
  1..=1024（`normalize_cell_size`）；桌面 cell 尺寸被记住
  供后续 spawn 的初始像素尺寸使用。

### 4.3 输入门控

输入与 controller 强绑定：`desktop_input`/`observe_terminal_input`
要求 controller=Desktop，`browser_input` 要求
controller=Browser 且 channel 匹配，否则报
`terminal is controlled elsewhere`。输入经有界队列
（`TerminalInput` + input worker 线程）写入模型/PTY；
composition（IME）所有权按 connection 记录，控制权转移时
清除他人的 composition。浏览器 detach 时按 attachment 记录
决定是否释放 group 控制（释放后 controller=None 并广播）；
channel 整体断开 `release_browser_channel` 清理其全部控制。

---

## 5. OSC 7501 program-status

### 5.1 语法与探针

程序以 OSC 序列报告状态（ST 或 BEL 终止均可）：

```text
ESC ] 7501 ; state=working:app=pi ESC \
ESC ] 7501 ; state=blocked:kind=question:id=a/b:app=codex:title=<b64>:msg=<b64> BEL
ESC ] 7501 ; ? ESC \        ← 探针查询
```

- 探针回复固定为
  `ESC]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,authESC\`
  （`PROBE_REPLY`，BEL 终止时回复亦用 BEL），由 libghostty-vt
  原生回调产生，模型把回复写回 PTY。
- 字段 `key=value` 以 `:` 分隔；未知 key、坏 pair 跳过，
  **同 key 后值胜**；`state` 必填且须为
  `idle|working|done|blocked|error|clear`，否则整条报告无效。
  `kind` 仅 `permission|question|auth` 被识别（其余丢弃）；
  `progress` 为百分比【未查证：越界值的钳制细节在 vendor
  parser 内】；`title`/`msg` 为 base64（可无 padding），
  解码后须为无控制字符的 UTF-8。
- 上限（镜像 Ghostty `program_status.zig:validate`）：
  body ≤4087 字节、key ≤16、`app` ≤32、`id` ≤128
  （每段 ≤32、深度 ≤8、段字符集 `[A-Za-z0-9_.+-]`）、
  title 编码 ≤256/解码 ≤192、msg 编码 ≤2732/解码 ≤2048。
  任一超限整条报告丢弃且不改记录表。
- 解析由 libghostty-vt 原生 `PROGRAM_STATUS` 回调驱动，
  Runner 不自扫字节（`ActivityFilter` 仅用于活动计数，
  §5.4）；OSC 内忽略的 C0 不影响 payload，`ESC` 立即终止
  OSC，`CAN`/`SUB` 取消序列——与 Ghostty VT100 规则一致。

来源：`crates/runner-terminal/src/program_status.rs`、
`crates/runner-terminal/src/vt/terminal.rs`（回调注册）、
`crates/runner-terminal/src/vt/tests.rs`（探针/语法一致性测试）。

### 5.2 记录表（RecordStore）

模型内维护记录表（上限 256 条，满时淘汰最旧）：

- **root 记录**：`id` 为空（缺省）。**child 记录**：`id` 非空，
  以 `/` 分层（如 `a/b` 是 `a` 的子级）。
- 同 `id` 新报告替换旧记录并移到队尾（最新）。
- `state=clear`：删除该 `id` 及其全部后代（`id/` 前缀）；
  root clear（`id` 空）清空整表。
- `app` 继承：child 未声明 `app` 时，沿 `id` 祖先链向上找
  最近的已声明 `app`（含 root）。这使「只在 root 声明
  `app=pi`、child 只带 id」的发射方式能被正确归属。
- 每次变化产出 `Update { current, trigger, root, active_children }`：
  - `trigger`：触发本次更新的记录（app 已解析继承）；
  - `root`：当前 root 记录；
  - `current`：全表按状态优先级
    `blocked > working > error > done > idle`（同级取最新）
    的聚合胜者——**仅供无过滤（Any）模式使用**，见 §6；
  - `active_children`：按（解析后）app 分组统计处于
    `working|blocked` 的 child 数。
- 生命周期清理：shell 返回（OSC 133;D 后 133;A）时只保留
  `done|error` 记录（其余视为已随命令结束）；RIS reset 清空
  整表；session 重新绑定/失效时 `invalidate_records` 清空，
  且若失效瞬间正有一条 7501 在途（continuation 以
  `ESC]7501;` 开头且非探针），该在途报告完成时被丢弃，
  防止上一代状态串入新一代。TUIs 的 transcript zone 也发
  133;A/B/C，故只有「D 后 A」才算 shell 返回。
- Update 以 `(output_seq, subseq)` 排序投递给 reducer；
  同一块输出内的多条报告保持顺序；序号不大于已处理者
  （迟到/重放）被丢弃。

### 5.3 root 状态到观测的映射

权威模式下 root 报告映射（`apply_program_status` 后段）：

| root state | activity | outcome | 其他 |
|---|---|---|---|
| `working` | working | 清除（新轮） | 记 turn 开始；`program_turn_started` |
| `blocked` | idle | — | `interactions=[{reason: kind→approval/answer/unknown}]`，wait id 稳定复用（同 id+reason 不新建） |
| `idle` | idle | 见下 | 轮次结束的判定点（transcript outcome 配对、cancel、idle-completes） |
| `done` | idle | completed | `program_done` 效应（驱动未读/crew 交付） |
| `error` | idle | failed（abort 且已取消时 interrupted） | msg 为 `This operation was aborted` 时特殊处理 |
| `clear`（root） | 回落基线 | 清除 | program_status 证据移除 |

`idle` 的 outcome 由 runtime 语义决定：pi 等
`program_status_transcript_outcomes` 的 runtime 以 transcript
记录的 outcome 与 idle 配对（按 session id 与时间窗匹配，
failed 优先）；opencode 等 `idle_completes` 的 runtime 把
working→idle 直接视为 completed（乐观完成，可被迟到失败
回滚）；其余 idle 不产生 outcome。`message` 经不可见字符
过滤后放入证据。非权威模式（passive shell、antigravity 的
Any 过滤等）走 `current` 聚合或 native-attention overlay，
细节见 §6.3。

### 5.4 活动过滤

`ActivityFilter` 逐字节镜像 Ghostty 的 7501 识别规则，
统计「非 7501 字节」数，跨 chunk 暂扣候选序列直至确认或
拒绝。用途：字节静默基线不被状态报告/探针本身唤醒
（§1.4 的 `ProgramStatusTerminal`）。shell 标记扫描
（`ShellMarks`）同理跨 chunk 工作。

---

## 6. Root filter 与 child / background_tasks 过滤

这是 #1556 类问题的核心机制：同一 PTY 里可能有多个程序
（主 agent、子 agent、工具子进程）都发 7501，必须只让
「本 session 的主程序」驱动状态。

### 6.1 过滤器种类（`ProgramStatusRootFilter`，`runtimes/status.rs`）

| 过滤器 | 语义 | 使用者（本检出） |
|---|---|---|
| `Any`（缺省） | 不过滤，用 `Update.current` 聚合 | passive shell、antigravity、copilot（authority=false） |
| `Fixed(app)` | root 与 child 都钉死一个 `app` 值 | pi=`pi`、claude-code=`claude-code`、codex=`codex`、grok=`grok`、opencode=`opencode`、trae=`traecli`、声明式 runtime 的 `osc_app` |
| `LatchFirst` | 锁存本代首条 root 非 clear 报告的 `app`，之后等同 Fixed | 无 `osc_app` 的声明式 runtime |

另有独立开关 `program_status_suppress_child_tasks`
（opencode=true，其余内置 runtime 为 false）：为 true 时
child 计数恒为 0，连同 app 的 child 也不计。

### 6.2 Fixed 模式的判定（`apply_program_status` 前段）

设钉死值为 `app`（pi 时即 `"pi"`），按 trigger 逐条判定，
**不看 `current` 聚合**——因此 foreign child 即使在聚合中
胜出也无影响：

1. **child trigger（`id` 非空）**：
   - `state=clear`：若声明了 `app` 且 ≠ 钉死值 → 整条忽略；
     否则从活跃 child 集合移除该 id。
   - 非 clear：解析后 `app` ≠ 钉死值 → **整条丢弃**
     （不计数、不改 root、不开 wait、不影响未读/交付）；
     等于钉死值时，working/blocked 记入活跃集合，
     其余状态移出。
   - child 的唯一可见效果是更新
     `program_status.background_tasks`（= `active_children`
     中 app 等于钉死值的 working/blocked child 总数；
     suppress 时恒 0）。计数未变则不发布；变了只重发当前
     观测的证据字段。注释原文：child 记录只贡献
     background-task 详情文本，永不改变 root 状态、未读
     徽标或 crew 交付（#1051）。
2. **root trigger（`id` 空）**：
   - `app` ≠ 钉死值 → 整条丢弃（clear 时若未声明 app 则
     视为本程序 clear，清空 child 计数与集合）；
   - `app` = 钉死值 → 按 §5.3 映射为观测，
     `background_tasks` 取当前同 app child 计数。
3. **无 trigger 的更新**（shell 返回/RIS 等清理产生）：
   root 仍在且 app 匹配 → 只同步 child 计数；否则视为
   program-status 消失，回落字节基线观测。

`LatchFirst` 在锁存前：child trigger 一律忽略；首条带
非空 app 的 root 报告锁存该 app 并按 Fixed 处理；无 app
的 root 报告先按未过滤处理但不锁存。respawn（Attached）
清锁存。

### 6.3 #1556 语境：pi + pi-subagents

【任务给定的语境，本检出中无 `1556` 或 `pi-subagents`
字样，未查证 issue 原文与 pi-subagents 的实际发射格式。】
按上述机制推导：pi session 的过滤器是 `Fixed("pi")`
（`crates/runner-daemon/src/runtimes/pi/mod.rs::status_semantics`，
同时 authority=true、transcript_outcomes=true、
cancel_interrupt=true、suppress_child_tasks=false）。于是：

- pi 本体 root 报告（`id` 空、`app=pi`）驱动状态；
- pi-subagents 若以 **child** 形式报告且 `app=pi-subagents`
  （≠`pi`）→ 按 §6.2(1) 整条丢弃，**不计入
  `background_tasks`**，也不影响 root——这是当前上游的
  既定行为而非解析失败；
- pi-subagents 若以 **root** 形式报告（`id` 空、
  `app=pi-subagents`）→ 按 §6.2(2) 同样丢弃，不会抢占
  或清除 pi 的状态；
- 反之，若子 agent 以 `app=pi` 的 child（或不声明 app、
  靠祖先 root 继承到 `pi`）报告 working/blocked，则计入
  `background_tasks`，仅作详情展示。

即：`background_tasks` 的口径是「同 app 的活跃 child 数」，
不是「全部子任务数」。要让 pi-subagents 的子任务可见，
上游需改过滤口径（如 child 计数放宽 app 匹配）或发射方
改用 `app=pi` + child id——【未查证】上游对 #1556 的
处置方向不在本检出内，本文不预判。

### 6.4 证据的 wire 形式

`ProgramStatusEvidence { message: Option<String>,
background_tasks: usize }` 嵌在 `AgentObservation.program_status`
中；`background_tasks=0` 时省略字段，旧客户端忽略未知字段
即可。`source` 仍为 `baseline`（§2.2）。客户端应把
`background_tasks` 只当详情文本（如「N 个后台任务」），
不得用它推导 busy/idle 或未读——daemon 已保证它不影响
这些信号。

---

## 7. pi 状态桥：`pi_status.rs`

文件：`crates/runner-daemon/src/runtimes/pi/pi_status.rs`。
它与 OSC 7501 是**两条独立通道**：7501（pi 本体发射
【未查证：pi 源码不在本仓库】）给 working/blocked/done
等状态权威；本文件给身份、轮次确认、等待 overlay 与
transcript outcome。两者在 reducer 中配对（§5.3）。

### 7.1 扩展安装与注入

- Runner 内嵌一份 TypeScript 扩展源码 `EXTENSION_SOURCE`，
  原子写入 `<app_data>/pi-hooks/runner-status.ts`
  （`install_extension`，临时文件 + persist）。
- 每次 pi spawn，若 hook 支持且扩展文件存在，argv 注入
  `-e <app_data>/pi-hooks/runner-status.ts`
  （`pi/mod.rs::pi_status_args`）；同时 env 设
  `PI_SKIP_VERSION_CHECK=1`，以及通用的
  `RUNNER_HOOK_ENDPOINT` / `RUNNER_HOOK_GENERATION` /
  `RUNNER_HOOK_SESSION`（hook 桥三件套，缺一扩展直接退出）。
- 扩展要求 pi 版本 ≥1.1.0（`minimumVersion`，读
  `@earendil-works/pi-coding-agent` 的 `VERSION`；读不到
  则不拦截）。仅 TUI 模式（`ctx.mode === "tui"`）工作。

### 7.2 扩展上报的事件

扩展通过 hook endpoint（Unix socket / Windows named pipe）
以长度前缀帧逐条上报（单条 250ms 截止、串行队列上限
64 条/16 MiB，溢出则发一次 `bridge_unavailable` 后停发；
admission 单次有效、永不重放）：

| pi 事件 | 上报字段 | daemon 侧 `AgentEvent` |
|---|---|---|
| `session_start` | reason、session_id、session_file | `ProgramSessionStarted{conversation_changed}`（reason=reload 只更新 transcript 路径，不发事件）；session_id 为 UUID 时另走 `ConversationStart` 持久化 key |
| `input` | text（截断 4096）、session_id、session_file | `ProgramTurnConfirmed{prompt}`（与 7501 working 配对，防重复计轮） |
| `ui_prompt_start/end` | kind ∈ confirm/select/input/editor/custom | `ProgramWaitOverlay{active}`（7501 之外的等待提示，如选择器） |
| `session_shutdown` | reason | `ProgramWaitOverlay{active:false}` + 停编辑器跟踪 |
| `editor_draft`（扩展自采样） | drafting: bool | `EditorDraft`（输入框是否有草稿；100ms 轮询 + 终端输入后采样） |

注意：**没有** working/idle/done 类上报——旧版 status hook
已被丢弃（测试 `legacy_status_hooks_are_dropped`）。状态
完全靠 7501；扩展只补 7501 表达不了的：会话身份/换会话、
用户输入确认、UI prompt 等待、草稿状态。

### 7.3 transcript outcome

`PiStatusWatcher`（`HookWatcher` 实现）在 idle monitor
线程被 drain：先处理 hook 报告，再 tail pi 的 session
transcript（JSONL，路径来自 session_start/input 的
session_file；新会话时从文件尾开始，避免重放历史；
路径变化时重开）。只认 `type=message` 且
`role=assistant` 的记录，按 `stopReason` 映射：

- `aborted`，或 `error` 且 errorMessage 为
  `This operation was aborted` → outcome=interrupted
  （`DeferWhileNativeActive`：等 7501 不再活跃才结算）；
- 其他 `error` → outcome=failed（`NativeFallbackOnly`）；
- `stop`/`length` → `ProgramTurnFinished`。

这些 outcome 与 7501 root idle 按 session id + 时间窗配对
（§5.3），决定最终 `observation.outcome`。pi 的会话文件
本身由 pi 管理，位于 `~/.pi/agent/sessions/<cwd-slug>/`
（可被 `PI_CODING_AGENT_DIR`/`PI_CODING_AGENT_SESSION_DIR`
改址；`pi/mod.rs::pi_conversation_exists` 按
`_<key>.jsonl` 后缀探活，供 resume 失败判定）。

### 7.4 桥失效

扩展缺失/版本过低/endpoint 不通时：identity 与 outcome
通道缺席，7501 仍驱动状态；spawn 时若 authority runtime
无 hook watcher，立即发 `ProgramIdentityUnavailable`
（清除等待 overlay）。hook 桥 60s 无报告的超时逻辑见
§1.4。`status_hooks_enabled` 关闭时 watcher 降为
identity-only（§1.2 步骤 6）。

---

## 8. 持久化文件

app data 目录：`com.wycstudios.runner`（dev 为
`com.wycstudios.runner-dev`）下，macOS 在
`~/Library/Application Support/`，Windows 在 `%APPDATA%`
（缺省 `~/AppData/Roaming`），Linux 在 `$XDG_DATA_HOME`
或 `~/.local/share`（`crates/runner-core/src/app_paths.rs`）。

| 文件/表 | 内容 | 与 session/status 的关系 |
|---|---|---|
| `<app_data>/runner.db`（SQLite，rusqlite + r2d2；`daemon/boot.rs` 打开，migrations 在 `crates/runner-daemon/migrations/`） | 全部结构化状态 | 见下表行 |
| `sessions` 表 | id、mission/role/slot、cwd、status、pid、started/stopped_at、agent_session_key、archived_at、title、pinned_at、agent_runtime/command、project_id、last_cols/last_rows、resume_on_launch、live_title、launch_definition_json、files_root | session 行本体；status 三态、原生会话 key、最后尺寸、resume 标记都在此 |
| `session_attention` 表 | session_id、unread_since、error_acknowledged_at | 未读/错误确认跨重启保留，启动时恢复进 reducer |
| `<app_data>/missions/<mission_id>/events.ndjson`（有 crew 时在 crew 目录下；`runner-core/src/event_log/path.rs`） | append-only NDJSON 事件日志 | mission 的 `session_status`（busy/idle + AgentStatus）等协调事件落此；direct chat 不写 |
| `<app_data>/pi-hooks/runner-status.ts` | §7 的 pi 扩展 | 每次启动可重写，非状态 |
| `<app_data>/bin/`、shim 目录 | bundled `runner` CLI 与 mission shim | spawn PATH 合成（§1.2）；direct chat 不注入 |
| `<app_data>/runnerd.sock` / `mcp.sock`（Unix）；`\\.\pipe\com.wycstudios.runnerd` 等（Windows） | daemon IPC endpoint | attach/snapshot/状态发布通道（§3.4 wire） |
| 终端调色板 | 存 DB（`db::set_terminal_palette`） | daemon 启动恢复，使 resume 的 session 在 app 连接前就能答颜色查询 |
| pi 原生会话文件 `~/.pi/agent/sessions/…/*.jsonl` | pi 自己的 transcript | Runner 只 tail 读 outcome（§7.3），不写 |

**不持久化**（daemon 内存，重启即失）：PTY 进程本身、
`TerminalModel` 的屏幕/scrollback 与 snapshot、7501 记录表、
`SessionModel` 的 activity/outcome/wait（unread 除外）、
controller/viewport 拥有权、帧队列、hook generation。
重启后靠 DB 行 + `agent_session_key` + `resume_on_launch`
重新 spawn 并由 agent 原生 resume 恢复对话，终端画面由
新进程重绘。

临时文件：大 snapshot 的 spill 文件是匿名的
（unlink/delete-on-close），不算持久化（§3.3）。

---

## 9. 对 runner-qt 的含义（简述）

- qt 是委托模式客户端：状态以 daemon 发布的 `AgentStatus`
  为准，不要在 qt 侧重演 7501 过滤——`background_tasks`
  的口径（同 app child）已由 daemon 决定，pi-subagents
  子任务不出现是上游口径问题（§6.3），qt 侧无法也不应
  绕过。
- attach 必须处理 `GhosttyBinary` snapshot + seq 基线 +
  `Resync` 重 attach + unavailable 保留旧视图（§3）；
  帧队列溢出即塌缩为 Resync，不要假设 frame 不丢。
- viewport：controller 不是 Desktop 时桌面 resize 会被
  daemon 静默忽略、输入被拒；qt 的接管/横幅逻辑应以
  snapshot 头与 `Resized` frame 中的 controller 为准，
  接管走 take-back 语义而非普通 resize（§4）。
- DB 行三态与 `AgentStatus.lifecycle/activity` 是不同
  信号：列表排序/图标应分清「进程活着」（running）与
  「agent 在忙」（working/busy）与「等你」（interactions）。

## 10. 未查证清单

1. issue #1556 原文、pi-subagents 的实际 7501 发射格式
   （app 值、id 形式、root/child）——本检出无此字样，
   §6.3 为机制推导。
2. pi 本体发射 `app=pi` 7501 的实现与时机（pi 源码不在
   本仓库）；本文只确认 Runner 侧的接收与过滤。
3. portable-pty 在 Windows 上定位侧载 `conpty.dll` 的
   内部规则；ConPTY 各版本的重绘/管道行为未真机验证。
4. `Lifecycle::Resuming` 的全部置位点、antigravity/copilot
   等非 pi runtime 的状态细节（本文只覆盖与 pi/通用模型
   相关部分）。
5. 本检出为 2026-12-14 的 `0.21.4`；此后上游对
   session/status 的变更不在本文范围。
