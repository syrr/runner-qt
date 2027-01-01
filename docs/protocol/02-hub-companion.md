# 02 — 上游 Runner HUB + COMPANION/REMOTE 协议

本文整理上游 Runner 的远程访问协议：账号服务（下称 **hub**，含 enrollment RPC 与 relay）
如何把两台机器撮合到一起，以及两端在撮合之后跑的端到端加密 **companion v1** 协议。
面向 runner-qt 的委托模式（delegate）实现与排查：runner-qt 本身不直接说这套协议，
而是经本地官方 `runnerd` 的 named-pipe IPC 委托（见 01 号文档，此处不展开）；
但理解 hub/companion 分层，才能判断某个故障出在哪一层、哪些状态归 `runnerd` 所有。

## 0. 来源、快照与可信度标记

- 唯一来源：本地克隆 `~/workspace/runner-analysis`，HEAD
  `80920b65ddf83f84938bdf5897883f6ff4e200d7`（2026-12-14）。下文所有源码路径
  均相对该克隆根目录。
- 上游自带的设计说明 `docs/tech/remote-control.md` 写于更早的 `0d5ef17a`
  （2026-11-10），其中关于私有服务端仓库 `YeelinksCo/runner-server` 的描述
  （部署、队列上限、服务端 ping 间隔等）**无法从本地克隆核实**，引用时标
  【未核实】。
- 标记约定：无标记 = 可在所引源码中直接查到；【推断】= 由客户端代码反推的
  服务端行为；【未核实】= 本地无依据（服务端私有、或快照之后的上游变更）。
- hub 服务端本身不在克隆内。下文对 hub 的描述全部来自客户端的请求构造、
  响应解析与错误处理，即“客户端期望的契约”，不是服务端实现说明。

核心源码地图：

| 层 | 路径 |
| --- | --- |
| hub RPC / relay 常量、enrollment 类型、control 帧 | `crates/runner-core/src/remote/mod.rs` |
| 账号 host 列表类型（`Computer`）、路由种类 | `crates/runner-core/src/remote/client.rs` |
| `HostInfo`（hostname/platform/arch/osVersion/runnerVersion） | `crates/runner-core/src/remote/identity.rs` |
| origin / relay URL 校验 | `crates/runner-core/src/remote/origin.rs` |
| 本地状态类型（`RemoteStatus`/`RemoteTrust`/`PairedDevice`） | `crates/runner-core/src/remote/status.rs` |
| 配对链接 `runner://pair?…` | `crates/runner-core/src/remote/pairing_uri.rs` |
| companion 消息（hello/welcome/attach/input/…） | `crates/runner-core/src/companion/messages.rs` |
| companion overview 结构 | `crates/runner-core/src/companion/overview.rs` |
| companion actions（startChat/stop/rename/…） | `crates/runner-core/src/companion/actions.rs` |
| Noise/CPace 握手、records 流控 | `crates/runner-core/src/companion/channel/{handshake,cpace,records,mod}.rs` |
| golden fixtures（wire 形状的权威样本） | `crates/runner-core/src/{remote,companion}/fixtures/*.json` |
| host 侧状态机（enrollment/presence/重连） | `crates/runner-daemon/src/remote/machine.rs` |
| HTTP RPC + WebSocket upgrade 传输 | `crates/runner-daemon/src/remote/transport.rs` |
| host 侧 channel 池、握手授权、serve 循环 | `crates/runner-daemon/src/remote/channels.rs` |
| LAN/Tailscale direct listener | `crates/runner-daemon/src/remote/direct_listener.rs` |
| 配对窗口（一次性 secret） | `crates/runner-daemon/src/remote/pairing_window.rs` |
| 密钥/信任/目录持久化 | `crates/runner-daemon/src/remote/{store,trust,persistence,direct_config}.rs`、`remote/client/directory.rs` |
| client 侧目录、配对、路由竞速与会话 | `crates/runner-daemon/src/remote/client/{mod,directory,route,terminal}.rs` |
| host 侧 companion 适配器（overview/attach/input 执行） | `crates/runner-daemon/src/companion/{mod,core,actions,feed,linger}.rs` |

## 1. 总体架构：三方、两条出站连接、两道门

```text
client runnerd ──WS /relay/client?host=<id>──▶ hub (relay) ◀──WS /relay/host── host runnerd
      │                                                                            │
      └────────────── 端到端加密 channel（Noise + companion v1）────────────────────┘
      └────────────── 或直连 LAN/Tailscale：WS ws://<addr>:41920/runner/v1/channel ─┘
```

- 术语：**host** = 被访问的电脑（其 `runnerd` 提供终端）；**client** = 访问方
  （另一台电脑的 Runner，或手机 app）；**companion** = 两端在加密 channel 内说的
  JSON 协议（v1）。源码里 client 侧沿用旧名 `BrowserPair`/`BrowserConnect`/
  `Controller::Browser`，读作“远程 client”，与浏览器无关
  （`docs/tech/remote-control.md` 开头有说明）。
- 两道独立的门，缺一不可：
  1. **hub 决定路由给谁**：只有已 enrollment 到某账号的电脑，才能经 relay
     路由到同账号的 host。relay 只转发字节、编号 channel，不持有 channel 密钥
     【服务端行为为推断，依据客户端契约】。
  2. **host 决定信任谁**：只有事先配对过的 client 公钥能通过 Noise 握手
     （§6）。拿到账号密码或控制 hub，仍过不了 host 的配对信任。
- 直连（LAN/Tailscale）完全绕过 hub：无账号、无 relay，同一套 Noise +
  companion 跑在一条直达 host 的 WebSocket 上（§5.2）。因此“hub 不可用”
  只影响 relay 路由与账号目录，不影响已配对的直连。

分层封装（由内向外）：

```text
companion JSON 消息（≤ 1 MiB，终端字节 base64）
  → records：切成 ≤65,518 B 的 record，1 B kind（0=part,1=end,2=credit）
    → Noise transport seal（ChaCha20-Poly1305，+16 B tag）
      → channel frame：1 B kind（明文，§6.1）+ Noise 消息（≤65,536 B）
        → relay host 侧再加 4 B 大端 channel 号；直连无此前缀
          → WebSocket binary frame
```

## 2. Hub 端点清单

默认 origin `https://runner.yeelinks.com.cn`
（`crates/runner-core/src/remote/mod.rs: DEFAULT_ORIGIN`）。origin 可配置，
但必须为 HTTPS（仅 `http://localhost` / `http://127.0.0.1` 例外），且无
path/userinfo/query/fragment（`remote/origin.rs: canonical_origin`）。

### 2.1 RPC（HTTP POST + JSON）

统一形式：`POST {origin}/api/runner_server.v1.{Service}/{Method}`，
请求/响应均为 JSON（camelCase，形似 ConnectRPC 的 JSON 编码【推断】），
`Content-Type` 由 reqwest `.json()` 设置；需要鉴权时带
`Authorization: Bearer <credential>`（header 标 sensitive）。
客户端约束：15 s 超时、不跟随重定向、响应体上限 128 KiB；非 200 时解析
`{"code": "...", "message": "..."}`，`code` 只认
`invalid_argument|resource_exhausted|unauthenticated|unavailable|internal|unknown`，
其余归一为 `unknown`（`crates/runner-daemon/src/remote/transport.rs: rpc_service`）。

| Service / Method | 鉴权 | 请求 → 响应 | 调用方 |
| --- | --- | --- | --- |
| `HostEnrollmentService/StartEnrollment` | 无 | `StartRequest{host:HostInfo, hostKey}` → `StartResponse{deviceCode, userCode, verificationUri, verificationUriComplete, expiresIn, interval}` | host 申请加入账号（§3） |
| `HostEnrollmentService/PollEnrollment` | 无（凭 deviceCode） | `PollRequest{deviceCode}` → `PollResponse{state, hostId?, credential?, relayUrl?, account?, claimExpiresAt?}` | host 轮询审批结果 |
| `HostEnrollmentService/SignOutHost` | Bearer credential | `Empty{}` → `Empty{}` | host 注销自己（logout） |
| `HostClientService/ListAccountHosts` | Bearer credential | `Empty{}` → `Computers{hosts:[Computer]}` | client 拉账号目录/presence（§4） |

类型定义：`crates/runner-core/src/remote/mod.rs`（enrollment）、
`remote/client.rs`（`Computers`/`Computer`）；调用点：
`crates/runner-daemon/src/remote/mod.rs` 的 `perform`
（Start/Poll/SignOut）、`remote/client/mod.rs: HttpService::list`
（ListAccountHosts）。除此之外克隆内没有其他 hub RPC。

注意：`ListAccountHosts` 用的是**本机自己的 enrollment credential**
（本机先作为 host enrollment 进账号，再以同一 credential 作为 client
列目录、连别人）。没有单独的“client 登录”凭据——这正是委托模式下
runner-qt 不持有任何 hub 凭据、账号状态全归本地 `runnerd` 的原因。

### 2.2 Relay WebSocket

| 端点 | 谁连 | 鉴权与子协议 | 用途 |
| --- | --- | --- | --- |
| `wss://{origin}/relay/host`（URL 由 PollEnrollment 的 `relayUrl` 下发，须与 origin 同 host/端口、path 恰为 `/relay/host`） | host `runnerd`，远程开启期间常驻一条 | `Authorization: Bearer <credential>`；`Sec-WebSocket-Protocol: runner-relay.v1`（`SUBPROTOCOL`） | presence + 接收 channel（§4.1） |
| `wss://{origin}/relay/client?host=<relayHostId>` | client `runnerd`，每个打开的 host 一条 | 同一 Bearer credential；子协议 `runner-client.v1` | 到该 host 的一条 channel |

upgrade 由 reqwest 发 HTTP/1.1 GET 完成（以便复用代理配置），校验 101、
`Sec-WebSocket-Accept` 与回显的子协议后转成 tungstenite socket
（`remote/transport.rs: connect_upgrade / connect_client`）。
帧大小上限：host 侧 `MAX_RELAY_SIZE = MAX_FRAME + 4 = 65,540`；
client 侧 `MAX_RELAY_SIZE - 4 = 65,536`（client 帧无 channel 前缀）。

host 侧 socket 上跑两类帧：

- **Text = control JSON**（≤ `MAX_CONTROL_SIZE` = 64 KiB），
  `Control` 枚举（`remote/mod.rs`）：
  - host→hub：`{"type":"hello","host":HostInfo,"features":["channels"]}`
    （upgrade 后第一帧，`transport.rs: send_hello`）；
  - hub→host：`{"type":"welcome","hostId":"…","name":"…","account":{username,displayName}}`；
  - hub→host：`{"type":"channelOpen","channel":17}` /
    `{"type":"channelClosed","channel":17}`；
  - host→hub：`{"type":"closeChannel","channel":17}`。
  未知 `type` 解码为 `Control::Unknown` 并忽略（向前兼容）。
- **Binary = channel 数据**：`[4 B 大端 channel 号][channel frame]`，
  channel 号非 0（`companion/channel/mod.rs: wrap/unwrap`）。

client 侧 socket 上只有 binary channel frame（无前缀、无 control 文本）；
hub 用 WebSocket close code 表达拒绝，client 的映射
（`remote/client/route.rs: close_error`）：4401 unauthenticated、
4404 notFound、4409 offline、4426 channelsUnsupported、
4429 tooManyChannels，其余 routeClosed。

### 2.3 网页端点（仅 enrollment 审批）

`StartResponse.verificationUri` / `verificationUriComplete`
（样本形如 `https://runner.example/hosts/add?code=BCDF-GHJK`，
见 `remote/fixtures/start_response.json`）是给用户在浏览器打开、
登录账号并批准这台电脑的页面。客户端只校验它与 origin 同源后展示，
不抓取其内容。hub 的账号注册/登录/改名/删除 host 等网页功能不在
克隆的协议面内【未核实】。

## 3. Enrollment 与身份密钥

### 3.1 三类密钥/凭据，不要混淆

| 名称 | 形态 | 谁持有 | 用途 |
| --- | --- | --- | --- |
| host identity key | X25519 静态密钥对，私钥 32 B（base64 存） | host 本机 secret store | Noise 静态身份；公钥指纹即这台电脑的稳定 ID |
| enrollment credential | `rhc_` + 43 字符 `[A-Za-z0-9_-]` | 每台 enrollment 过的电脑 | hub 鉴权（RPC Bearer + 两个 relay upgrade） |
| client key（每 host 一把） | X25519 静态密钥对 | client 本机 secret store，按 host 指纹索引 | client 对该 host 的 Noise 静态身份；同条目 pin 住 host 公钥 |

- 指纹：`SHA-256(public_key)` 前 10 字节，hex 按 4 字符分组空格分隔，
  共 24 字符，如 `300c 9c96 03b9 2a4b 39ed`
  （`remote/mod.rs: fingerprint`；`remote/client.rs: valid_fingerprint`）。
  它同时是 `Computer.id`（目录合并键）、配对链接 `fp`、信任表键。
- `HostKey::generate` 用 snow 以 `Noise_XX_25519_ChaChaPoly_BLAKE2s`
  参数生成密钥对（仅借 snow 的 DH 生成，实际握手用 SHA256 变体，见 §6）；
  私钥在内存中 `Zeroizing`，Debug 输出脱敏。
- credential 格式校验 `valid_credential`；日志脱敏 `redact()` 会擦除
  `rhc_…` 与配对链接的 `k=` 参数。
- 另有两类短期秘密：enrollment 的 `deviceCode`（轮询凭据）与配对秘密
  （6 位 PIN / 一次性链接 secret，§6.2），都不上 hub。

### 3.2 Enrollment 流程（device-code 式）

状态机在 `crates/runner-daemon/src/remote/machine.rs`，副作用（RPC/落盘/
连接）由 `remote/mod.rs: perform` 执行：

1. 本机先确保有 host identity（`Identity::load_or_create`，不存在才生成；
   损坏/读不出时报错，绝不覆盖重建——否则指纹变化、所有配对失效）。
2. `StartEnrollment{host: HostInfo::current(), hostKey: base64(public)}`。
   30 s 内无响应则放弃。响应校验：两个 verification URI 须与 origin 同源、
   `deviceCode/userCode` 非空、`expiresIn/interval > 0`，否则停为
   `UpdateRequired`。`resource_exhausted` → 提示稍后再试；
   `invalid_argument` → `UpdateRequired`。
3. UI 展示 `userCode` + verification URI，用户在网页批准/拒绝。
   本机按 `interval` 秒 `PollEnrollment{deviceCode}`，状态
   `ENROLLMENT_STATE_PENDING|DENIED|EXPIRED|APPROVED|UNSPECIFIED`
   （未知值按 Pending 处理）。轮询可容忍网络失败（退避重试），
   恢复窗口为 `expiresIn + 5 min`。
4. `APPROVED` 时校验：credential 格式、`relayUrl` 合法（同源 wss +
   `/relay/host`）、`hostId` 非空、`account` 与 `claimExpiresAt` 存在；
   任一不合 → `UpdateRequired` 停机（防服务端/中间人下发怪数据）。
   此时 credential 与 `Saved` 记录落盘（§7），但 `activated=false`。
5. 若调用方要求确认账号（app 内发起时 `confirm_account=true`），先进入
   `Confirming` 展示账号，用户确认才连接；拒绝则走 logout 清理。
   `claimExpiresAt` 是“必须在此之前完成首次连接激活”的期限，过期未激活
   则删除本地 enrollment（`expire`）。
6. 连 `/relay/host`、发 control `hello`、收到 hub `welcome` 且其中
   `hostId` 与保存的一致 → `activated=true`、状态 `Connected`。
   welcome 里的 `name`/`account` 回写本地记录（name 经 `redact`）。

重连/停机语义（`machine.rs` + `remote/mod.rs: close_action/upgrade_action`）：

- upgrade HTTP 400/403 → `Stopped(UpdateRequired)`；401 →
  `Stopped(Removed)`；429 → 按 `Retry-After`（缺省 60 s）等待；
  其余退避重连（`backoff`：`random % min(1000<<min(attempt,6), 60000)` ms，
  即上限约 60 s 的 full jitter；连接存活 ≥60 s 后 attempt 清零）。
- relay close 4001 → `Stopped(InUseElsewhere)`（同 credential 别处上线）；
  4003 → `Stopped(Removed)`（被账号移除）；1012 → 1–10 s 随机后重连
  （服务端重启）；其余退避。
- `Removed/InUseElsewhere` 可手动 Retry；Pause 只断 relay（保存
  `paused=true`），不注销；Logout = 断开 + 删本地 credential/记录 +
  `SignOutHost` RPC（失败则报告“仍在账号列表中，需网页移除”）；
  ResetIdentity = logout + 换新 identity key + 清空信任表（所有配对作废）。
  重新 enrollment（logout 后再 Start）**保留** identity key，指纹不变。

## 4. Presence（在线状态）

presence 分两半：hub 眼里的 host 在线（目录展示用），与本机眼里的
relay 连接健康（重连用）。克隆内没有独立的 presence 订阅/推送通道；
目录靠轮询 `ListAccountHosts`。

### 4.1 Host 侧：常驻 relay 连接即 presence

- `/relay/host` 连接 + control `hello{host:HostInfo, features:["channels"]}`
  是 host 上线的全部动作【hub 如何据此置 online 为推断】；`hello` 每次
  重连重发，`HostInfo` 每次现取（hostname/platform/arch/osVersion/
  runnerVersion，字段有长度上限与归一化，`remote/identity.rs`）。
- 心跳：连接空闲 10 s 发 WebSocket Ping（`IDLE_PING_SECS`），5 s 内无
  任何帧（Pong 或其他）判定死亡并重连（`PONG_TIMEOUT_SECS`）；
  收到 hub 的 Ping 也刷新计时。网络变化/唤醒触发 probe：立即 Ping，
  3 s（`PROBE_TIMEOUT_SECS`）无响应即断开重连。Connecting 状态 10 s
  未收到 welcome 视为失败。
- 系统睡眠时主动关闭 relay（Close Away）并暂停一切 hub 流量，
  唤醒后重连；睡眠期间不发 RPC、不 dial（`liveness.rs` 与
  `machine.rs` 的 Sleep/Wake 输入）。

### 4.2 Client 侧：ListAccountHosts 目录

响应 `hosts[]` 每行（`remote/client.rs: Computer`，wire 为 proto-JSON
camelCase）：

```json
{"id":"7383920468475904","name":"Mac Studio","info":{HostInfo},
 "fingerprint":"300c 9c96 03b9 2a4b 39ed","online":true,
 "connectedAt":"2026-10-23T00:00:00Z","lastSeenAt":"2026-10-22T00:00:00Z",
 "self":true}
```

客户端在反序列化边界做两件关键事（`relay_hosts`）：

1. 校验指纹格式与 `id` 为 u64 数字串，任一行非法则整表失败；
   然后把数字 `id` 挪到 `relayHostId`，`id` 改写为指纹——此后全系统
   以指纹为电脑身份，数字 id 仅用于 `/relay/client?host=` 寻址。
2. **剥离一切 client 本地字段**（`paired/availableRoutes/activeRoute/
   lanEndpoint/tailscaleEndpoint/routePinned/routeOverride` 全部清零），
   防止 hub 下发伪造的直连地址或路由策略。直连端点只能来自已认证的
   companion `welcome`、配对链接或用户手填（§5.2）。

目录合并（`remote/client/mod.rs: computers` + `directory.rs`）：

- 结果缓存 5 s（429 时 60 s）；同指纹多行（重复 enrollment 残留）按
  self > online > 最近 connectedAt/lastSeenAt > 数字 id 取一行，
  其余数字 id 收进 `relayHostAliases`。
- 与本地 `remote-computers.json` + `client-keys` 合并：`paired` 由本地
  是否有该指纹的 client key 决定；本地已配对但不在账号列表中的电脑
  （如纯直连配对）仍会出现在目录里（`online=false`，靠直连可达）。
- `self=true` 的行是本机自己，UI 层据此排除/标记；client 不会对自己
  开 channel。

## 5. 路由：relay 与直连（LAN / Tailscale）

`RouteKind = lan | tailscale | relay`，默认优先级即此序
（`remote/client.rs: RouteKind::default_priority`），全局可调
（`remote-direct.json: route_priority`），每台电脑可覆盖
（`ComputerRoutePolicy{useDefault, order, disabled}`，至少保留一条）。

### 5.1 Relay 路由

- client 开 `/relay/client?host=<relayHostId>` 一条 WS = 一条 channel；
  host 侧 hub 发 `channelOpen{channel}`，host 建 channel 任务，
  此后 binary 帧以 channel 号多路复用到 host 的单条 `/relay/host` 上。
  host 同时最多 16 条 channel（`channels.rs: MAX_CHANNELS`，relay 与
  直连各一个池），超限回 `reject(busy)` + `closeChannel`。
- channel 号由 hub 分配【推断】，host 拒绝 0 号与重复号
  （`badHandshake`）。client 主动关、host 撤销设备、或 channel 任务
  结束时，host 发 `closeChannel`；hub 发 `channelClosed` 时 host
  终止对应任务。
- relay 只见：账号归属、channel 号、帧大小与时序、握手帧的 kind 字节
  与 `reject` 原因（明文，§6.1）；companion 内容与终端字节在 Noise 内。

### 5.2 直连路由（LAN / Tailscale）

- host 侧 listener 默认关（`lan_enabled/tailscale_enabled=false`），
  开启时**只 bind 过滤后的具体地址、永不 bind 0.0.0.0/::**：
  LAN 只收私有 IPv4（10/8、172.16/12、192.168/16，排除 loopback/
  link-local/CGNAT 与虚拟网卡前缀 utun/docker/veth/tailscale/wg 等）；
  Tailscale 只收 100.64/10 与 fd7a:115c:a1e0::/48 的隧道地址，
  并探 `tailscale status --json` 取 MagicDNS 名。默认端口 41920
  （`DEFAULT_DIRECT_PORT`，LAN 与 Tailscale 共用一个 `direct_port`）。
  源码：`remote/direct_listener.rs`、`remote/direct_config.rs`。
- 直连握手是普通 WebSocket upgrade 到 `ws://<addr>:<port>/runner/v1/channel`
  （明文 ws，保密性靠 Noise；无子协议、无 Authorization）。
  host 侧门禁（在分配握手状态之前）：每 IP 最多 8 条打开连接、
  2 条未完成握手；path 必须恰为 `/runner/v1/channel` 且**不得带
  Origin 头**（防浏览器跨站），违规连接零字节断开；握手 10 s 超时；
  空闲 10 s Ping / 5 s Pong 超时。
- 端点学习：host 在 companion `welcome` 里附带当前 `lan`/`tailscale`
  端点（`{address, port}`，Tailscale 优先 MagicDNS）；client 写入
  `remote-computers.json`（`auto_learned=true` 的才会被覆盖，
  用户手填的 `auto_learned=false` 不动）。配对链接也可携带端点（§6.2）。
- client 拨号竞速（`remote/client/route.rs`）：排在 relay 之前的直连
  路由并发尝试（LAN 超时 2 s、Tailscale 3 s），relay 有 500 ms
  head-start 延迟——直连在 500 ms 内成功则根本不拨 relay；直连全败
  则立即拨 relay；否则 500 ms 时 relay 加入竞速，胜者保留、败者取消。
  已在低优先级路由上时，后台按 30/60/120 s 退避探测更高优先级路由，
  探测完成 IK+welcome 后切换（先关旧 channel 让 host 把终端流 park
  进 linger，再装新 channel 并以 `resume` 重连，§8.4）。
- 路由关闭通知：host 关掉某条路由（如关 LAN）时，只对该路由上的
  channel 发 companion `closing{reason:"routeDisabled"}`，client 立即
  切下一条；全部路由暂停才发 `closing{reason:"paused"}`。

## 6. 安全 channel：Noise IK + CPace 配对

实现：`crates/runner-core/src/companion/channel/{mod,handshake,cpace,records}.rs`，
host 侧授权在 `crates/runner-daemon/src/remote/channels.rs: authorize`，
client 侧在 `remote/client/route.rs: pair/connect_handshake`。
两端同一份 Rust 实现；测试向量在 `channel/vectors/{channel,cpace-b3}.json`。

### 6.1 Channel frame 与 reject

每帧 1 字节 kind（明文）+ body，整帧 ≤ `MAX_FRAME` = 65,536 B：

| kind | 名称 | 方向 | 含义 |
| --- | --- | --- | --- |
| 1 | Connect | client→host | Noise IK 消息 1（body 恰 96 B） |
| 2 | Accept | host→client | Noise IK 消息 2（body 恰 48 B） |
| 3 | Pair | client→host | PIN 配对 opener（仅 relay，body 恰 96 B） |
| 4 | PairReply | host→client | 配对回复（body 恰 128 B） |
| 5 | PairFinish | client→host | 配对消息 3（body ≥64 B，含加密的设备名） |
| 6 | Data | 双向 | Noise transport record（§6.4） |
| 7 | Reject | host→client | body 为 ASCII 原因，之后 channel 关闭 |
| 8 | PairLink | client→host | 一次性链接配对 opener（任意路由，body 恰 96 B） |

Reject 原因：`noPin`（未设 PIN / 配对窗口未开）、`pinLocked`、
`wrongPin`、`unknownDevice`（IK 公钥不在信任表）、`busy`（channel 满）、
`badHandshake`（其余一切格式/解密失败）。握手（含 companion hello）
总时限 30 s（`channels.rs: open/open_direct` 的 deadline）。

### 6.2 配对：CPace + Noise XXpsk3

首次连接无信任关系，用共享秘密配对。两种模式共用同一套机器，
靠 kind 字节与 prologue 域分离，**绝不交叉尝试**：

| 模式 | opener | prologue | 秘密 | 允许路由 | 失败计数 |
| --- | --- | --- | --- | --- | --- |
| PIN | 3 `Pair` | `runner-pair-v1` | host 上设置的 6 位数字 PIN | 仅 relay（直连收到直接 `badHandshake`，不碰 CPace） | `remote-trust.json: failed_pins`，5 次锁定（`pinLocked`，需在 host 本地解锁） |
| Link | 8 `PairLink` | `runner-pair-link-v1` | 配对窗口的一次性 secret（16 随机字节，base64url） | 任意（窗口开着时） | 窗口内计数，5 次烧毁窗口；不影响 PIN 锁定 |

- PIN：恰 6 位 ASCII 数字（弱 PIN 如 `123456` 只警告不拒绝，
  `remote/mod.rs: is_weak_pin`）；存在 host identity 记录里，永不离开本机。
- 配对窗口：host 本地打开，TTL 300 s，secret 只在内存（zeroize），
  成功配对一次即消费关闭；状态只暴露 `{expiresAt, routes}`。
  链接形如
  `runner://pair?v=1&fp=<20 hex>&k=<secret>[&n=<name>][&lan=<ip>][&ts=<host>][&p=<port>][&r=<relayHostId>][&o=<origin>]`
  （`p`/`o` 为默认值时省略；`k` 解码后 16–64 B；未知参数忽略、
  重复参数拒绝；`remote/pairing_uri.rs`）。二维码即该 URI 的 QR 编码。
- CPace（ristretto255，`channel/cpace.rs`）：以
  `G = HashToGroup(DSI="CPaceRistretto255", PRS=秘密, CI=prologue, SID=sid)`
  为生成元，`sid` 为 client 随机 16 B；双方各选标量发 `Ya=a·G`/`Yb=b·G`，
  共享点 `K=a·b·G` 经 SHA-512  transcript 哈希得 64 B ISK。
  作用：6 位 PIN 的离线字典攻击不可行，在线每提交一次只能猜一个，
  再叠加 5 次锁定。
- Noise 模式 `Noise_XXpsk3_25519_ChaChaPoly_SHA256`，prologue 即上表
  字符串；PSK = ISK 前 32 B，混入消息 3（`set_psk(3, …)`）。

帧级流程：

```text
client 生成本 host 专用 X25519 密钥对（每 host 一把，配对时新生成）
client → host : Pair/PairLink  body = sid(16) ‖ Ya(32) ‖ Noise msg1(→e, 48)
host   → client: PairReply     body = Yb(32) ‖ Noise msg2(←e,ee,s,es, 96)
client 校验 msg2 中的 host 静态公钥指纹 == 期望（链接 fp / 目录 fingerprint）
client → host : PairFinish     Noise msg3(→s,se,psk)，payload = {"name":"<设备名>"}
host 解密成功 ⇒ 秘密正确；把 client 公钥+设备名写入信任表（先落盘后放行）
双方进入 transport；client 收到并成功解密第一帧 Data 后才保存 client key
```

细节：设备名非空、≤64 B、去控制字符；host 静态公钥在秘密验证前就已
出现在 msg2，所以 client 必须先核对指纹、且等第一帧 Data 解密成功
（证明对方同时持有 identity 私钥与秘密）才落盘信任。PIN 成功清零
`failed_pins`；Link 成功不触碰 PIN 计数。改 PIN / 开关窗口 / 暂停 /
注销 / 重置身份都会 bump 相应 generation，使在途握手失效。

### 6.3 复连：Noise IK

已配对 client 知道 host 公钥（pin 住），用
`Noise_IK_25519_ChaChaPoly_SHA256`，prologue `runner-connect-v1`，
一轮往返：

```text
client → host : Connect  IK msg1(→e,es,s,ss)，body 96 B（空 payload）
host 解出 client 静态公钥，查信任表：不在表 → reject(unknownDevice)
host   → client: Accept  IK msg2(←e,ee,se)，body 48 B（空 payload）
双方进入 transport
```

`unknownDevice` 的处理分路由：relay 上明确报错且**保留**本地配对
（提示核对指纹后重新 Pair）；直连上只跳过该路由（可能是同 IP 的
另一台机器），不删 key。host 侧另有“未确认设备”门：刚配对但信任
落盘未确认的设备暂不放行 IK（`channels.rs: authorize` 的
`unconfirmed` 检查）。

### 6.4 Transport records 与流控

握手后所有 companion 消息走 `Records`（`channel/records.rs`）：

- 明文 record = `[kind 1 B][body]`：kind 0 = 消息片段（more）、
  1 = 消息末片、2 = credit（body 为 4 B 大端增量）。
  body ≤ `MAX_RECORD_BODY` = 65,518 B；整条 companion 消息 ≤ 1 MiB，
  超限即断 channel。
- 信用制流控：每方向初始 credit 512 KiB，发送扣减、接收方处理完
  消息后以 credit record 归还（累计欠账 ≥64 KiB 才发）；
  在途成本上限 768 KiB（每 record 另计 82 B 开销估算）；
  输出 pacing：窗口 128 KiB / 500 ms（慢 client 不拖垮 host 其他 channel）。
- 信用与数据同为加密 record，relay 无法区分。

## 7. 信任与状态存储（文件清单）

根目录为 app data dir：`{base}/com.wycstudios.runner`（debug 版
`-dev` 后缀）；base 在 macOS 为 `~/Library/Application Support`，
Windows 为 `%APPDATA%`（缺省 `~/AppData/Roaming`），Linux 为
`$XDG_DATA_HOME`（缺省 `~/.local/share`）
（`crates/runner-core/src/app_paths.rs`）。下表文件均在该根目录下，
JSON、原子写（tempfile + fsync + rename），Unix 下 0600；
损坏文件改名保留为 `<name>.bad` 并回退默认（secret 文件除外，见下）。

| 文件 / 存储项 | 内容 | 源码 |
| --- | --- | --- |
| `remote.json` | enrollment 记录 v1：`origin, hostId, relayUrl, account, hostName, fingerprint, activated, claimExpiresAt, paused, stopped`（**不含 credential**） | `remote/persistence.rs` |
| `remote-trust.json` | host 信任表 v1：`devices[]`（`fingerprint, name, public_key(base64), paired_at, last_seen_at, kind, connected/connected_route` 后两者落盘时强制清零）、`failed_pins, pin_locked` | `remote/trust.rs` |
| `remote-direct.json` | 直连配置 v1：`lan_enabled, tailscale_enabled, direct_port, route_priority` | `remote/direct_config.rs` |
| `remote-computers.json` | client 目录 v1：按指纹索引的 `name, info, paired_at, last_seen_at, relay{host_id,origin}, lan/tailscale{endpoint,auto_learned}, route_override` | `remote/client/directory.rs` |
| secret store 项 `host-identity` | `Identity{v:1, key: base64(私钥), pin: Option<Secret>}` | `remote/store.rs` |
| secret store 项 `<origin>` | `Secrets{v:2, credential}`（v1 含 legacy `key`，恢复时迁移进 identity 并改写为 v2） | `remote/store.rs: restore` |
| secret store 项 `client-keys` | 按 host 指纹索引的 `ClientKey{private, public(字节数组), name, paired_at}`；超 2560 B 时分片为 `client-keys/<uuid>/<i>` + `RUNNER-CLIENT-KEYS:` manifest，另有 `client-keys-cleanup` 日志项 | `remote/store.rs: ClientKeys` |

secret store 的平台实现（`remote/store.rs: OsStore`，命名空间
`<app_identifier>.remote`）：

- macOS 正式版：Keychain generic password（service=命名空间，
  account=项名，label “Runner remote access”，不同步 iCloud）；
  macOS debug 版改用文件（免 Keychain 弹窗）。
- Windows：Credential Manager generic credential，
  target = `<命名空间>/<项名>`，`CRED_PERSIST_LOCAL_MACHINE`
  （2560 B 分片即为其 blob 上限）。
- Linux（及其他 Unix）：根目录下文件——`remote-identity.json`、
  `remote-client-keys.json`、`remote-credential-<sha256(origin) hex>.json`；
  要求目录属当前用户且 others 不可写、文件 0600 且非 symlink，
  否则拒绝读取。

对 runner-qt 的含义：以上全部由官方 `runnerd` 独占读写；
runner-qt 委托模式下不应直接读这些文件（尤其 secret store），
账号/信任/目录状态一律经 IPC 的 `remote_status` / `remote_computers`
等查询获取。

## 8. Companion v1 协议

加密 channel 内是 JSON 文本消息（UTF-8），`type` 字段判别，
字段 camelCase，终端字节为标准 base64（含 padding）。
定义：`crates/runner-core/src/companion/{mod,messages,overview,actions,status}.rs`；
样本：`companion/fixtures/*.json`。

### 8.1 版本与 features

- `VERSION = 1`；host 只接受包含 1 的版本列表
  （`VersionRange{min:1,max:1}.negotiate`，取交集最大值）。
- client 首帧必须是 `hello`（无 id）：
  `{"type":"hello","versions":[1],"client":"runner","build":"<版本>"}`
  桌面 client 的 `client` 固定 `"runner"`，手机为 `"ios"`，其余归
  `unknown`——该值只决定 host 信任表里的设备 kind 展示
  （phone/computer/unknown），不影响权限。
- host 回 `welcome`：
  `{"type":"welcome","version":1,"name":"…","runnerVersion":"…","platform":"macos|windows|linux","features":[…],"lan":{address,port}?,"tailscale":{address,port}?}`
  `name` 优先账号里的 host 名，缺省 hostname；`lan/tailscale` 为当前
  直连端点（无则省略）。版本无交集时回 `error{unsupportedVersion, versions:{min,max}}`
  并关闭。hello 之前发其他消息、或重复 hello，直接断 channel。
- `features` 是能力广告，当前 host 全量发送
  （`crates/runner-daemon/src/companion/mod.rs: FEATURES`）：
  `overview, feed, follow, unfollow, answer, post, role, crew, createRole,
  updateRole, deleteRole, createCrew, updateCrew, deleteCrew, addSlot,
  updateSlot, removeSlot, reorderSlots, runtimeTaskStart, runtimeTask,
  catalog, usage, folders, startChat, startShell, stop, markViewed, resume,
  restart, fork, close, rename, archive, layout, pin, move, reorderPinned,
  createProject, optionalProjectPath, updateProject, deleteProject,
  keepProjectMembers, startMission, stopMission, resumeMission, linkMission,
  unlinkMission, addMissionRole, removeMissionRole, attach, input,
  takeControl, viewport, detach, ping, terminalResume`。
  其中多数与请求 `type` 同名；`optionalProjectPath`、`keepProjectMembers`、
  `terminalResume` 是行为开关（client 据此决定是否发送相应字段，如
  attach 的 `resume` 仅在 host 广告 `terminalResume` 时才带）。
  老 host 的 features 可能是子集，client 必须按广告降级
  （如无 `ping` 时改用 WebSocket ping 探活）。

### 8.2 请求/响应/推送的通用规则

- 除 hello 外，每个 client 请求带数值 `id`（u64）；host 以
  `{"type":"result","id":N,"result":<任意 JSON>}` 或
  `{"type":"error","id":N,"code":"…","message":"…"}` 回应。
  error code：`unsupportedVersion|badRequest|unknownRequest|notFound|
  notRunning|failed`（未知 code 归一 `failed`；另可带 `versionGate`）。
- 未知 `type`（带 id）→ `unknownRequest` 错误，不断连；已知 type 但
  字段非法 → `badRequest` 并指出字段；非 JSON / 非对象 / 缺 type /
  缺 id → `badRequest`（id 能读则回带）。未知字段一律忽略，
  未知枚举值保留原样并提供 `effective()` 回退——协议靠“加字段不升版”
  演进，`VERSION` 至今为 1。
- host 主动推送（无 id）：`overview`、`status`、`feedAppended`、
  `snapshot`、`output`、`resized`、`closed`、`clipboard`、`closing`，
  以及 `pong{id}` 回应 `ping{id}`。未知推送类型 client 应忽略。
- 并发上限（host 适配器）：actions 8、overview 8、feed/follow 8、
  mission 写（answer/post）8、终端 worker 4；超限回 `failed`
  “Too many … pending.”。ping 只保留最新一个，不占队列。

### 8.3 Overview 与状态推送

- `{"type":"overview","id":N}` → `result` 为 Overview 对象；
  此后 host 在状态变化时主动推 `{"type":"overview", …同结构…}`
  （全量快照，非增量；推送可被更新的 overview/status 覆盖合并）。
- Overview 结构（`companion/overview.rs`）：
  `projects[{id,name}]`、`tabs[{id,project,name,pinned,panes(分屏树),shells[]}]`、
  `missions[{id,project,title,crew,state,pinned,members[{handle,session,lead}],
  asks[{question,from,prompt,choices}],shells[],linkedChat?,phase?,cwd?,
  checkout?,removedHandles?}]`、
  `sessions{<id>:{kind:chat|agent|shell,title,runtime,roleHandle?,model?,
  effort?,cwd,status,reason,unread,…}}`、
  可选 `sidebar[{kind:project|tab|mission,id,parent,position,pinnedPosition}]`
  与 `terminalPalette{background,foreground,cursor,cursorAccent,selection,ansi[16]}`
  （host 终端配色，供 viewer 同步背景）。带 `?` 的字段为后加，老 host 可缺省。
- 单会话状态变化另推 `{"type":"status","session":"…","status":"needsYou|working|idle|starting|stopped|error","reason":"approval|answer|unknown"|null,"unread":bool}`。
- mission feed：`feed{mission,before,limit}` 分页拉取，
  `follow/unfollow{mission}` 订阅后收 `feedAppended{mission,entries[]}`；
  `answer{mission,question,text}` 回答 ask，
  `post{mission,to[],text}` 给成员发消息。

### 8.4 终端 attach / input / resize

- `attach{id,session,cols,rows,cellWidth?,cellHeight?,control,history,resume?}`：
  `control` 为 `"take"`（接管尺寸）或 `"ifFree"`（无人控制才接管，
  未知值按 ifFree）；尺寸 clamp 到 cols 20–512、rows 8–256；
  `history` 为回滚行数，null 时默认 1000。
  成功后 host 推 `snapshot{session,seq,cols,rows,cellWidth,cellHeight,data,more,precedingChar,unfinishedLen}`
  （data 分片 ≤32 KiB，`more=true` 表示还有后续片），随后
  `resized{session,seq,cols,rows,cellWidth,cellHeight,controller}`
  告知当前尺寸与控制者，之后 `output{session,seq,data}` 增量输出
  （seq 单调递增）。attach 的 `result` 通常为 `{}`，
  resume 成功时为 `{"resumed":true}`。
- `resume`（terminalResume）：channel 断开后 host 把终端流 park 在
  linger 区 60 s、缓冲 256 KiB；client 重连后 attach 带
  `resume=<上次已应用的 seq>`，host 能续上则只补发缺口输出
  （result `resumed:true`），否则回完整 snapshot。仅同设备
  （指纹一致）、同会话可 resume；撤销设备/全部路由关闭时 linger 清空。
- `input{id,session,data:base64}`：原始终端字节。必须先 attach
  该会话，否则 `failed` “Attach the terminal before sending input.”。
  host 侧对输入做分类（paste/回车/文本/导航）以驱动 unread 等状态，
  但字节本身原样进 PTY。
- `viewport{id,session,cols,rows,cellWidth?,cellHeight?}`：报告本端
  视口尺寸（不夺权）；`takeControl{同字段}`：夺取尺寸控制权。
  两者都要求已 attach。尺寸变化广播 `resized`，
  `controller` 为 `{"kind":"you"|"desktop"|"browser","name"?}` /
  `{"kind":"none"}`（未知 kind 按 none）。同一终端同时只有一个
  controller；桌面端与远程端互斥接管正是靠这条。
- `detach{id,session}`：解除 attach（释放控制权若持有）。
  会话结束推 `closed{session,reason:"exited|stopped|archived|unknown"}`。
- `clipboard{session,target:"clipboard"|"selection",text,offset,more}`：
  终端内程序 OSC 52 写剪贴板的分片推送。
- `closing{reason:"paused"|"routeDisabled"}`：host 主动关 channel 前
  的通知（见 §5.2）；关机/睡眠/注销/裸断不发此通知。

### 8.5 Actions（对 host 的写操作）

除 §8.3/8.4 的专用消息外，其余操作都是 action 请求
（`companion/actions.rs: ActionRequest`，`type` 即下表名称，
均带 `id`，result 为操作相关 JSON，如新建对象 id、catalog、usage）：

| 组 | type |
| --- | --- |
| 查询 | `catalog`、`usage{popover}`、`folders{path}`、`role{role}`、`crew{crew}`、`runtimeTask{runtime}`、`runtimeTaskStart{runtime}` |
| 会话 | `startChat{role?,runtime?,model?,effort?,speed?,project?,cwd?,cols,rows}`、`startShell{project?,cwd?,cols,rows}`、`stop/markViewed/close{session}`、`resume/restart{session,cols,rows}`、`fork{session,title?,cols,rows}` |
| 组织 | `rename{target,name}`、`archive{target,withMissions?}`、`layout{target,project,name,panes,shells}`、`pin{target,pinned}`、`move{target,project,order}`、`reorderPinned{order}`（target = `{kind:session|tab|mission|project,id}`） |
| 项目 | `createProject{name,path?}`、`updateProject{project,name?,path??}`、`deleteProject{project,force,keepMembers?}` |
| Role/Crew | `createRole/updateRole/deleteRole`、`createCrew/updateCrew/deleteCrew`、`addSlot/updateSlot/removeSlot/reorderSlots` |
| Mission | `startMission{crew,project?,title,goal?,cwd?,cols,rows}`、`stopMission/resumeMission{mission,…}`、`linkMission{mission,session}`、`unlinkMission{mission}`、`addMissionRole{mission,role,…}`、`removeMissionRole{mission,handle}` |

注意 `startShell` 没有 shell/command/args 字段——远程也只能开 host
默认 shell（与本地协议同一限制）。action 在 host 上以与本地 UI 相同
的权限执行：**配对即全权**，companion 层没有只读/分级授权。

## 9. Host 侧与 Client 侧分工

同一个 `runnerd` 同时扮演两边，代码路径完全分开：

| | Host 侧 | Client 侧 |
| --- | --- | --- |
| 入口 | `remote/mod.rs`（状态机+relay socket）、`remote/channels.rs`（channel 池） | `remote/client/mod.rs`（目录/配对）、`remote/client/route.rs`（路由会话） |
| hub 关系 | enrollment 后常驻 `/relay/host`；直连 listener 独立于登录状态 | 用本机 credential 调 `ListAccountHosts` + `/relay/client`；纯直连可无账号 |
| 密钥 | 单一 identity key + PIN；信任表存 client 公钥 | 每 host 一把 client key + pin 的 host 公钥 |
| companion 角色 | `companion::Adapter` 执行请求、推 overview/输出 | 发 hello/overview/attach/input，消费推送，维护终端 seq/resume |
| 并发 | ≤16 channel/池，每 channel 独立任务与流控 | 每 host 一条活跃路由（竞速/探测时短暂多条） |

client 侧会话要点（`remote/client/route.rs`）：请求 id 本地递增；
overview/attach 30 s 超时；路由空闲 15 s 无帧判定死亡，刷新时发
WebSocket ping（或 companion `ping`，若 host 广告）3 s 探活；
断线自动重连并重发 overview、重 attach 打开的终端（带 resume）。
这些是官方 client 的行为，第三方 client 可不同，但 host 侧只保证
§8 的契约。

## 10. installationProofV1 —— 本地快照中不存在【未核实】

任务要求覆盖的 `installationProofV1` 在本地克隆
（HEAD `80920b6`，2026-12-14）的全部源码、文档与 fixtures 中
**无任何出现**（已全文检索 `installationProof` / `installation_proof`）。
因此本节只能记录事实边界，不臆测其字段与用途：

- 该快照的 enrollment 请求只有 `{host, hostKey}`（§3.2），
  hub 鉴权只有 Bearer credential，channel 握手只有 §6 的
  Noise/CPace——没有“安装证明”一类的额外字段或签名步骤。
- 若上游在快照之后引入了 installationProofV1（例如在
  StartEnrollment 或 relay upgrade 时附带对某挑战的签名），
  其 wire 形状、签发/验证方、与 credential/identity key 的绑定关系，
  都需要更新克隆后重新核对；在核对之前，runner-qt 委托模式不受影响
  （凭据与证明都归本地 `runnerd`，qt 不接触）。
- 【推断】从命名看它可能用于证明“请求来自真实安装的 Runner”
  以限制 credential 被拷贝到别处冒用；但这纯属字面推测，
  不得作为实现依据。

## 11. 速查：常量与上限

| 项 | 值 | 出处 |
| --- | --- | --- |
| 默认 origin | `https://runner.yeelinks.com.cn` | `remote/mod.rs` |
| relay 子协议 | host `runner-relay.v1` / client `runner-client.v1` | `remote/mod.rs`、`transport.rs` |
| RPC 超时 / 响应上限 | 15 s / 128 KiB | `transport.rs` |
| control 文本上限 | 64 KiB | `remote/mod.rs: MAX_CONTROL_SIZE` |
| channel frame 上限 | 65,536 B（relay host 侧 +4 B 前缀） | `channel/mod.rs: MAX_FRAME` |
| companion 消息上限 | 1 MiB；终端分片 32 KiB | `companion/mod.rs` |
| records credit | 初始 512 KiB，归还阈值 64 KiB，在途上限 768 KiB | `channel/mod.rs` |
| host channel 上限 | 16 / 池（relay、直连各一池） | `channels.rs: MAX_CHANNELS` |
| 握手+hello 时限 | 30 s（直连 WS upgrade 本身 10 s） | `channels.rs`、`direct_listener.rs` |
| presence 心跳 | 空闲 10 s Ping，5 s 无帧判死，probe 3 s | `machine.rs` |
| 目录缓存 | 5 s（429 时 60 s） | `client/mod.rs: computers` |
| 直连默认端口 | 41920 | `remote/pairing_uri.rs: DEFAULT_DIRECT_PORT` |
| 直连拨号超时 | LAN 2 s / Tailscale 3 s，relay head-start 500 ms | `client/route.rs` |
| PIN | 6 位数字，5 次失败锁定 | `remote/mod.rs`、`trust.rs` |
| 配对窗口 | TTL 300 s，secret 16 B，5 次失败烧毁，成功一次消费 | `pairing_window.rs` |
| linger resume | park 60 s，缓冲 256 KiB | `companion/linger.rs` |
