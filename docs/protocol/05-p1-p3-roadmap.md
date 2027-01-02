# 05 · P1–P3 路线图（host/companion → client → 身份接管/退役官方）

> 范围：P0（04 号文档，自有本机 daemon + ConPTY）之后的三个阶段。
> - **P1 host/companion**：自有 daemon 能被远程 client 访问（先直连、后 relay），
>   说 companion v1，对外呈现本机 own 会话。
> - **P2 client**：runner-qt 自己做 hub/companion client，访问其他 host，
>   不再经本地官方 `runnerd` 委托（delegate）。
> - **P3 identity takeover / retire official**：把本机在账号中的身份、配对信任与
>   日常使用从官方 Runner 切到自有 daemon，并退役官方 app/`runnerd`。
>
> 本文是路线图与验收门槛，不是实施计划细节，更不是开工授权。尤其 P2/P3 与
> 现行裁定冲突（见 §1.3），须 boss 重新裁定后才能动工。
>
> **状态更新（2027-01-02）**：P1/P2 代码已在树内
> （`core/src/companion_host.rs`、`companion_client.rs`、`own_host.rs`、
> `own_remote.rs`，daemon 托管 companion client、pipe 命令
> `setRemoteBackend`），但**互操作/真机验收尚未完成**，本文的退出
> 门槛（§3.5/§4.6）不变。两机 + Runner15 的可执行清单与自动化脚本
> 见 06 号文档与 `scripts/p2-interop-test.ps1`；enrollment UI 为
> 独立工作线。已知缺口（own host 无 feed/fork/terminalResume、
> catalog 仅 preset runtimes、controller 不含本地 GUI 等）以 06 §0 为准，
> 验收结论在真机跑完前一律标未验证。
> 依据：01–04 号文档（上游快照 `80920b65…`，2026-12-14，workspace 0.21.4）
> 与当前 runner-qt 代码（core 0.23.59）的静态对照审计，2027-01-01。
> 本次审计未运行代码、未做真机验证；凡标 **未查证** 者不得作为实现依据。

## 0. 结论先行

1. **三阶段是三件不同的事，不要合并估算。** P1 是服务端（Noise/CPace 授权、
   companion adapter、controller 仲裁）；P2 是客户端（hub 目录、路由竞速、
   per-host 密钥、companion client 状态机）；P3 是身份与数据迁移（enrollment、
   配对信任、账号目录、回滚），代码量最小、不可逆性最高。
2. **P1/P2 都卡在同一个前置决策：加密与网络依赖。** 当前 `Cargo.lock`
   共 26 个包（serde/serde_json/base64/windows-sys 等），没有 Noise、X25519、
   ChaCha20-Poly1305、CPace/ristretto255、WebSocket、TLS、HTTP client 中任何
   一个（04 §6 已核 ConPTY 侧；本次复核 lock 全表）。手写这些原语不可接受；
   引入新 crate 又与 exe 瘦身、离线可复现构建的既有取向冲突。**依赖选型
   （crate 清单、版本、审计、体积增量）是 P1 的第 0 步，须 boss 放行。**
3. **P1 必须用全新自有身份，不得碰官方身份。** 自有 daemon 生成自己的
   host identity key、自己的信任表、自己的数据目录；relay 上线也以
   「账号里的另一台电脑」enroll。读官方 secret store（Credential Manager /
   app-data）是 P3 的议题，且本文推荐 P3 也不读（见 §5.2 干净重 enroll 路线）。
4. **P2 与现行 delegate-only 裁定正面冲突。** boss 2026-12-29 裁定
   「companion 下线，只保留委托模式」：qt 不持有 hub 凭据、不 enroll、
   不配对、hub 只见官方设备（`core/src/lib.rs` 头注释、
   `core/src/local.rs` allowlist）。P2 本质上是恢复 companion client 身份，
   只是实现换成自研。没有 boss 新裁定，P2 只能停留在本文档。
5. **P0 的降级面决定 P1 的诚实上限。** P0 无状态观测（working/needsYou/
   unread）、无 mission/project/archived/fork、快照是 VT ring 回放、
   会话元数据不落盘（04 §3.2）。P1 对外广告的 companion `features`
   必须与实际能力一致（02 §8.1：client 按广告降级）；把 P0 会话包装成
   「完整 Runner host」会让官方 client / Runner15 做出错误假设
   （如按 status 通知、按 archive 语义删会话）。
6. **P3 的推荐路线是干净重 enroll + 重新配对，不是提取官方密钥。**
   理由见 §5.2：credential 与 identity 私钥在官方 secret store，
   提取即复制身份，双活会触发 hub `InUseElsewhere`（02 §3.2），
   且 `installationProofV1` 在当前上游的形态未查证（02 §10 只证明
   2026-12-14 快照中不存在），复制 credential 可能直接被 hub 拒绝。

## 1. 前提、边界与裁定冲突

### 1.1 P0 是硬前置，且有未决项

P1 的 host 呈现的是 P0 daemon 的会话；P0 未验收（04 §8 真机项：
pi shim 形态、`cmd /k init.bat`、GUI 重开 reattach、进程树残留、
exe 更新锁文件）之前，P1 无从验收。04 §9 四个待裁定项（默认 shell
映射、status 降级、开关位置、model/effort 忽略）中，status 降级
直接决定 P1 overview 的 `status` 字段可信度，须在 P1 设计前定案。

### 1.2 术语（沿用 02 §1、§3.1，不要混）

| 名称 | 是什么 | P1 | P2 | P3 |
|---|---|---|---|---|
| host identity key | X25519 静态密钥对，指纹即电脑稳定 ID | 自有 daemon 新生成 | pin 对端公钥 | 换新指纹或（不推荐）导入旧钥 |
| enrollment credential | `rhc_…`，hub Bearer 鉴权 | 自有 daemon 自己的（P1b） | 本机自己的（同一把） | 旧 credential 注销/移除 |
| client key（每 host 一把） | client 对某 host 的 Noise 静态身份 | —（信任表存对端公钥） | qt 新生成、按指纹索引 | 全部重新配对或导入 |
| 配对秘密 | 6 位 PIN / 一次性 link secret | host 侧设置/开窗 | client 侧输入 | 迁移期逐台重配 |
| installationProofV1 | **未查证**（02 §10） | 若 hub 现要求，enroll 时须满足 | 同左 | 复制 credential 路线的主要未知数 |

### 1.3 与现行裁定的关系（开工前逐项确认）

- **delegate-only（2026-12-29）**：P1 让自有 daemon 成为可被访问的 host，
  不改变 qt 的 client 身份，与裁定不冲突，但「hub 只见官方设备」会被
  P1b 打破（账号里多一台电脑）——须 boss 知情同意。
- **P2 恢复 client 身份**：与裁定直接冲突，须新裁定明确推翻范围
  （是否允许 qt enroll、持有 credential、开配对窗口、直连拨号）。
- **自定义 agent/终端只走原生支持、不绕行（2026-12-24）**：P0/P1 后
  `cmd /k init.bat` 是自有 daemon 的原生能力，不再是绕行；但 P2 访问
  官方 host 时 `startShell` 仍无 command/args（02 §8.5），远程自定义
  终端依然做不到，UI 不得暗示可以。
- **hub 通信尽可能少、不超出 desktop 请求范围**：P2 的目录轮询、
  presence、路由探测须以官方 client 行为为上限（02 §4.2、§5.2、§9），
  不得自加高频轮询或保活。
- **issue-only / 提 issue 须同意**：P1–P3 若发现上游协议问题，
  仍按此规则，不因自研而例外。

### 1.4 全局非目标

- 不做自有 hub 服务端。relay/账号仍用官方 hub（origin 可配置，
  02 §2）；自建 hub 是另一个项目，不在本路线图。
- 不兼容 mission/crew/role 的写操作，除非单独立项。P1 不广告、
  P2 不发送 `createCrew` 等 features（02 §8.5 表中 mission/role/crew 组）。
- 不支持非 Windows host（与 P0 一致）；P2 client 本身仍是 Windows qt，
  但对端 host 可以是 boss 的其他机器（其 OS 未查证，见 §7）。
- 不承诺与未来上游协议版本兼容。companion `VERSION=1`、features
  加字段不升版（02 §8.1–8.2）是当前契约；上游升版时逐项复核。

## 2. 阶段总览与依赖

```text
P0 own daemon (本机 PTY, GUI 本机节点)
 └─ P1a host 直连 (LAN/Tailscale listener + Noise/CPace + companion server)
     └─ P1b host relay (自有 enrollment + /relay/host presence)
         └─ P2 client (目录/路由/companion client; 可与 P1b 并行开发,
         │             但验收需要至少一台可控 host: P1 的自有 daemon
         │             或官方 host)
             └─ P3 身份接管 (重 enroll/重配对/数据迁移/退役官方, 可回滚切over)
```

- P1a 不需要 hub 账号，验收可在局域网/回环完成，是风险最低的切入点。
- P1b 与 P2 都需要真实 hub 账号与 boss 在网页批准 enrollment（§7）。
- P3 依赖 P1+P2 全部验收通过并经过一段双跑观察期；P3 不是
  「P2 做完顺手切」，而是独立的迁移项目。

每阶段统一格式：目标 / 交付 / 明确不做 / 验收测试（单元、集成、
互操作、真机）/ 退出门槛。验收中「CI 绿」不等于完成——GUI/真机项
按既有纪律标「待 boss 真机验」。

## 3. P1 · Host / Companion（自有 daemon 可被远程访问）

### 3.1 目标

自有 daemon 在 P0 本机会话之上，增加一层与官方 host 同契约的
远程访问：已配对 client 能经直连（P1a）或 relay（P1b）连入，
看 overview、attach 终端、输入、接管尺寸、新建 pi/cmd/自定义终端、
stop/resume/close。本地 GUI 与远程 client 同时 attach 同一会话时，
controller 仲裁与官方语义一致（03 §4）。

### 3.2 交付清单

**P1-0 依赖与密码学选型（先于一切代码）**

- 选定并锁定：Noise 实现（IK + XXpsk3，`Noise_IK_25519_ChaChaPoly_SHA256`
  与 `Noise_XXpsk3_25519_ChaChaPoly_SHA256`，02 §6.2–6.3）、
  CPace ristretto255（02 §6.2）、X25519/ChaCha20-Poly1305/SHA-256/512、
  WebSocket（client+server）、TLS（relay wss 与 hub RPC https）、
  HTTP client（enrollment RPC）。逐项给出 crate、版本、许可证、
  维护状态、exe 体积增量、离线构建影响；boss 放行后才引入。
- 用上游测试向量验证选型：`channel/vectors/{channel,cpace-b3}.json`
  与 `companion/fixtures/*.json`（02 §0 源码地图）。向量不在本仓库，
  需从上游 clone 取（只读引用，不 vendoring 上游代码——许可证未查证，
  引入前确认）。
- 明确拒绝手写 Noise/CPace/ChaCha。唯一允许手写的是帧/record
  编解码与状态机（02 §6.1、§6.4 有完整规格）。

**P1a 直连 host**

- 身份与信任存储（自有数据目录，与官方 `com.wycstudios.runner`
  完全分离）：host identity key + PIN 存 Windows Credential Manager
  （命名空间自有，如 `syrr.RunnerQt.daemon`；02 §7 是官方的存法，
  自有实现须独立命名，绝不读写官方条目）；信任表 JSON 原子写
  （tempfile+fsync+rename）、损坏保留 `.bad`、secret 文件损坏
  绝不覆盖重建（02 §3.2 步骤 1 的教训：指纹变化 = 全部配对失效）。
- 配对：PIN 模式仅 relay（02 §6.2 表）——**P1a 直连只有 link 模式**：
  配对窗口 TTL 300 s、16 B 一次性 secret、成功一次消费、
  5 次失败烧毁窗口；链接格式 `runner://pair?v=1&fp=…&k=…`
  与官方一致，使 Runner15/官方 client 能扫。PIN 设置与锁定
  （5 次 `pinLocked`、host 本地解锁）随 P1b 一并做，但数据结构 P1a 就定。
- 直连 listener：默认关，设置页显式开启；只 bind 过滤后的具体地址、
  永不 `0.0.0.0/::`；LAN 只收私有 IPv4 并排除虚拟网卡前缀，
  Tailscale 只收 `100.64/10` 与 `fd7a:115c:a1e0::/48`（02 §5.2）。
  默认端口与官方同为 41920 会与官方 daemon 冲突——**自有 daemon
  必须用不同默认端口**（具体值设计时定，并写入 welcome/pair 链接的
  `p=` 参数）；这是与官方同机双跑的硬约束，01/02 未提，属本路线图新增。
- WS upgrade 门禁：path 恰为 `/runner/v1/channel`、拒绝带 `Origin`
  头、每 IP 连接/未完成握手上限、握手 10 s 超时、空闲 Ping/Pong
  判死（02 §5.2 数值照搬）。
- Channel 层：kind 帧表与 reject 原因全集（02 §6.1）、握手+hello
  总时限 30 s、records 信用流控（初始 512 KiB、归还阈值 64 KiB、
  在途上限 768 KiB、pacing 128 KiB/500 ms，02 §6.4）、
  companion 消息 ≤1 MiB、终端分片 ≤32 KiB、channel 上限 16/池。
- Companion server（诚实子集）：`hello/welcome`（版本协商、
  features 只广告真支持的）、`overview` + 状态推送、`attach/input/
  viewport/takeControl/detach`、`ping/pong`、`catalog`、
  actions 子集 `startChat/startShell/stop/resume/close/rename?/
  markViewed`（rename 是否支持取决于 P0 会话模型，见 §3.3）。
  未知 type 回 `unknownRequest` 不断连；字段非法回 `badRequest`
  （02 §8.2）。并发上限照 02 §8.2（actions/overview/feed 各 8、
  终端 worker 4；无 feed 时该项不适用）。
- 终端语义对齐 02 §8.4 + 03 §3–4：attach 尺寸 clamp
  （cols 20–512、rows 8–256）、snapshot 分片 + `resized` 广播
  controller、`output` seq 单调、input 必须先 attach、
  controller 单一拥有者（本地 GUI = desktop 组、远程 = browser
  channel）、detach 释放控制、`closed{reason}`、`clipboard`
  （OSC 52）若 P0 未做则不广告相关行为、linger resume
  （park 60 s、缓冲 256 KiB、同设备同会话、撤销即清空）
  与 `terminalResume` feature 的广告条件绑定。
- 快照质量：P0 的 VT ring 回放对远程 attach 同样花屏（04 §7.2）。
  P1a 验收前须二选一并明示：(a) daemon 内嵌 libghostty-vt 做真
  VT 快照（04 §3.6 的 P1 方向，牵动 core 链接与 `cargo test`），
  或 (b) 接受 ring 回放 + attach 时 resize 重绘，并在设置页/
  文档写明 alt-screen 会话远程画面可能错位。推荐 (a) 在 P1a 内做，
  否则 P2/P3 的每一次远程验收都在花屏噪声上进行。
- 状态呈现：overview `sessions[].status` 只能给 P0 有把握的值
  （starting/idle/stopped/error）；无 working/needsYou 观测时
  不得伪造。unread 恒 false、`markViewed` no-op ack（与 04 §3.2 一致）。
  若 P1 期间做输出静默启发式，须单独评估误报对远程通知的污染，
  不默认开启。
- 本地 GUI 侧：设置页 host 区（直连开关、端口、配对窗口/二维码、
  已配对设备列表与撤销、PIN 设置）；撤销设备立即断其 channel
  并清 linger（02 §8.4）。以上是管理面，只在本地 GUI，不经 companion。

**P1b Relay host（自有 enrollment）**

- Enrollment 状态机照 02 §3.2：`StartEnrollment{host,hostKey}` →
  展示 userCode/verificationUri → 按 interval 轮询 →
  APPROVED 后校验 credential 格式、relayUrl 同源、hostId、
  account、claimExpiresAt，任一不合停为需更新；确认账号步骤；
  首次 relay welcome 且 hostId 一致才 `activated`。
  RPC 约束照 02 §2.1（15 s 超时、不跟随重定向、响应 ≤128 KiB、
  错误 code 归一）。
- Presence：`/relay/host` 常驻 + control `hello/welcome/
  channelOpen/channelClosed/closeChannel`（02 §2.2）；
  心跳/探活/睡眠语义照 02 §4.1（空闲 10 s Ping、5 s 判死、
  网络变化 probe 3 s、睡眠关 relay 唤醒重连）。
- 重连/停机语义照 02 §3.2 末段：upgrade 400/403/401/429、
  relay close 4001/4003/1012、退避 full jitter、Pause 只断 relay、
  Logout 删本地 credential + `SignOutHost`、ResetIdentity 换钥
  并清空信任表。**Logout/Reset 只作用于自有身份**，UI 文案须与
  官方 Runner 的同名操作明确区分，防 boss 误操作官方账号。
- PIN 配对（仅 relay）在此阶段启用：CPace + XXpsk3、prologue
  `runner-pair-v1` 与 link 的 `runner-pair-link-v1` 域分离、
  绝不交叉尝试（02 §6.2）。
- welcome 中附带直连端点（lan/tailscale）供 client 学习（02 §5.2），
  端点变化时更新；不附带则 client 只能靠配对链接/手填。

### 3.3 明确不做（P1）

- mission/crew/role/project 的读写与 feed/answer/post；
  overview 中 `missions` 为空、`projects` 为空或仅合成占位，
  features 不广告对应项。官方 client 连入时 mission 区为空是
  预期降级，须在验收记录中明示而非当 bug。
- fork/archive/unarchive：P0 无此语义（04 §3.5 返回 error）。
  companion 侧同样不广告 `fork/archive`；client 发来回
  `unknownRequest` 或 `failed` 并说明，绝不把 archive 假装成 close
  （当前 delegate 代码对远程 deleteArchived 的克制同理，
  `core/src/local.rs` handle_delegate_cmd）。
- 读/写官方数据目录、secret store、DB；与官方 daemon 共享会话。
  同机双跑时 own 会话与官方会话互不可见（04 §3.2），P1 不改变这点。
- 多用户/分级授权：配对即全权（02 §8.5），P1 不发明只读模式；
  设置页须写明「配对的设备可新建会话并执行任意命令」。

### 3.4 验收测试（P1）

单元（CI，Linux 可跑部分 + Windows）：
- Noise IK/XXpsk3 与 CPace 对上游测试向量逐字节通过；
  错误秘密、错误指纹、prologue 交叉（PIN opener 走 link 域等）
  全部 reject 且不落盘信任。
- records 流控：信用耗尽时发送阻塞/排队有界、credit 归还合并、
  超 1 MiB 消息断 channel、慢 client 不拖垮其他 channel（pacing）。
- companion 编解码：fixtures 形状 round-trip；未知 type/字段、
  缺 id、非 JSON 的错误码与 02 §8.2 一致；features 广告与
  实际 handler 一一对应（写一条自动校验，防广告漂移）。
- 信任表/配对窗口：TTL、一次消费、5 次烧毁/锁定、撤销即断连、
  损坏文件保留 `.bad` 且 secret 损坏不重建身份。
- controller 仲裁矩阵：本地/远程/无人三态 × resize/viewport/
  takeControl/detach 的结果与 03 §4.2 一致（含「无人时 viewport
  不自动夺权、须显式 take」）。

集成（进程内假 client，不依赖 hub）：
- 直连全流程：开窗配对 → IK 复连 → hello/welcome → overview →
  attach snapshot+output → input 回显 → resize 广播 →
  断线 60 s 内 resume 补缺口、超窗回完整 snapshot。
- 并发：16 channel 上限与 `reject(busy)`；同会话双 attach
  输入门控（非 controller 输入被拒且有明确错误）；输出洪流下
  overview 请求不饿死。
- 安全负例：未配对 IK → `unknownDevice`；直连发 PIN opener →
  `badHandshake` 且不碰 CPace 计数；带 Origin 的 upgrade 零字节断开；
  非私有地址 bind 被拒；端口被官方 daemon 占用时报错不抢占。

互操作（真 client，至少其一，理想两者）：
- Runner15（iOS 15）扫码/链接配对自有 daemon，看 overview、
  attach pi 会话、输入、接管尺寸、断线重连。
- 官方 Runner（桌面或 iOS）以 client 身份连入自有 daemon
  （直连或 relay），同上；记录其对空 missions/降级 status 的表现。

真机（boss 机器，CI 不能替代，见 §7）：
- LAN 与 Tailscale 各一次真实配对+attach；睡眠/唤醒后 presence
  与 channel 恢复；防火墙弹窗与端口占用提示可理解。
- P1b：boss 网页批准 enrollment 后账号目录出现自有电脑、
  relay attach 成功；Pause/Logout/重新 enroll 指纹不变；
  与官方 daemon 同机双跑互不干扰（端口、pipe、数据目录）。

### 3.5 退出门槛（P1）

P1a：单元+集成全绿，至少一个真 client 互操作通过，boss 真机
直连验收通过。P1b：在此之上 hub enrollment/relay 真机通过，
且设置页明确区分自有/官方身份。任一门槛未过，P2 只能用假 host
开发，不得宣称「已可替代 delegate」。

## 4. P2 · Client（qt 自行访问远程 host）

### 4.1 目标

runner-qt 不再经本地官方 `runnerd` 的 `remote_*` allowlist 访问
远程节点，而是自己完成：hub 目录、relay/直连路由、配对、
companion client。本地节点仍是 P0 own daemon（或过渡期官方本机，
见 §4.4 双轨）。完成后官方 `runnerd` 在本机只剩 P3 迁移对象，
不再是远程访问的必经之路。

**前置裁定**：boss 明确推翻/修订 delegate-only（§1.3），
并确认 qt 持有 credential 与 client keys 的存储方式。

### 4.2 交付清单

- 身份复用 P1 的自有身份：同一 host identity + credential
  既作 host（P1b）也作 client 列目录/连别人（02 §2.1：
  无单独 client 登录凭据）。若 boss 只批 P2 不批 P1b，
  仍须 enroll 才能用 relay/目录；纯直连 client 可无账号，
  但配对仍产生 client keys——裁定须覆盖这点。
- Hub 目录：`ListAccountHosts` 拉取、指纹校验与 id 改写、
  剥离 hub 下发的本地字段（防伪造直连地址，02 §4.2）、
  5 s 缓存（429 时 60 s）、同指纹多行合并与 alias、
  与本地目录（`remote-computers.json` 等价物，自有目录）合并、
  self 行识别与去重（本机 own 节点不重复出现为远程节点；
  当前 delegate 的 self 去重逻辑 `orderedHosts/hostIsLocalDuplicate`
  须在新目录下复核，04 §7.9）。
- 路由：relay（`/relay/client?host=<relayHostId>`、子协议
  `runner-client.v1`、close code 映射 4401/4404/4409/4426/4429，
  02 §2.2）与直连竞速（LAN 2 s、Tailscale 3 s、relay 500 ms
  head-start、后台探测更高优先级路由并 linger 切换，02 §5.2）。
  路由优先级全局+每机覆盖、至少保留一条。
- 配对 client：PIN（仅 relay）与 link（任意路由）两模式、
  CPace+XXpsk3、核对 host 指纹后且第一帧 Data 解密成功才落盘
  client key（02 §6.2）；`unknownDevice` 分路由处理
  （relay 报错保留配对、直连跳过该路由不删 key，02 §6.3）。
- Companion client 状态机：hello（`client` 标识取值须定：
  冒充 `"runner"` 会让 host 信任表显示为 computer 且可能影响
  对端行为判断；自报如 `"runner-qt"` 则归 `unknown` kind，
  02 §8.1——须 boss 定，默认诚实自报）、welcome/features 降级、
  overview 全量快照与 status 推送、attach seq/resume、
  请求 id 与超时（overview/attach 30 s，02 §9）、未知推送忽略、
  `closing{paused|routeDisabled}` 切路由、断线自动重连并重发
  overview+重 attach（带 resume）。
- UI 接入：host 标识仍以指纹为键（与现 delegate 的 `Computer.id`
  一致，tab 恢复/tab prefs 不失效）；picker 的 host catalog
  改走 companion `catalog`（现 delegate 路径 `fetchCatalog` 的
  等价物）；通知去重——双轨期同一 host 经 delegate 与自有 client
  两条路到达时，只呈现一份（见 §4.4）。
- 账户/连接管理 UI：enrollment 状态、账号、Pause/Logout、
  直连开关与端点手填、每机路由策略、已配对 host 与撤销
  （撤销 = 删本地 client key；host 侧信任仍在，须说明）。
  这是把现「请在官方 Runner 中管理」的一批入口搬回 qt，
  文案与官方区分（自有身份）。

### 4.3 明确不做（P2）

- mission feed/answer/post、crew/role 编辑：与现 UI 范围一致
  （members/asks 只可见）。companion 层即使收到 feed 推送也忽略。
- 对官方 host 的自定义终端 command/args（协议无此字段，02 §8.5）；
  远程 `cmd /k init.bat` 只对 P1 自有 host 成立（且须 P1 扩展
  startShell 语义——那是自有协议扩展，官方 client 不认识，
  features 广告须用自有 feature 名，不得冒充官方 `startShell`
  语义。是否做此扩展单独裁定）。
- 绕过 host 配对信任的任何捷径（如借用官方 client keys）：
  qt 的 client key 与官方 runnerd 的 client key 是两把，
  每台 host 都要为 qt 单独配对一次。这是 P2 的固有成本，
  验收与迁移计划须按 host 台数计。

### 4.4 双轨过渡（delegate 与自有 client 并存）

- 后端开关按 host 粒度或全局二选一，默认 delegate，
  自有 client 显式开启；同一 host 同一时刻只走一条路，
  防双 overview/双通知/双 attach 抢 controller。
- 回退：一键切回 delegate 不丢 tab 布局（host 键同为指纹）；
  自有 client 的配对/目录保留但不连接。
- 双轨期官方 `runnerd` 仍需运行（delegate 路径），
  P2 完成不等于可退役官方——那是 P3。

### 4.5 验收测试（P2）

单元：目录合并/剥离/alias、close code 与 reject 映射、
路由竞速时序（假时钟）、features 降级矩阵、overview/status
到现有 UI 事件形状的映射与现 delegate 路径逐字段对比
（同一 fixture 两条路输出一致，差异逐条登记）。
集成（假 host = P1 daemon 或录制回放）：配对两模式、IK 复连、
attach/resume、路由切换 linger、hub 目录 429/超时/脏数据
（非法指纹整表失败，02 §4.2）、credential 失效（401）时
本机节点不受影响且错误文案指向自有身份而非官方登录。
互操作/真机（boss 机器与账号，§7）：至少一台官方 host
（如 HP/LENOVO，以 boss 实际机器为准）经 relay 与直连各连一次：
overview、pi attach/输入/接管、catalog 过滤、新建/停止/恢复、
断网重连、host 睡眠后 presence 变化；与 delegate 路径
同 host 对照，状态/通知不重复、不丢失。
安全负例：hub 下发伪造 lanEndpoint 被剥离；指纹不符的
PairReply 中止且不落盘；PIN 连错不触发 host 锁定计数之外的
额外尝试（不自动重试猜 PIN）。

### 4.6 退出门槛（P2）

boss 全部常用 host 均可经自有 client 到达且真机验收通过，
双轨回退演练一次成功。此后 delegate 路径进入「仅回退」状态，
为 P3 退役做准备；未过门槛前不得默认切自有 client。

## 5. P3 · 身份接管与退役官方

### 5.1 目标

本机在账号中只剩自有 daemon 一个身份；常用 client（手机、
其他电脑）都已配对自有 daemon；会话/预设/设置迁移完成；
官方 Runner app 与 `runnerd` 停止常驻（卸载与否 boss 定），
且有明确回滚路径。P3 的成功标准是「boss 日常不再打开官方
Runner，且一周内无回滚」，不是「官方文件已删除」。

### 5.2 两条路线与推荐

**路线 A（推荐）：干净重 enroll + 重新配对。**
自有 daemon 以 P1b 身份（新指纹）作为本机正式身份；
逐台 client 重新配对（PIN/link）；确认无误后在 hub 网页
移除旧官方 host、官方侧 Logout；官方数据目录与 secret store
原样保留一段观察期再处置。成本：每台 client 一次配对、
账号目录里新旧两行并存一段时间、旧会话不迁移（见 §5.3）。
收益：不碰官方密钥、无双活冲突、不受 installationProof 未知数影响。

**路线 B（不推荐，默认不做）：导入官方 identity/credential/
信任表/client keys。** 需读 Credential Manager 中官方条目与
app-data 文件（02 §7 清单），复制后自有 daemon 冒充同一电脑：
指纹不变、配对免重做，但——双活触发 `InUseElsewhere`（02 §3.2
close 4001）；credential 可能绑定安装证明（未查证，02 §10）；
官方更新/重装可能轮换或撤销；且「复制他人（官方）凭据」
的合规与账号风控风险无法在本仓库内评估。若 boss 仍要评估，
前置条件：上游当前 enrollment/relay 契约复核（含
installationProofV1 实际形态）、官方 daemon 完全停止后单活导入、
完整备份与回滚演练、boss 书面确认。未满足前不写导入代码。

### 5.3 数据与会话迁移清单

- 会话：官方 DB（`runner.db` sessions 表，03 §8）中的 direct/
  mission 会话、archived、pinned、title、last_cols/rows、
  resume_on_launch、agent_session_key。**默认不迁移 DB 行**：
  自有 daemon 的会话模型与官方不同（P0 无落盘，P1 后至多自有
  元数据落盘）；pi 原生会话文件在 `~/.pi/agent/sessions/…`
  由 pi 管理（03 §7.3），新会话能否 resume 旧 pi 对话取决于
  pi 侧 key 的传递方式——未查证，须在 boss 机器实测，
  不得承诺「历史会话无缝接续」。mission/crew 数据不迁移，
  官方侧保留只读至观察期结束。
- 预设与设置：qt 侧 QSettings（自定义 agent/终端、快捷键、
  tab prefs、主题）本就在 qt，P3 不动；官方 app 的设置
  （shell 选择、palette、runtime 启用/禁用）逐项人工对照搬，
  不写自动导入器（格式未查证且一次性）。
- Palette：官方 daemon 持久化的 terminal palette（03 §8）
  与 qt 主题同步的现行机制（`setLocalPalette` 写官方 daemon）
  在 P3 后改为自有 daemon 持有；远程 viewer 看到的配色
  切换时机须验收（02 §8.3 terminalPalette）。
- runner-term：现直连官方 pipe（README），P3 后须改连自有
  daemon（协议是 rq JSON 还是官方 wire，取决于 P0/P1 定型）
  或明示退役；不得留一个连不上却无说明的发布产物。
- 更新通道：qt 自更新与 daemon 同 exe 锁文件问题（04 §7.5）
  在 P3 后成为唯一更新路径，daemon 版本握手/停机升级流程
  须在退役官方前演练；ConPTY 伴随文件（conpty.dll/
  OpenConsole.exe）来源从「拷官方的」改为自有分发或 inbox，
  须定版（04 §6）。

### 5.4 切over 顺序（路线 A）

1. 双跑观察期：P1+P2 全量使用，官方仅作回退；记录问题清单，
   观察期长度 boss 定（建议至少覆盖一次 qt 更新与一次系统重启）。
2. 逐台 client 配对自有 daemon 并验收（手机优先：Runner15/
   官方 iOS 以 boss 实际使用为准）。
3. 停官方自启/常驻（不卸载、不删数据）；qt 默认后端切 own、
   delegate 路径关闭（保留开关作回滚）。
4. hub 网页移除旧 host 或官方 Logout（二选一，顺序与
   credential 失效影响先在 §7 项下确认）；账号目录只剩自有行。
5. 观察期后处置官方安装与数据（卸载、删 app-data、清
   Credential Manager 官方条目）——每项单独经 boss 确认，
   删除前列明范围（既有纪律：不可逆删除先确认）。
6. 代码收尾（独立提交、boss 确认后）：移除 delegate allowlist
   路径、runnerd 管理（probe/copy/download/restart）、
   账户页官方文案；README 更新定位。收尾前 delegate 代码
   是回滚资产，不得提前删。

### 5.5 验收测试（P3）

- 切over 演练（可回滚）：按 §5.4 1–3 步执行后回滚到官方，
  tab 布局、预设、配对状态无损；回滚耗时与步骤记录成文。
- 日常全流程真机：冷启动（官方不运行）→ qt 本机 pi/cmd/
  自定义终端 → 手机连入 attach/输入 → qt 连远程 host →
  睡眠/唤醒 → qt 更新（含 daemon 停机升级）→ 系统重启后
  会话恢复语义与明示一致（不承诺的恢复不得假装恢复）。
- 账号面：目录只剩自有 host、旧 credential 已失效
  （旧 daemon 即使启动也连不上 relay 或明确报错）、
  新 client 配对 PIN/link 两路可用、撤销设备生效。
- 残留检查：官方 pipe 无监听、自有 daemon 端口/pipe/数据目录
  唯一、Credential Manager 中自有/官方条目清单与预期一致
  （只查条目名，不读官方 secret 值）。

### 5.6 回滚触发（任一即回滚，不硬撑）

远程 client 连不上自有 host 且当场无法定位；pi 会话状态/
通知降级影响日常；更新后 daemon 起不来；hub 账号出现
异常（host 被移除、enrollment 被拒、风控提示）。回滚 =
恢复官方常驻 + qt 切回 delegate/official 后端；自有身份
保留不删，复盘后再定二次切over。

## 6. 风险登记（跨阶段）

| # | 风险 | 阶段 | 影响 | 缓解/门槛 |
|---|---|---|---|---|
| R1 | 密码学/网络依赖引入失控（体积、审计、离线构建、许可证） | P1-0 | exe 膨胀、构建不可复现 | 先选型后代码；体积增量设上限，超限回 boss 裁定 |
| R2 | 上游协议在快照后已变（installationProofV1、features、close code） | P1b/P2/P3 | enroll/relay 被拒、互操作失败 | 每阶段开工前更新上游 clone 复核 01/02 相关节；不凭 2026-12-14 快照写 hub 代码 |
| R3 | 配对即全权被低估（远程新建会话 = 任意命令执行） | P1 | 配对设备被盗即本机沦陷 | 设置页明示；撤销入口一键可达；PIN 锁定/窗口烧毁照 02 §6.2 不打折 |
| R4 | 与官方 daemon 同机冲突（端口 41920、pipe、数据目录、mcp sentinel） | P1 | 双跑互抢、会话串扰 | 自有端口/pipe/目录全分离；验收含双跑项 |
| R5 | status 降级被远程 client 放大（通知误报/漏报） | P1/P2 | 手机通知不可信 | 诚实 status；启发式单独评估；验收含通知对照 |
| R6 | 快照花屏（ring 回放）使远程画面不可用 | P1 | attach 体验差、误判协议 bug | P1a 内定真快照或明示降级（§3.2） |
| R7 | 每台 host/client 都要重新配对，台数与时间低估 | P2/P3 | 迁移拖长、半途双轨 | 先盘点 boss 机器/client 清单再排期（§7） |
| R8 | hub 账号风控/条款对第三方 client 的态度未查证 | P1b/P2/P3 | credential 被撤销、账号受限 | 不冒充官方 client 标识（§4.2）；enroll 前 boss 确认接受风险 |
| R9 | 双轨期双通知/双 attach 抢 controller | P2 | 状态闪烁、输入被拒 | 同 host 单路约束（§4.4）；验收含对照项 |
| R10 | 旧会话/pi 历史无法接续被误以为可迁移 | P3 | 数据「丢失」感、回滚 | §5.3 明示不迁移；pi resume 实测后再承诺 |
| R11 | exe 更新锁 daemon、Temp 运行、环境过期（04 §7.5–7.6）在退役官方后无兜底 | P3 | 更新失败、会话全灭 | P3 前演练更新/重启；设置页 daemon 重启逃生口保留 |
| R12 | 安全存储实现错误（secret 落明文、日志泄 PIN/credential） | P1/P2 | 身份被复制 | Credential Manager 存储；日志脱敏照 02 §3.1 `redact()` 思路；负例测试查日志无 secret |

## 7. 无 boss 机器 / 官方 hub 账号无法查证的事项

以下事项在当前 VM 与仓库内**无法验证**，每项标注卡住的阶段；
在 boss 提供机器/账号配合前，相关设计只能按 01–03 的快照规格写，
验收结论必须标「未查证」。

**boss 的 Windows 机器（本机）**
- pi 实际形态（.exe/.cmd/.ps1、`where pi` 结果）与 model 参数拼法
  ——卡 P0/P1 startChat（04 §7.1、§9.4）。
- `init.bat` 内容/编码（GBK/chcp）与 cwd 语义——卡 P0/P1 自定义终端。
- inbox ConPTY 与 pi TUI 兼容性、resize 重绘是否全量、
  IME/粘贴/Ctrl+C 在自有 PTY 下的表现——卡 P0/P1。
- 默认 shell 实际解析（pwsh/powershell/cmd）——卡 P0 映射裁定。
- 防火墙对自有 daemon listener 的弹窗/放行、端口占用实况——卡 P1a。
- Credential Manager 中官方条目清单（只看名）与自有条目写入
  权限——卡 P1/P3（不读官方 secret 值）。
- 睡眠/唤醒、锁屏、网络切换时 presence/channel 恢复——卡 P1b/P2。
- exe 更新时 daemon 锁文件、Temp 解压运行的真实表现——卡 P3。

**boss 的其他机器与 client**
- 远程 host 清单（台数、OS、官方 Runner 版本、在线习惯）——
  卡 P2 排期与配对工作量；HP 远程目录超时问题（本地 daemon/
  代理检测，boss 已裁定暂不修）在自有 client 下是否复现，
  只能在 HP 上验。
- LAN/Tailscale 实际拓扑（地址、MagicDNS、是否同网段）——卡 P1a/P2 直连。
- 手机 client 实际形态（Runner15 / 官方 iOS、iOS 版本）与
  其对降级 overview 的表现——卡 P1 互操作、P3 切over。
- 其他电脑上的官方 client 连入自有 host 的表现——卡 P1 互操作。

**官方 hub 账号**
- 当前 enrollment 是否要求 installationProofV1 或其他
  快照外字段；第三方 client enroll 的实际结果——卡 P1b/P2/P3 路线 B。
- 网页端 host 管理（改名/移除/查看设备）的实际功能与
  移除后 credential 失效时机——卡 P3 §5.4 步骤 4。
- relay close code、429 限流、目录字段在当前服务端的实际值
  （02 的服务端行为多为【推断】）——卡 P1b/P2。
- 账号目录中同名/多行 host 的呈现与 self 判定——卡 P2 去重、P3 切over。

## 8. 现有文档（01–04）与代码的不一致清单

审计方法：01–04 全文与当前代码（core 0.23.59、app 主要文件、
`Cargo.lock`、CI workflow）静态对照。按「会影响 P1–P3 决策」
排序；纯行号漂移只列代表项。**本清单只登记，不修改 01–04**
（修订须另行经 boss 确认）。

### 8.1 规范性冲突（照文档做会做错）

1. **delegate allowlist 口径相反。** 01 §8.1 把
   `remote_take_control/remote_claim_control/remote_trust`
   列为 use 级、§8.3 把 `remote_pair` 列为管理级；代码
   `DELEGATE_ALLOWED_REMOTE_OPS`（`core/src/local.rs`）恰好相反：
   允许 `remote_pair`（PIN 使用），禁止 take/claim/trust，
   接管走 ATTACH 的 `take_control:true`，且有单测
   `delegate_allowlist_is_strict` 钉死。P1/P2 设计引用 01 §8
   时必须以代码+boss 裁定为准，01 该节已过时。
2. **状态口径冲突（#1556）。** 03 §9 要求 qt 不重演 7501 过滤、
   `background_tasks` 只作详情、不得推导 working；代码
   `map_status` 把 `background_tasks>0 || background` 提升为
   working，且 `scan_subagent_osc` 扫描已 attach pane 的原始
   输出识别 `app=pi-subagents,id=subagents/…` child 记录
   （boss 2027-01-01 的 workaround）。03 §6.3 称 pi-subagents
   发射格式未查证，代码注释已断言其格式——文档与代码对
   「事实」的陈述不一致，P1 状态设计须先统一口径。
3. **C ABI 头文件与实现脱节。** `include/runner_qt_core.h` 称
   本机「connect-only、never spawned、never takeover」，
   与 `app/runnerd.cpp` 的 runnerd 管理（probe/spawn/copy/
   download/takeover restart，boss 2026-12-31）矛盾；头文件
   命令表含未实现的 `archiveSession/renameChat`（rename 实为
   qt 本地 override、不发 host，见 README 与
   `app/session_title_logic.h`），漏 `deleteChat/forkSession/
   restartSession/stopSession/fetchCatalog/pair/unpair`，
   事件表漏 `welcome/hostCatalog`。04 §2 以该头文件为边界 A
   依据，引用时须以 `core/src/lib.rs` 命令表 + `local.rs`
   分发为准。
4. **未知帧处理相反。** 01 §2.1：参考客户端读到未知 S→C kind
   断开；代码 `handle_frame` 对未知 kind 容忍忽略，但未知
   snapshot format tag 返回 Err 并断开整条连接。P1 server
   的兼容策略不能直接抄 01，须明确自有取向。

### 8.2 快照过期（文档对快照成立、对现在未必）

5. **上游快照停在 2026-12-14（0.21.4）**，01 §7.1 示例版本
   0.23.0、runner-qt core 已 0.23.59、README Status 停在
   prototype 0.23.10。02 §10「installationProofV1 不存在」
   只对该快照成立；当前上游形态未查证（§7）。
6. **01 §5/§11 称 `remote/connection` 等事件 payload 未查证**，
   代码已按 `{computer,state,error,route}` 解析
   `remote/connection`、按 `{computer,status}` 解析
   `remote/session-status`。代码是实现假设而非协议证明，
   但文档的「未查证」清单已不反映代码现状。
7. **04 §6 的 Cargo.lock 盘点过期**：称 22 个包，现为 26 个
   （版本亦变，如 serde 1.0.230、cc 1.14.0）；「无 PTY/
   网络/加密 crate」的结论仍成立，数字与清单须更新后引用。
8. **04 §1.2/§1.3 文件行数与分工漂移**：`local.rs` 已超
   3451 行且新增 subagent 扫描/hostCatalog 等逻辑；
   app 定义已拆分到 settings/picker/palette/tabs.cpp
   （v0.23.31），04 仍以 main.cpp 为唯一定义处叙述；
   04 §4 修改清单未提 tabs.cpp 与 fetchCatalog 链路。

### 8.3 覆盖缺口（代码依赖、文档未记）

9. **本地 overview 五件套未入 01**：代码每轮发
   `project_list/session_list_recent_direct/
   session_status_snapshot/mission_list/session_list_archived`
   + 逐 mission `mission_status`（上限 50、并发 2），
   其中 project/mission 三个方法不在 01 §7 表内；
   `mark_direct_sessions_viewed`（markViewed 本地实现）
   亦未记。P1 若要让官方 client 连入自有 daemon 的本地
   pipe（本文未规划），或 P3 迁移数据时，这批方法须补文档。
10. **合成 overview 的信息丢失未在 04 明示**：本地合成
    tabs 一会话一 tab、无 pinned/sidebar/terminalPalette
    （`synthesize_overview`），04 §3.2 只说 projects/missions/
    archived 为空。P1 overview 设计须逐字段对照 02 §8.3，
    不能以「形状同构」带过。
11. **cell 尺寸硬编码 9×18**：代码 remote attach/resize/
    take_back 恒发 `cell_width:9,cell_height:18`，与终端
    实际 cell 像素（`app/terminal.h` cellW_/cellH_、DPI）
    无关；01 §6.4/03 §4.2 记载的 cell 语义在 qt 侧并未
    真正传递。P1 host 收到远程 viewport 时同理须防假 cell。
12. **超时/重试数值与参考实现不同**：代码 pipe busy 重试
    2 s、WELCOME 等待 5 s、overview 轮次超时 15 s、
    事件触发 overview 防抖 400 ms + 3 s 轮询；01 记参考
    客户端 500 ms 握手/连接截止。`lagged` 事件代码未显式
    处理（靠轮询对齐），与 01 §5「收到 lagged 应全量对齐」
    的建议实现方式不同——效果接近，文档应注明。
13. **endpoint 覆盖入口**：01 §1 称正式版无覆盖入口（指官方
    daemon）；qt 代码有 `RUNNER_QT_LOCAL_ENDPOINT` 环境变量
    覆盖 pipe 路径（测试用），04 未提。P1 自有 pipe 命名
    设计时注意区分。
14. **createChat 字段取舍未记**：本地路径丢弃 `speed/role/
    worktree/initial_prompt`、delegate 路径保留 speed/project；
    `session_resume/session_unarchive` 代码显式发
    `restore_in_main:null`，01 §4 记的是「仅 true 时才发」
    的参考客户端编码。P1 actions 子集设计须逐字段定表，
    不能默认两条路一致。

### 8.4 文档间不一致

15. **快照格式预期**：01 §6.2 称 GhosttyBinary 未查证、
    qt 应按 VT 理解；03 §3.3 明确本地 attach 是
    GhosttyBinary、companion 是 VT；代码两者都处理
    （本地 ghostty restore、远程 vt feed）。01 该段已被
    03 与代码 supersede，P1 快照选型以 03 为准。
16. **remote_request 变体表**：01 §8.2 列
    `attach/input/takeControl/viewport/detach/ping` 等为
    ClientMessage 变体，02 §8.4 将其记为 companion 专用
    消息、§8.5 actions 为另一组；代码只经 remote_request
    发 actions（id 占位 0、daemon 改写）。P2 client 设计
    以 02 的分层为准。
17. **controller 命名三套**：01/03 的
    `desktop/browser/none`、02 §8.4 的 `you/desktop/browser/
    none`、qt UI 的 `you/desktop/browser/none`（本地
    desktop 归一为 you，`normalize_controller`）。
    P1 server 对外须发 02 形状、对本地 GUI 发 qt 形状，
    转换点须在设计中显式标注，文档未给对照表。

## 9. 待 boss 裁定汇总（按阶段）

- P1 前：依赖引入放行与体积上限；直连默认端口；真快照 (a)/(b)；
  status 降级是否接受（04 §9.2 延续）；账号里多一台自有电脑
  是否接受（P1b）。
- P2 前：推翻/修订 delegate-only 的范围；qt 自报 client 标识；
  是否做自有 startShell 扩展（远程自定义终端）。
- P3 前：路线 A/B；观察期长度；官方卸载与数据处置范围；
  delegate 代码删除时机。
