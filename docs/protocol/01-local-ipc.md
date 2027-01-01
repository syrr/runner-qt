# Runner 本地 daemon IPC 协议（runnerd）

> 来源：本地 clone `~/workspace/runner-analysis`，HEAD 已核实为
> `80920b65ddf83f84938bdf5897883f6ff4e200d7`
> （`feat(ui): sort online computers first in the computer picker`）。
> 本文所有路径均相对该 clone 根目录，行号为该快照的行号（约数，±数行）。
> 标注 **未查证** 的内容是没有在源码中确认、或需要真机/其他文档确认的事项，
> 不应作为实现依据直接采用。

## 0. 总览

- 本地客户端（官方 app、CLI、runner-qt 等）与 `runnerd` 之间是一条
  全双工字节流：Windows 为命名管道，Unix 为 Unix domain socket。
  同一条连接上复用四类流量：JSON 请求/响应、JSON 事件推送、
  二进制终端 attach/快照/输出、单向的输入/resize 控制帧。
  服务端入口 `crates/runner-daemon/src/daemon/server.rs:203-218`，
  客户端参考实现 `crates/runner-core/src/protocol/socket.rs:329-468`。
- 没有独立的协议版本号。版本协商靠 HELLO 里的 `exe_sha256` 构建哈希
  是否相等（可为空绕过），以及 serde 的增量兼容（见 §9）。
  帧类型与常量定义在 `crates/runner-core/src/protocol/wire.rs:7-30`。
- 请求方法集由一个宏表统一生成：`daemon_api!` 表在
  `crates/runner-core/src/protocol/api.rs:13-252`，展开为 `Request` /
  `Response` 枚举与 `DaemonClient` 方法
  （`crates/runner-core/src/protocol/api.rs:255-280`）。
  本文只覆盖 pi/cmd 会话与远程委托相关的子集，其余方法（mission、crew、
  role、files、changes、worktree、skills、mcp、usage 等）同理可从该表查到
  签名，但不在本文展开。

## 1. 端点（命名管道 / socket 路径）

`daemon_endpoint(app_data_dir, debug)` 定义端点
（`crates/runner-core/src/app_paths.rs:84-104`）：

| 平台 | 正式版 | debug 版 |
|---|---|---|
| Windows | `\\.\pipe\com.wycstudios.runnerd` | `\\.\pipe\com.wycstudios.runnerd-dev` |
| Unix | `<app_data_dir>/runnerd.sock` | 同名文件，位于 `-dev` 数据目录下 |

- Windows 下路径与 `app_data_dir` 无关；仅 debug 构建
  （`debug_assertions`）可被环境变量 `RUNNER_TEST_DAEMON_ENDPOINT` 覆盖
  （`crates/runner-core/src/app_paths.rs:92-96`）。正式版无覆盖入口。
- Unix 的 `app_data_dir`：macOS 为
  `~/Library/Application Support/com.wycstudios.runner[-dev]`，Linux 为
  `$XDG_DATA_HOME` 或 `~/.local/share` 下同名目录，Windows 数据目录为
  `%APPDATA%`（或 `~/AppData/Roaming`）下同名目录
  （`crates/runner-core/src/app_paths.rs:27-46`）。
- 不要混淆 MCP sentinel 端点：Windows `\\.\pipe\com.wycstudios.runner[-dev]`、
  Unix `<app_data_dir>/mcp.sock`，runnerd 绑定它只是为了防止旧版 app
  抢占同一数据库，连接会被直接丢弃
  （`crates/runner-core/src/app_paths.rs:64-82`；
  `crates/runner-daemon/src/daemon/server.rs:286-292,356`）。

### 1.1 访问控制

- Windows 管道用当前用户 SID 的 SDDL `D:P(A;;GA;;;{sid})` 创建
  （仅本用户完全访问），且 `reject_remote_clients(true)` 拒绝远程客户端；
  首个实例带 `first_pipe_instance`，后续 accept 预创建下一个实例
  （`crates/runner-daemon/src/ipc.rs:66-89,160-230`）。
- Unix socket 文件权限 `0600`，绑定前删除残留文件
  （`crates/runner-daemon/src/ipc.rs:139-158`）。
- 除此之外，协议层没有 per-client 鉴权：握手通过后，任何连接都能调用
  全部 `Request` 方法（包括远程管理类，见 §8.3），服务端分发不按
  `client` 名字做权限区分，例外只有 `hook` 专用连接与窗口归属检查
  （`crates/runner-daemon/src/daemon/server.rs:1644-1683,1000-1230`）。
  因此 runner-qt 的自我约束（只用 use 级 `remote_*`）是客户端纪律，
  不是服务端强制。**未查证**：管道 ACL 之外是否有其他本机防护。
- 客户端以 overlapped 方式打开管道读写
  （`crates/runner-core/src/protocol/socket_windows.rs:20-32`）；
  管道忙（`ERROR_PIPE_BUSY` = 231）时每 10 ms 重试，直到 500 ms
  连接截止时间（`crates/runner-core/src/protocol/socket.rs:171-180`）。

## 2. 帧格式（framing）

所有帧统一封装（`crates/runner-core/src/protocol/wire.rs:93-142`）：

```
[u32 LE 长度][u8 kind][payload ...]
```

- 长度 = `1 + payload.len()`，即包含 kind 字节、不包含 4 字节长度前缀本身。
- 合法范围 `1..=MAX_FRAME`，`MAX_FRAME = 64 MiB`；超限或为 0 时读端报错
  并断开（`crates/runner-core/src/protocol/wire.rs:7,125-141`；
  服务端同规则 `crates/runner-daemon/src/daemon/server.rs:1243-1273`）。
- JSON 帧的 payload 是 serde_json 序列化的 UTF-8 JSON（无换行分隔）；
  二进制帧的整数一律小端（LE）
  （`crates/runner-core/src/protocol/wire.rs:144-172`）。
- 会话 id 在二进制帧中的编码为 `session_payload`：
  `[u16 LE 字节长度][UTF-8 id]`，id 超过 65535 字节报错
  （`crates/runner-core/src/protocol/wire.rs:170-176`）。
- 终端数据分片上限 `TERMINAL_CHUNK = 64 KiB`
  （`crates/runner-core/src/protocol/wire.rs:8`），具体分片见 §6。

### 2.1 帧类型表

常量定义 `crates/runner-core/src/protocol/wire.rs:9-29`：

| kind | 名称 | 方向 | payload |
|---:|---|---|---|
| 1 | `HELLO` | C→S | JSON `Hello`（§3） |
| 2 | `WELCOME` | S→C | JSON `Welcome` |
| 3 | `MISMATCH` | S→C | JSON `Welcome`（哈希不匹配） |
| 4 | `SHUTDOWN` | C→S | JSON `Shutdown` |
| 5 | `REQUEST` | C→S | JSON `Call {id, request}` |
| 6 | `RESPONSE` | S→C | JSON `Reply {id, response}` |
| 7 | `EVENT` | S→C | JSON `Event`（§5） |
| 8 | `ATTACH` | C→S | 二进制（§6.1） |
| 9 | `SNAPSHOT` | S→C | 二进制快照头（§6.2） |
| 10 | `OUTPUT` | S→C | 二进制终端输出分片 |
| 11 | `RESIZED` | S→C | 二进制 + JSON controller |
| 12 | `RESYNC` | S→C | `u64 attach_id` |
| 13 | `INPUT` | C→S | `session_payload` + 原始输入字节 |
| 14 | `RESIZE` | C→S | `session_payload` + 尺寸字段 |
| 15 | `TERMINAL_CLOSED` | S→C | `u64 attach_id` |
| 16 | `ATTACH_ERROR` | S→C | `u64 attach_id` + UTF-8 错误信息 |
| 17 | `DETACH` | C→S | `u64 attach_id` |
| 18 | `SNAPSHOT_DATA` | S→C | 快照体分片 |
| 19 | `REQUEST_ERROR` | S→C | JSON `RequestError {id, message}` |
| 20 | `SET_VISIBILITY` | C→S | `session_payload` + subscriber + u8 |
| 21 | `SNAPSHOT_ERROR` | S→C | `u64 attach_id` + UTF-8 错误信息 |

未知 kind：服务端直接断开连接（`unexpected client frame`，
`crates/runner-daemon/src/daemon/server.rs:2182`）；参考客户端读到未知
S→C kind 也断开（`unknown runnerd frame`，
`crates/runner-core/src/protocol/socket.rs:805-810`）。

## 3. 握手：HELLO / WELCOME / MISMATCH / SHUTDOWN

结构体定义 `crates/runner-core/src/protocol/wire.rs:47-72`：

```jsonc
// HELLO (kind=1)，连接后第一帧，必须在 500 ms 内到达
{"exe_sha256": "<hex 或空串>", "client": "app"}

// WELCOME (kind=2) / MISMATCH (kind=3)，payload 结构相同
{"exe_sha256": "<daemon 构建哈希>", "pid": 1234,
 "started_at": "2027-01-01T00:00:00+00:00", "app_clients": 1}

// SHUTDOWN (kind=4)
{"stop_sessions": true, "takeover": false}
```

规则（服务端 `crates/runner-daemon/src/daemon/server.rs:1572-1643`，
客户端 `crates/runner-core/src/protocol/socket.rs:332-375`）：

- 第一帧不是 `HELLO`、或 500 ms 内没收到，服务端断开。
  客户端参考实现同样给握手 500 ms 截止时间。
- `Hello` 未知字段被忽略（serde 默认行为，有专门测试
  `crates/runner-core/src/protocol/wire.rs:250-265`）；
  `Welcome.app_clients` 与 `Shutdown.takeover` 有 `#[serde(default)]`，
  旧端不发也能解。
- 匹配判定：`hello.exe_sha256` 为空串 **或** 与 daemon 的哈希相等，
  即视为匹配。空串是 CLI 的用法（`client:"cli"`、
  `exe_sha256:""`，见 `crates/runner-cli/src/client.rs:73-77`），
  因此第三方客户端发空串即可连上任意构建的 daemon。
  哈希本身是可执行文件的 SHA-256 hex
  （`crates/runner-core/src/daemon_process.rs:465-478`）；
  **未查证**：daemon 侧哈希具体取自哪个文件（app 与 runnerd 是否同文件），
  只确认两侧做字符串相等比较。
- `client` 名字没有白名单。已知取值：`"app"`（官方 app）、`"cli"`、
  `"hook"`、`"stop"`。只有两个名字有特殊语义：
  - `"app"` 且哈希匹配的连接会被计数（`app_clients`），计数发生在
    发 WELCOME 之前；`app_clients` 是含自己在内的当前 app 连接数。
    runner-qt 若自称 `"app"` 会被计入，并影响 takeover 拒绝逻辑；
    自称其他名字（如 `"runner-qt"`）则不计数——这是从源码推出的结论，
    **未在真机验证**。
  - `"hook"` 是专用连接：握手后只接受一帧 `REQUEST` 且必须是
    `hook_report`，回一帧 `RESPONSE` 后结束，deadline 受
    `protocol::hook::DEADLINE` 约束
    （`crates/runner-daemon/src/daemon/server.rs:1644-1683`）。
    普通客户端不要用这个名字。
- 不匹配时回 `MISMATCH`（payload 仍是 `Welcome`，含 daemon 的
  pid/哈希/`app_clients`），随后服务端只等 10 秒内的一帧
  `SHUTDOWN{stop_sessions:true}` 来停掉这个 daemon，其余帧/超时即断开。
  设计意图是新版 app 能停掉旧版 daemon
  （`crates/runner-daemon/src/daemon/server.rs:1624-1643`）。
- 正常连接中收到 `SHUTDOWN`：`stop_sessions:false` 被忽略；
  `true` 则触发 daemon 整体关停。`takeover:true`（替换型 app 的停机）
  在仍有 app 连接时被拒绝，服务端回一帧 `EVENT`，事件名
  `daemon/takeover-refused`，payload `{"app_clients": <n>}`，连接保持
  （`crates/runner-daemon/src/daemon/server.rs:1978-1992`；
  常量 `crates/runner-core/src/protocol/wire.rs:67`）。
- daemon 已开始关停时新连接在握手阶段被直接关闭（不回 WELCOME）
  （`crates/runner-daemon/src/daemon/server.rs:1593-1596`）。
- 参考客户端把连接失败映射为 `ConnectError::{NotRunning, Blocked,
  Mismatch(Welcome), InUse(Welcome), Protocol(String)}`；权限错误映射
  `Blocked`，其余 IO 错误映射 `NotRunning`
  （`crates/runner-core/src/protocol/socket.rs:81-117`）。
  `InUse` 不是线协议概念，是启动器发现哈希不匹配且 `app_clients > 0`
  时的本地判定（`crates/runner-core/src/daemon_process.rs:190-205`）。

## 4. 请求 / 响应

信封（`crates/runner-core/src/protocol/wire.rs:38-41,68-75`）：

```jsonc
// REQUEST (kind=5)
{"id": 1, "request": {"session_stop": {"session_id": "<id>"}}}
// RESPONSE (kind=6)，成功
{"id": 1, "response": {"session_stop": {"Ok": null}}}
// RESPONSE，业务错误
{"id": 1, "response": {"session_stop": {"Err": {"message": "session not found: ..."}}}}
// REQUEST_ERROR (kind=19)，协议层错误（见 §10）
{"id": 1, "message": "..."}
```

- `id` 是客户端自选的 `u64`，响应靠 id 配对；参考客户端从 1 递增，
  且与 attach id 共用同一计数器
  （`crates/runner-core/src/protocol/socket.rs:394,878-912,981-1000`）。
  服务端未见 id 唯一性校验；**未查证**重复 id 的行为，客户端应保证
  在途 id 唯一。
- `Request` / `Response` 是 serde 外部标记枚举：方法名即键名，
  参数为同名字段对象；无参方法序列化为 `{"app_version": {}}`。
  `Response` 的值是 `Result<T, ClientError>`，即 `{"Ok": <T>}` 或
  `{"Err": <ClientError>}`，`()` 成功值为 `null`
  （`crates/runner-core/src/protocol/api.rs:255-280`；
  线格式实例见 `crates/runner-core/src/protocol/tests.rs:1880-1912`）。
- `ClientError = {"message": string, "version_gate"?: {...}}`，
  `version_gate` 仅在 runtime 版本过低时出现，字段
  `{runtime, installed_version, min_version}`
  （`crates/runner-core/src/protocol/client.rs:6-18`；
  `crates/runner-core/src/protocol/runtime.rs:474-478`）。
- 参数对象中 `Option<T>` 字段可省略（serde 视为 `None`），未知字段被忽略。
  个别字段在参考客户端做了“仅 true 时才发”的编码以兼容旧 daemon，
  例如 `session_resume` / `session_unarchive` 的 `restore_in_main`
  线上是 `Option<bool>`，省略即 false
  （`crates/runner-core/src/protocol/api.rs:161,170`）。
- 并发：每连接最多 8 个请求在途执行、64 个排队；超限的新请求立即回
  `REQUEST_ERROR` `"too many pending requests on connection"`。
  响应顺序不保证与请求顺序一致，必须按 id 配对
  （`crates/runner-daemon/src/daemon/server.rs:555-559,2038-2081`）。
- 超时：默认 10 秒；`remote_*` 至少 45 秒，`session_fork` 150 秒，
  `remote_request` 还要叠加 companion 侧预算（普通 30 秒、fork 150 秒，
  再 +10 秒）。服务端从帧到达起计时，排队过期或执行超时都回
  `REQUEST_ERROR`，message 形如
  `request <method> timed out after <ms> ms[ for <path>]`
  （`crates/runner-core/src/protocol/socket.rs:13-78,870-877`；
  `crates/runner-daemon/src/daemon/server.rs:764-782,1355-1500`）。
  注意：超时只是不再等结果，服务端已开始执行的阻塞任务不会被取消，
  副作用可能仍然发生（`spawn_blocking` 结果被丢弃，
  `crates/runner-daemon/src/daemon/server.rs:1418-1498`）。
- 请求帧解码失败（未知方法名、参数类型错误等）但能提取出 `id` 时，
  回 `REQUEST_ERROR`，message 为固定串
  `"Runner CLI and daemon use different client protocols. Restart Runner and retry."`
  （`PROTOCOL_MISMATCH`，`crates/runner-core/src/protocol/wire.rs:30-31`）；
  连 `id` 都提取不出则断开连接
  （`crates/runner-daemon/src/daemon/server.rs:1993-2007`）。
  参考客户端解码 `RESPONSE` 失败也报同一串
  （`crates/runner-core/src/protocol/socket.rs:582-589`）。
- 响应过大（超 64 MiB 帧上限）时服务端改回 `REQUEST_ERROR`
  `"response too large from runnerd: ..."`
  （`crates/runner-daemon/src/daemon/server.rs:1318-1331`）。

## 5. 事件推送（EVENT）

信封（`crates/runner-core/src/protocol/wire.rs:76-82`；
`crates/runner-core/src/protocol/client.rs:20-24`）：

```jsonc
{"event": {"name": "session/updated", "payload": {"session_id": "...", "mission_id": null}}}
{"lagged": 3}   // 丢了 3 个事件，应重新拉取状态对齐
```

- 无订阅请求：握手通过后服务端即开始推送全部事件
  （唯一例外是 changes-viewed 类事件按窗口过滤，
  `crates/runner-daemon/src/daemon/server.rs:1227-1240`）。
  事件源是容量 8192 的 broadcast 通道；订阅者落后时丢最旧事件并以
  `{"lagged": <丢弃数>}` 通知；单个事件超过帧上限也会被替换为
  `{"lagged": 1}`（`crates/runner-daemon/src/events.rs:35-60`；
  `crates/runner-daemon/src/daemon/server.rs:1332-1352,1850-1880`）。
  收到 `lagged` 后应重新调用列表/状态类请求对齐，不要假设增量完整。
- 连接建立后还会补发一次 `daemon/launch-resumed`（若 daemon 启动时
  自动恢复了会话），payload `{"resumed": [<session_id>...], "errors": [...]}`；
  参考客户端把它存为 launch resume report
  （`crates/runner-daemon/src/daemon/server.rs:1700-1725`；
  `crates/runner-core/src/protocol/socket.rs:592-603`；
  结构 `crates/runner-core/src/protocol/session.rs:141-146`）。
- 与 pi/cmd 会话相关的主要事件（payload 均为 JSON 对象）：

| 事件名 | payload | 来源 |
|---|---|---|
| `session/spawned` | `{session_id, mission_id, cols, rows, output_seq}` | `crates/runner-daemon/src/session/manager/events.rs:355-361,460-467` |
| `session/exit` | `{session_id, mission_id, exit_code, success}` | 同上 `:366-371,475-481` |
| `session/archived` | `{session_id, mission_id}` | 同上 `:372-377,483-487` |
| `session/updated` | `{session_id, mission_id}`（个别发送点只有 `session_id`） | 同上 `:378-382`；`crates/runner-daemon/src/ops/session.rs:1033-1052` |
| `session/status` | `{session_id, state, source, status}`，`state` 为 `busy`/`idle`，`status` 为 `AgentStatus`（§7.3） | `crates/runner-daemon/src/session/manager/events.rs:271-290,430-445` |
| `session/warning` | `{session_id, mission_id, kind, message}` | 同上 `:489-503` |
| `session/input-error` | `{session_id, message}`，INPUT/RESIZE 失败时发（无 ack 的补偿通道） | `crates/runner-daemon/src/daemon/server.rs:1785-1792` |
| `session/clipboard` | `{session_id, target, text}` | `crates/runner-daemon/src/session/manager/events.rs:346-353` |
| `session/fork-started` | `{source_session_id, session_id}` | 同上 `:362-365,469-473` |
| `daemon/launch-resumed` | `{resumed, errors}` | 见上 |
| `daemon/takeover-refused` | `{app_clients}` | §3 |
| `remote/status` | `RemoteStatus`（§8.2） | `crates/runner-daemon/src/remote/mod.rs:1109,3273` |
| `remote/overview` | `{computer, overview}`，仅 follow 后 | `crates/runner-daemon/src/remote/client/route.rs:4186,4198` |
| `remote/session-status` | `{computer, status}`，仅 follow 后 | 同上 `:4199` |
| `remote/connection` / `remote/latency` / `remote/feed` / `remote/paired` | **未查证**具体 payload 字段 | 仅确认事件名存在于 `crates/runner-daemon/src/remote/` |

- `daemon/disconnected` 不是线协议事件，是参考客户端在连接断开时本地
  合成的事件（`crates/runner-core/src/protocol/socket.rs:568-575`）。

## 6. 终端 attach / 输入 / resize（二进制帧）

attach 不是 `Request` 方法，而是独立的二进制帧流，本地与远程会话共用。
参考客户端实现 `crates/runner-core/src/protocol/socket.rs:929-1043`，
服务端 `crates/runner-daemon/src/daemon/server.rs:2082-2185,2195-2320`。

### 6.1 ATTACH（kind=8，C→S）

```
[u64 LE attach_id][session_payload(session_id)][可选尾部]
```

尾部三种形态（服务端按长度/内容区分）：

- 空：本地会话，visible=true。
- 单字节 `0`/`1`：本地会话，visible 标志（参考客户端仅在
  invisible 时发 `0`）。
- 其余：JSON `RemoteTerminal {computer, session, cols, rows,
  cell_width?, cell_height?, take_control}`，此时 `session_id` 必须等于
  `remote:{computer}:{session}`，否则服务端断开连接。
  （`crates/runner-core/src/remote/client.rs:155-180`）

同一 `attach_id` 重复 ATTACH 会顶替旧订阅（旧的被 detach）。
参考客户端 attach 超时：本地 10 秒、远程 45 秒；超时/失败后补发
`DETACH`（`crates/runner-core/src/protocol/socket.rs:1016-1042`）。

### 6.2 SNAPSHOT（kind=9，S→C）+ SNAPSHOT_DATA（kind=18）

SNAPSHOT 是快照头，字段顺序固定
（编码 `crates/runner-core/src/protocol/wire.rs:183-231`，
解码 `crates/runner-core/src/protocol/socket.rs:633-720`）：

```
[u64 attach_id][u64 subscriber_id][u64 seq]
[u8 activity_tag: 0=无 / 1=有]
  若为 1: [u64 output_seq][u64 tui_ready_seq][u64 first_paint_seq][u64 paint_seq]
[u8 format: 低7位 0=VT / 1=GhosttyBinary；0x80 位 = unavailable]
[u16 cols][u16 rows][u16 cell_width][u16 cell_height]
[u64 unfinished_len][u32 preceding_char（0xFFFFFFFF = 无）]
[JSON SnapshotHeaderMeta {"controller": ..., "title_stack"?: [string|null...]}]
```

- `subscriber_id` 是后续 RESIZE / SET_VISIBILITY 要回填的订阅者标识。
- `controller` 为 `TerminalController`，JSON 形如 `{"kind":"desktop"}` /
  `{"kind":"browser","channel":<u64>,"name":<string>}` / `{"kind":"none"}`
  （`crates/runner-core/src/protocol/terminal.rs:573-582`）。
- `unavailable=true` 表示 daemon 当时无法序列化终端状态，客户端应保留
  旧画面、等后续 `RESYNC`
  （`crates/runner-core/src/protocol/terminal.rs:628-652`）。
- 快照体由一串 `SNAPSHOT_DATA` 帧承载：
  `[u64 attach_id][u8 last][bytes...]`，每片数据 ≤ `TERMINAL_CHUNK-17`
  字节，`last=1` 为末片（空快照也会发一片空的末片）。
  VT 格式的体是可直接喂给终端模拟器的 VT 字节流；
  GhosttyBinary 体格式**未查证**（本文不展开，runner-qt 应按 VT 路径理解，
  实际收到哪种格式取决于 daemon，**未查证**是否有协商开关）。
- attach 失败回 `ATTACH_ERROR`（kind=16）：`[u64 attach_id][UTF-8 message]`；
  快照体传输中途失败回 `SNAPSHOT_ERROR`（kind=21），同格式。

### 6.3 OUTPUT / RESIZED / RESYNC / TERMINAL_CLOSED（S→C）

- `OUTPUT`（10）：`[u64 attach_id][u64 seq][u8 last][bytes...]`，
  分片规则同 SNAPSHOT_DATA；同一 `seq` 的分片拼齐（`last=1`）才是一帧
  完整输出。参考客户端对拼装总量有 64 MiB 上限，超限断开
  （`crates/runner-core/src/protocol/socket.rs:760-790`）。
- `RESIZED`（11）：`[u64 attach_id][u64 seq][u16 cols][u16 rows]
  [u16 cell_width][u16 cell_height][JSON TerminalController]`。
- `RESYNC`（12）：只有 `[u64 attach_id]`，表示输出流已不可靠，
  客户端应 DETACH 后重新 ATTACH 拿新快照。参考客户端的本地队列溢出
  也会合成 Resync 并关闭该订阅
  （`crates/runner-core/src/protocol/socket.rs:213-245`）。
- `TERMINAL_CLOSED`（15）：`[u64 attach_id]`，会话终端已关闭/订阅结束。

### 6.4 INPUT / RESIZE / SET_VISIBILITY / DETACH（C→S，单向无 ack）

- `INPUT`（13）：`[session_payload][原始字节]`。参考客户端按
  `TERMINAL_CHUNK - 前缀长度` 分片发送
  （`crates/runner-core/src/protocol/socket.rs:929-941`）。
  远程会话的 `session_id` 用 `remote:{computer}:{session}` 地址，
  服务端据此转发到远程；本地则直达 PTY
  （`crates/runner-daemon/src/daemon/server.rs:1732-1750`）。
- `RESIZE`（14）：`[session_payload][u64 subscriber_id][u16 cols]
  [u16 rows][u16 cell_width][u16 cell_height]`
  （`crates/runner-core/src/protocol/socket.rs:942-965`）。
  本地 resize 带 subscriber（origin）参与 viewport 控制权判定；
  远程 resize 服务端忽略 origin、直接转发尺寸
  （`crates/runner-daemon/src/daemon/server.rs:1758-1784`）。
  cell 尺寸 0 表示未知（保持现值），非零钳制到 1..=1024
  （`crates/runner-core/src/protocol/terminal.rs:538-550`）。
- `SET_VISIBILITY`（20）：`[session_payload][u64 subscriber_id][u8 visible]`。
- `DETACH`（17）：`[u64 attach_id]`，取消订阅；连接断开时服务端自动
  清理该连接全部 attach
  （`crates/runner-daemon/src/daemon/server.rs:946-1000,2180`）。
- 这三类单向帧没有响应；失败通过 `session/input-error` 事件回报
  （§5）。服务端用一个专用线程串行处理 INPUT/RESIZE/SET_VISIBILITY，
  保证同连接内顺序（`crates/runner-daemon/src/daemon/server.rs:1727-1794`）。
- 本地夺回尺寸控制另有请求方法 `terminal_take_back`
  `{session_id, cols, rows, cell_width, cell_height} -> ()`
  （`crates/runner-core/src/protocol/api.rs:77`）；
  远程对应 `remote_take_control` / `remote_claim_control`（§8）。

## 7. 会话操作（pi / cmd 相关）

方法签名出处统一为 `crates/runner-core/src/protocol/api.rs` 对应行；
下表“参数”为 `Request` 变体的字段（即请求 JSON 中方法名下的对象）。

运行时标识：`Runtime` 枚举线名为 kebab-case 字符串，含 `"pi"`、
`"shell"`、`"claude-code"`、`"codex"`、`"opencode"` 等共 11 个
（`crates/runner-core/src/runtime.rs:3-20,58-72`）。
注意各方法对 runtime 的编码不一致：`session_start_chat` 的
`args.runtime` 是 `Runtime` 枚举字符串，而
`session_start_runtime_with_speed` / `session_start_direct` 的
`runtime` 是普通字符串（同样填 `"pi"`）。

`ProjectScope` 线格式是外部标记枚举且大小写敏感：
`"Infer"`（按 cwd 推断项目）/ `"Root"`（无项目）/ `{"Project": "<id>"}`
（`crates/runner-core/src/protocol/project.rs:8-17`）。

### 7.1 列表 / 概览 / 状态 / 目录

| 方法 | 参数 | 返回 | 说明 |
|---|---|---|---|
| `session_list_with_activity` | `{}` | `Vec<Value>` | 最近 direct 会话列表，每行是 `DirectSessionEntry` JSON 额外注入 `"activity"` 字段（§7.3 的 `Activity`）`api.rs:57`；`crates/runner-daemon/src/ops/session.rs:1967-1980` |
| `session_list_recent_direct` | `{}` | `Vec<DirectSessionEntry>` | 同上但无 activity，`agent_session_key` 恒为 null `api.rs:157` |
| `session_list_archived` | `{}` | `Vec<DirectSessionEntry>` | 已归档 direct 会话，新归档在前 `api.rs:156` |
| `session_list` | `{mission_id}` | `Vec<SessionRow>` | 某 mission 的会话行 `api.rs:155` |
| `session_get` | `{session_id}` | `Option<DirectSessionEntry>` | direct 详情（含 key/model/effort）；非 direct 返回 null `api.rs:153` |
| `session_get_with_status` | `{session_id}` | `Value` | 行 JSON + 注入 `agent_model/effort/speed/runtime/command`、`agent_status`、`activity`；不存在则 Err `session not found: <id>` `api.rs:58`；`ops/session.rs:429-473` |
| `session_details` | `{}` | `Map<session_id, DirectSessionEntry>` | 最近列表逐个取详情的合集 `api.rs:250-251` |
| `session_live_ids` | `{}` | `Vec<String>` | 当前有活 PTY 的会话 id `api.rs:64` |
| `session_status_snapshot` | `{}` | `Map<session_id, AgentStatus>` | 全量状态快照（含 stopped/crashed 行的生命周期修正）`api.rs:168`；`ops/session.rs:95-204` |
| `session_activity_snapshot` | `{}` | `Map<session_id, "busy"\|"idle">` | 仅忙/闲投影 `api.rs:148` |
| `live_session_counts` | `{}` | `Map<runtime, usize>` | 各 runtime 活进程数 `api.rs:147` |
| `app_version` | `{}` | `String` | daemon 的展示版本号，如 `0.23.0 (abc1234)` 形态 `api.rs:43`；`crates/runner-core/src/version.rs:38-70` |
| `runtime_catalog` | `{}` | `Vec<RuntimeCatalogEntry>` | runtime 目录：`{name, display_name, command, available, default_model, default_effort, models[], efforts[], installed_version?, available_version?, min_version?, below_minimum?, ...}` `api.rs:135`；`crates/runner-core/src/protocol/runtime.rs:266-295` |
| `runtime_status_list` | `{}` | `RuntimeStatusResponse` | `{shell, runtimes[], npm_available}`，各 runtime 可执行文件探测状态 `api.rs:146`；`runtime.rs:182-187` |
| `discovery_snapshot` | `{}` | `DiscoverySnapshot` | `{checking, result, shell_env}` 环境发现快照 `api.rs:199` |

`DirectSessionEntry` 主要字段（`crates/runner-core/src/protocol/session.rs:49-108`）：
`session_id, project_id, role_id, handle, agent_runtime, agent_command,
agent_model, agent_effort, display_name, status, title, live_title, cwd,
started_at, stopped_at, resumable, native_fork, forkable,
agent_session_key, pinned, archived_at`（及可选 `claude_account`）。
其中 `status` 为 `"running"|"stopped"|"crashed"`
（`crates/runner-core/src/protocol/model.rs:163-170`），
`agent_runtime` 是字符串如 `"pi"` / `"shell"`；
`title` 是用户重命名，null 时前端自拟标题。

本地没有名为 overview 的请求；“概览”是远程的 `remote_overview`（§8），
本地等价物是上面的列表 + 状态快照组合。

### 7.2 创建（pi / shell）

| 方法 | 参数 | 返回 |
|---|---|---|
| `session_start_chat` | `{args: StartDirectSessionArgs}` | `StartDirectSessionOutput` |
| `session_start_runtime_with_speed` | `{runtime, scope, cwd, cols, rows, model, effort, speed}` | `StartDirectSessionOutput` |
| `session_start_direct` | `{role_id, runtime, model, effort, scope, cwd, cols, rows}` | `SpawnedSession` |
| `session_start_shell_in` | `{scope, cwd, cols, rows, worktree}` | `SpawnedSession` |

出处：`api.rs:62,164,166,167`。

- `StartDirectSessionArgs` 全部字段可选：
  `{role_id?, runtime?, model?, effort?, speed?, project_id?, cwd?,
  worktree?, scope?, cols?, rows?, initial_prompt?}`；无 role 时
  `runtime:"pi"` 即起一个无角色 pi 会话；`initial_prompt` 是启动后
  自动发送的第一条用户消息
  （`crates/runner-core/src/protocol/session.rs:147-185`；
  `crates/runner-daemon/src/ops/session.rs:1942-1965`）。
- `SpawnedSession = {id, mission_id, role_id, handle, pid}`；
  `StartDirectSessionOutput` 是其字段平铺再加 `{project_id, cwd}`
  （`crates/runner-core/src/protocol/session.rs:120-146`）。
  拿到 `id` 后用 ATTACH 帧接终端（§6），创建本身不带输出流。
- `session_start_shell_in` 起的是用户配置的登录 shell（runtime
  `"shell"`），无 agent prompt/hooks。Windows 下 shell 解析顺序：
  配置 shell → PATH 中的 `pwsh.exe`/`powershell.exe` → `%ComSpec%`
  （缺省 `cmd.exe`）；因此“cmd 会话”在装有 PowerShell 的机器上实际
  可能是 pwsh/powershell，**取决于 daemon 机器环境，未查证 boss 机器
  的实际结果**（`crates/runner-daemon/src/ops/session.rs:1727-1758,1805-1848`）。
  协议层没有传 shell 命令/参数的字段（无 `cmd /k xxx.bat` 之类入口）。
- `speed` 为 `"standard"|"fast"`（Codex 专用，pi 忽略与否**未查证**）
  （`crates/runner-core/src/protocol/model.rs:17-24`）。
- `worktree` 为可选 git worktree 规格对象，本文不展开其字段
  （`crates/runner-core/src/protocol/worktree.rs`）。

### 7.3 状态结构 `AgentStatus`

`session_status_snapshot` 与 `session/status` 事件共用
（`crates/runner-core/src/protocol/status.rs:3-113`）：

```jsonc
{
  "lifecycle": "starting|resuming|running|stopped|error",
  "observation": {
    "activity": "working|idle|ready|unavailable",
    "source": "hook|baseline|unavailable",
    "outcome": "completed|interrupted|failed|null",
    "interactions": [{"id": "...", "reason": "approval|answer|unknown",
                      "owners": ["..."], "since": 0}],
    "detail": "using_tools|compacting_context|null",
    "program_status": {"message": "...", "background_tasks": 0}, // 可选
    "background": true                                            // 可选
  },
  "exit_code": null, "error_since": null, "failed_since": null,
  "unread_since": null,
  "startup_error": {"runtime": "pi", "message": "...", "output": "..."}, // 可选
  "interrupted_since": null                                              // 可选
}
```

时间字段 `*_since` 为毫秒时间戳（i64）。注意三套活动枚举不要混：
`Activity`（working/idle/ready/unavailable，状态快照与
`session_list_with_activity` 用）、`SessionActivityState`
（busy/idle，`session_activity_snapshot` 与 `session/status` 的
`state` 用）。

### 7.4 生命周期：stop / resume / rename / archive 等

| 方法 | 参数 | 返回 | 语义与约束 |
|---|---|---|---|
| `session_stop` | `{session_id}` | `()` | 校验存在后 kill；不存在 Err `session not found: <id>` `api.rs:59`；`ops/session.rs:1850-1857` |
| `session_kill` | `{session_id}` | `()` | 直接 kill，不做存在性校验 `api.rs:154`；`ops/session.rs:87-93` |
| `session_close` | `{session_id}` | `()` | 仅 shell 会话：停进程并删行（永久关闭）；agent 会话 Err `... is not a shell session` `api.rs:150`；`ops/session.rs:940-1000` |
| `session_delete` | `{session_id}` | `()` | 删会话行 `api.rs:151`（细节**未查证**） |
| `session_resume` | `{session_id, cols, rows, restore_in_main?}` | `SpawnedSession` | 恢复已停会话（同 id）；`cols/rows` 为 null 时用持久化的上次尺寸，再兜底 80×24；并发 resume Err `... is already being resumed` `api.rs:161`；`ops/session.rs:1105-1246` |
| `session_restart` | `{session_id, cols, rows}` | `SpawnedSession` | 仅 mission slot，direct 会话 Err `only mission slots can be restarted` `api.rs:160`；`ops/session.rs:1248-1265` |
| `session_fork` | `{source_session_id, title, cols, rows}` | `SpawnedSession` | 原生 fork；超时预算 150 秒（§4）`api.rs:152` |
| `session_rename` | `{session_id, title}` | `()` | `title:null` 或全空白 = 清除重命名；首尾空白会被 trim；发 `session/updated` `api.rs:159`；`ops/session.rs:1026-1052` |
| `session_pin` | `{session_id, pinned}` | `()` | 置顶/取消 `api.rs:158` |
| `session_archive` | `{session_id}` | `()` | 归档；运行中不可归档（Err 提示先 kill），shell 会话 Err `terminal sessions cannot be archived` `api.rs:149`；`ops/session.rs:491-545` |
| `session_archive_direct` | `{session_id}` | `()` | direct 专用：运行中先 kill 再归档；mission 会话/shell 分别报错 `api.rs:60`；`ops/session.rs:1859-1940` |
| `session_archive_direct_with_missions` | `{session_id, with_missions}` | `Vec<String>`（被连带归档的 mission id） | 同上，可连带归档 linked missions `api.rs:61` |
| `session_unarchive` | `{session_id, restore_in_main?}` | `()` | 取消归档，仅 direct `api.rs:170`；`ops/session.rs:671-690` |
| `terminal_metadata` | `{session_id}` | `{title, live_cwd, link_cwd, cols, rows, controller}` | 终端元数据 `api.rs:78`；`crates/runner-core/src/protocol/terminal.rs:584-592` |
| `terminal_palette` | `{palette}` | `()` | 设置 daemon 侧终端调色板（会影响官方 app 与远程观看者）`api.rs:81` |
| `terminal_take_back` | `{session_id, cols, rows, cell_width, cell_height}` | `()` | 本地夺回 viewport 控制 `api.rs:77` |

## 8. 远程委托（remote_*）

本地 daemon 代为连接 hub/远程主机，客户端只与本地 daemon 说话。
方法表 `crates/runner-core/src/protocol/api.rs:14-42`。

### 8.1 use 级（委托模式应只用这些）

| 方法 | 参数 | 返回 | 说明 |
|---|---|---|---|
| `remote_status` | `{}` | `RemoteStatus` | 本机远程状态/账号（§8.2） |
| `remote_computers` | `{}` | `Vec<Computer>` | 远程电脑列表；`computer` 标识是主机 fingerprint（旧客户端的数字 relay host id 可能仍被接受，注释见 `api.rs:31`，确切接受范围**未查证**） |
| `remote_overview` | `{computer}` | `Overview` | 远程概览（§8.2），一次性拉取 |
| `remote_follow` | `{computer, follow}` | `()` | 订阅/退订该电脑的 `remote/overview`、`remote/session-status` 事件；服务端按连接 owner 记账，连接断开自动清理（`crates/runner-daemon/src/daemon/server.rs:1075-1090`）。注意宏表里的 handler 传 owner=0，实际分发被连接层拦截改传连接 id |
| `remote_request` | `{computer, request}` | `RemoteResult` | 向远程主机发一条 companion `ClientMessage`（§8.2） |
| `remote_take_control` | `{computer, session, cols, rows, cell_width, cell_height}` | `()` | 远程 viewport 接管尺寸 |
| `remote_claim_control` | 同上 | `()` | 远程 viewport claim（与 take 的细微差别**未查证**） |
| `remote_trust` | `{}` | `RemoteTrust` | 本机指纹/已配对设备（只读） |

远程终端 attach/input/resize 不走 `remote_*` 请求，而是 §6 的二进制帧：
ATTACH 尾部带 `RemoteTerminal` JSON，INPUT/RESIZE 用
`remote:{computer}:{session}` 地址。

### 8.2 主要结构

- `RemoteStatus`（`crates/runner-core/src/remote/status.rs:89-150`）：
  `{state, origin, account, host_name, host_id, fingerprint, last_error,
  pairing_window, lan, tailscale, direct_port, route_priority}`；
  `state` 为带 `kind` 标签的枚举：`off / enrolling{user_code,
  verification_uri, verification_uri_complete, expires_at} /
  confirming{account, expires_at} / connecting{attempt} /
  connected{since} / reconnecting{attempt, next_retry_at} / paused /
  stopped{reason}`；`account = {username, display_name}|null`。
- `Computer`（`crates/runner-core/src/remote/client.rs:73-115`，camelCase）：
  `{id, relayHostId?, name, info, fingerprint, online, connectedAt,
  lastSeenAt, self, paired, availableRoutes, activeRoute, activeRttMs,
  lanEndpoint, tailscaleEndpoint, routePinned, routeOverride}`。
  路由枚举 `RouteKind` 线名为 `"lan"|"tailscale"|"relay"`
  （`crates/runner-core/src/remote/client.rs:1-20`）。
- `Overview`（`crates/runner-core/src/companion/overview.rs:18-30`，camelCase）：
  `{projects[], tabs[], missions[], sessions{<id>: Session}, sidebar?,
  terminalPalette?}`。`sessions` 值含 kind（chat/agent/shell）、状态等
  字段，细节见该文件，本文不逐字段展开（**部分未查证**）。
- `remote_request` 的 `request` 是 companion `ClientMessage`：
  带 `"type"` 标签、camelCase 变体，如
  `{"type":"overview","id":1,...}`；变体包括
  `hello/overview/feed/follow/unfollow/answer/post/attach/input/
  takeControl/viewport/detach/ping` 以及无标签的 action 请求
  （`crates/runner-core/src/companion/messages.rs:9-27`）。
  返回 `RemoteResult = {result: <任意 JSON>, features: [<string>...]}`
  （`crates/runner-core/src/remote/client.rs:325-335`）。
  companion 协议本身（action 目录、feed、错误码）不在本文范围，
  应另文记录；本文仅确认它被原样嵌在本地 IPC 的 JSON 里转发。

### 8.3 管理级（线上有，委托模式不应调用）

以下方法同样可经本地 IPC 调用（§1.1 无服务端鉴权区分），但属于
账号/身份/配对管理，runner-qt 委托模式应避免：
`remote_enroll_start/confirm/cancel`、`remote_set_paused`、
`remote_set_lan`、`remote_set_tailscale`、`remote_set_route_priority`、
`remote_retry`、`remote_logout`、`remote_set_pin`、`remote_unlock_pin`、
`remote_pair_open/close`、`remote_revoke_device`、
`remote_reset_identity`、`remote_pair`、`remote_pair_link`、
`remote_set_computer_routes`、`remote_set_computer_endpoint`、
`remote_forget`（`api.rs:15-37`）。
其中 PIN/配对链接参数是 `Secret` 类型，序列化形态**未查证**，
不应在日志中打印。

## 9. 版本与兼容

- 无协议版本号字段；兼容策略是“构建哈希相等才算同版”（§3），
  空哈希绕过后靠 serde 增量兼容兜底。
- 增量兼容的实际手法（均有源码/测试依据）：
  - 新字段加 `#[serde(default)]` / `skip_serializing_if`
    （如 `Welcome.app_clients`、`Shutdown.takeover`）；
  - 未知字段忽略（`Hello` 未来字段测试，
    `crates/runner-core/src/protocol/wire.rs:250-265`）；
  - 新的可选参数“仅非默认时发送”，使旧 daemon 能解码旧形态
    （`restore_in_main`，§4）；反之新请求发给旧 daemon 会被明确拒绝
    为 `PROTOCOL_MISMATCH`，而不是被误执行为相近操作
    （`crates/runner-core/src/protocol/tests.rs:1845-1912` 的
    project_delete 案例）。
- 未知帧 kind、未知方法、未知枚举值（如新 runtime 名）都会导致
  断开或 `PROTOCOL_MISMATCH`，没有能力协商/降级握手。因此第三方
  客户端应：发空 `exe_sha256`、只用已知方法、容忍未知事件名与
  未知 JSON 字段、收到 `lagged` 后全量对齐。
- `app_version` 返回的是展示版本字符串，不是可比较的 semver，
  不要据此做兼容判断（`crates/runner-core/src/version.rs:38-70`）。
- runtime 最低版本是另一层门禁：`runtime_catalog` 的
  `min_version/below_minimum` 与错误里的 `version_gate`（§4、§7.1）。

## 10. 错误形态汇总（无数字错误码）

本地 IPC 没有数字错误码体系，错误以以下形态出现：

| 形态 | 触发 | 载荷 |
|---|---|---|
| `MISMATCH` 帧 | HELLO 哈希非空且不相等 | `Welcome` JSON；之后仅 SHUTDOWN 有效（§3） |
| `RESPONSE` 的 `Err` | 业务错误（不存在、状态不允许等） | `ClientError {message, version_gate?}`，message 为人类可读字符串，如 `session not found: <id>` |
| `REQUEST_ERROR` 帧 | 请求解码失败（`PROTOCOL_MISMATCH` 串）、排队/执行超时、队列满、响应过大 | `{id, message}`（§4） |
| `ATTACH_ERROR` / `SNAPSHOT_ERROR` 帧 | attach 失败 / 快照传输失败 | `attach_id` + UTF-8 message |
| `session/input-error` 事件 | INPUT/RESIZE/SET_VISIBILITY 处理失败 | `{session_id, message}` |
| `daemon/takeover-refused` 事件 | takeover 时仍有 app 连接 | `{app_clients}` |
| 直接断开 | 第一帧非 HELLO、握手超时、未知帧 kind、帧长非法/截断、ATTACH 远程地址不匹配、请求无 id | 无载荷，客户端只能见 EOF/管道关闭 |
| `{"lagged": n}` 事件 | 事件订阅落后或单事件过大 | 丢弃计数，应全量对齐（§5） |

daemon 内部错误类型（sqlite/io/json/超时等）在出站时被压平为
`ClientError.message` 字符串，仅 runtime 版本门禁保留结构化
`version_gate`（`crates/runner-daemon/src/error.rs:53-166`）。
因此客户端不应按 message 文案做精确分支（文案可能随版本变化，
**未查证**其稳定性承诺），只宜展示与粗分类。

## 11. 未查证清单

- boss 的 Windows 机器上管道实际行为、shell 实际解析结果
  （pwsh/powershell/cmd）——需真机验证。
- `exe_sha256` 在 daemon 侧取自哪个文件；自称非 `"app"` 名字
  （如 `"runner-qt"`）的全部副作用——仅由源码推断。
- GhosttyBinary 快照体格式及 VT/Ghostty 的选择/协商方式。
- companion `ClientMessage` 的 action 目录与 `remote_request`
  的 result/features 语义——应另文（远程/companion 协议）记录。
- `remote/connection`、`remote/latency`、`remote/feed`、
  `remote/paired` 事件的 payload 字段；`Overview.sessions`
  逐字段定义。
- 重复请求 id、重复 attach id 之外（如 INPUT 指向不存在会话时
  是否必发 input-error）的边角行为。
- `session_delete` 的确切语义；`remote_take_control` 与
  `remote_claim_control` 的差别；`Secret` 参数的序列化形态。
- 错误 message 文案的跨版本稳定性。
