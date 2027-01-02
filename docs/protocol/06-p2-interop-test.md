# 06 · P2 互操作测试（两机 + Runner15）

> 目的：把 05 路线图 §3.4/§4.5 的互操作/真机验收落成可执行清单。
> 自动化部分在 `scripts/p2-interop-test.ps1`（本机 daemon pipe 驱动
> P2 companion client）；GUI 视觉、Runner15、睡眠/断网等只能真机做，
> 脚本以 `-Guided` 逐步提示并记录结果，未做的项一律算**未验证**。
> enrollment UI 由另一条工作线负责，本文只把它当作前置条件使用，
> 不描述其实现；凡 enrollment/PIN 设置入口与本文假设不符，以实际
> UI 为准并把差异记进报告。

## 0. 结论先行（测什么、不测什么）

1. **矩阵四格，逐格跑，不要混跑**：
   A. qt own client → own host（P1+P2 自洽）；
   B. qt own client → 官方 host（如 HP/LENOVO，以 boss 实际机器为准）；
   C. Runner15 → own host（P1 对外互操作）；
   D. 同一 host 的 delegate 基线对照（状态/通知/目录对照，不是新功能）。
   每格再分 relay / direct 两条路由各跑一遍（§3 路由隔离）。
2. **脚本能自动判定的**：目录（nodes）、PIN 配对/IK 复连、welcome
   路由与 features、overview、catalog、新建 cmd/pi、attach snapshot、
   输入回显（算术和校验，防输入回显假阳性）、resize/takeControl、
   stop/resume、rename、archive（chat）、disconnect/reconnect +
   reattach、输入延迟样本与各步耗时。
3. **脚本不能判定的**：GUI 渲染/IME/粘贴、controller 横幅、通知
   去重、Runner15 全部、睡眠/唤醒、防火墙弹窗、HP 目录的 GUI
   picker 体验。这些走 `-Guided` 或 §6/§7 清单，答案记进 zip。
4. **已知能力边界，测到即记录、不要当新 bug 重复报**（代码现状，
   2027-01-02 静态核对，未真机验证）：
   - own host 的 companion features 是诚实子集：overview/attach/
     input/viewport/takeControl/detach/ping/startChat/startShell/
     stop/markViewed/resume/restart/close/rename/archive/catalog
     （catalog 只回 pi/cmd/自定义 preset 的 runtimes，
     roles/accounts/crews/projects 为空）。
     无 feed/mission/crew/role/project/fork/usage/folders，
     请求回 `unknownRequest`；overview 里 missions/projects 为空
     是预期降级。
   - own host 无 linger/`terminalResume`：断线重连 attach 永远回
     完整 snapshot；snapshot 是 VT ring 回放，alt-screen 会话
     （pi TUI）远程画面可能错位，记录现象即可（05 §3.2 待定项）。
   - own host 侧 link 配对已接线（Settings → 账户 → 设备配对
     链接生成 `runner://pair?…`，窗口 300 s/单次/错 5 次烧毁，
     直连与 relay 均可）；未真机验证，Runner15/link 配对失败时
     记录 reject reason 与路由，不要反复重试烧窗口。
   - PIN 配对仅 relay（02 §6.2）；直连收到 PIN opener 回
     `badHandshake` 且不计失败次数。PIN 连错 5 次锁定
     （`pinLocked`，需 host 本地解锁）——**不要为了测锁定连错 5 次**，
     除非 host 是可牺牲的测试身份；负例只测错 1 次。
   - 远程 `startShell` 无 command/args（02 §8.5）：远程
     `cmd /k init.bat` 对官方 host 做不到，对 own host 也只是默认
     shell preset；自定义终端仍是本机能力。
   - client hello 自报 `client:"runner"`（companion_client 现状），
     host 信任表里会显示为 computer 类设备；与 05 §4.2「默认诚实
     自报 runner-qt」的待裁定不一致，验收时记录 host 侧显示名，
     不在本测试内改。
   - controller 仲裁目前只在 companion channel 之间；本地 GUI
     （desktop controller）对 own host 不可见，远程 take 可能不与
     本地 GUI 互斥——§6 专门测这一条，现象如实记录。

## 1. 前置条件

- 两台 Windows 机器（或一台 + HP 等现有 host），装**同一 CI
  artifact** 的 runner-qt.exe；脚本 env.txt 记录 sha256，两边
  对不上先停，不要在版本不一致下测协议。
- host 机：Settings → 账户切到**内置 daemon** 模式
  （companion host 随模式启用、只走官方 relay；boss
  2027-01-02 两模式简化，自建 relay/直连设置已隐藏），
  然后重启内置 daemon 使其生效。直连路由测试仍可用
  daemon 启动前设 `RQ_COMPANION_DIRECT=<ip:port>` 覆盖
  （填具体 LAN/Tailscale 地址，不要填 `0.0.0.0` 后还
  指望 welcome 广告正确端点——welcome 广告的 lan 端点
  就是这个地址的 ip:port）。
- relay 路由另需：host 与 client 两边都已 enrollment 到同一账号
  （各自独立身份，账号里多两台电脑），host 已设 6 位 PIN。
  enrollment 流程/UI 不在本文范围；未 enrollment 时目录为空/
  `noCredential` 是预期，不是 P2 client 的 bug。
- client 机：关闭 runner-qt GUI，或先把 GUI 切到内置 daemon 模式。
  脚本经 pipe 发 `setRemoteBackend own` 只切 daemon 运行时状态、
  不改持久化设置；GUI 还在 delegate 时两条路并存，通知重复、
  controller 抢夺都会污染结论。
- 安全：配对即全权（远程可新建会话执行任意命令）。只在自己的
  机器/账号上测；PIN 不要写进任何报告、聊天或文件名，脚本
  以安全字符串提示且日志脱敏。`identity-store.json` 含明文
  密钥，脚本永不读取/收集它，人工也不要把它发出来。

## 2. 脚本用法

脚本与 exe 放同一目录（或 `-Exe` 指定）。输出
`p2-test-<role>-<label>-<timestamp>\` + 同名 zip，含
`report.txt`（结果+耗时）、`checklist.md`、`env.txt`、
`events.jsonl`（脱敏，output/snapshot 只留长度+预览）、
`local-attach.log` 首尾 tail。把每台机器每条路由的 zip 都发回。

```powershell
# client 机，relay，首次配对 + 引导式手工步
powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
    -HostName HP -Label relay -ExpectRoute relay -Pair -Guided

# client 机，direct（路由隔离见 §3；-ExpectRoute 按实际填 lan/tailscale）
powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
    -HostFingerprint "300c 9c96 03b9 2a4b 39ed" `
    -Label direct -ExpectRoute lan

# host 机，与 client 同时跑（引导步与 client 对时）
powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
    -Role Host -Label relay -Guided

# 只收集环境/日志（出问题后补采，不发任何命令）
powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 -Role CollectOnly -Label after-failure
```

参数要点：`-HostFingerprint` 优先于 `-HostName`（重名时必须用
指纹）；`-Pair` 只在未配对时提示 PIN，已配对直接 IK 复连；
`-SkipPi` 跳过远程 pi（同时 archive 项跳过，shell 删除是 close
不是 archive）；`-LatencySamples 0` 跳过延迟样本；
`-LatencyWaitSec 20` 额外等 idle ping 的 latency 事件
（约 15 s 无流量才发）；`-StartDaemon` 在 daemon 未运行时拉起
（之后不关，pid 记在报告里；关 daemon 会杀其会话）。

退出码：有 FAIL 为 1，否则 0。SKIP 不是 PASS，汇总时单列。

## 3. 路由隔离（direct vs relay）

没有脚本级强制路由命令，靠网络/host 配置隔离，脚本用
`-ExpectRoute` 断言 welcome 的实际 route，不符即 FAIL 且
该轮结果不证明目标路由：

- **relay-only**：host 关直连（companion_direct 清空后重启
  daemon），或 client 与 host 不在同一 LAN/Tailscale 且无已学
  端点。首次 PIN 配对必须在这一轮完成。
- **direct-only**：先 relay 配对一次并确认 welcome 学到了
  lan/tailscale 端点（env.txt 的 remote-computer 行 / 目录
  availableRoutes），然后断 WAN 或封 hub（只留 LAN/Tailscale），
  再跑 `-ExpectRoute lan|tailscale`。目录此时可能 stale，
  这是预期；connect 应走直连 IK。注意目录刷新失败不等于
  直连失败，分别记录。
- **竞速观察**（可选一轮）：两条路都通时不带 `-ExpectRoute`
  跑，记录实际 route 与 connectMs；再在连接中拔 LAN，看是否
  切 relay（后台探测 30/60/120 s 退避，切换需等，记录耗时）。
  这轮只观察，不设通过门槛。

每条路由至少记录：connectMs、input-echo 中位延迟、catalog/
overview 耗时（report.txt timings），relay 与 direct 对照。

## 4. 自动化步骤与通过判据（client 角色）

| 步 | 判据 | 失败先看 |
|---|---|---|
| daemon-connect/ping | 本机 own daemon pipe 应答，versionMismatch 记录 | daemon 没起/旧 exe 无 --daemon；companion 设置改后没重启 daemon |
| setRemoteBackend-own | result 回 backend=own | 旧 daemon 无 controller；看 error message |
| directory | nodes 含目标 host，online/paired/routes 与预期一致，stale 明示 | 未 enrollment（noCredential）、hub 不可达、指纹/重名 |
| pair-or-connect | paired 事件（PIN）或 welcome（IK） | wrongPin/noPin/pinLocked/unknownDevice/needsPin，见 §8 |
| welcome-route | route == ExpectRoute，features 与 host 类型相符 | 路由隔离错误；own host features 应为 §0 子集 |
| overview | sessions/tabs 计数合理，missions/projects 空为 own host 预期 | overview 超时看 channel 是否真连上 |
| catalog | 官方/own host 均回 runtimes（own 为 pi/cmd/preset） | HP 上 catalog 慢/超时单独记秒数（§7） |
| createShell/attach | result 给 session，snapshot 到达 | host 默认 shell 形态、spawn error |
| input-output | 算术和出现在 output（cmd/pwsh/POSIX 三种拼法试一） | attach 门控、输入编码 host␟session、shell 种类 |
| latency | 样本中位 ms，n 与 min/max 记录 | 与另一路由对照，不设绝对门槛 |
| resize-takeControl | resized 120x40 后 takeControl 110x35，controller kind 记录 | controller 仲裁（§0 已知边界） |
| createChat-pi | pi 会话有 output/snapshot，status 记录（不发 prompt） | host 上 pi 形态（.exe/.cmd/.ps1）、PATH |
| stop-resume | status stopped → resume result → snapshot | resume 语义 own vs 官方差异 |
| rename | overview title 更新；不更新记 SKIP 并人工核对 GUI | title 是否 host 本地概念 |
| archive | pi chat 离开 sessions 或进 archived | archive target 语义；shell 不测此项 |
| disconnect-reconnect | welcome 恢复 + reattach snapshot | own host 无 terminalResume，完整 snapshot 为预期 |

清理：脚本只 stop/delete 自己创建的远程会话；host 连接保持，
daemon 不关。报告里 FAIL 的步不要手工改成 PASS，复跑新一轮
并保留两轮 zip。

## 5. 两机手工清单（脚本之外）

client GUI：节点列表名称/online/paired/route/latency 正确、
无重复 self 节点；远程 cmd/pi tab 渲染、IME、粘贴、Ctrl+C、
选区复制；host GUI 或手机 attach 同一会话时 controller 横幅
与接管；working/needsYou/idle 颜色与通知，与 delegate 基线
对照不重复不丢失；切回 delegate 后 tab 布局 intact、再切 own
配对保留。

host 机：Settings 里 companion/enrollment/PIN 状态与预期一致；
防火墙弹窗（允许/拒绝/无弹窗都记录）；新设备配对后信任列表
显示名/kind（注意 §0 的 client 自报名）；撤销设备后该 client
立即断连且再连回 unknownDevice/needsPin（撤销入口若 UI 未做，
记未验证，不要手改 identity-store）。

生命周期：client 断网 30 s 恢复（重连耗时、route、通知）；
host 睡眠 1 分钟唤醒（presence 恢复耗时）；host daemon 重启
（client 重连、本机会话 stopped/resumable 列表）；client GUI
退出重开（tab 恢复、远程 reattach、无 controller fight）；
client unpair 后 needsPin、host 信任行仍在（重新 PIN 配对
恢复）。每项记录耗时与现象，`-Guided` 已含主要几项。

## 6. Runner15 iOS 清单

对 own host（格 C）与官方 host（对照）各跑一遍，逐项记录
通过/失败/现象，截图命名带 host 与路由：

1. 配对：PIN（relay）配 own host；link/扫码配 own host 预期
   被拒（§0 已知缺口），记录拒绝表现后改 PIN，不要反复扫。
2. Overview：会话列表/status 与 host GUI 一致；missions/
   projects 为空时手机 UI 是否正常降级（不崩、不误报）。
3. Attach：pi（alt-screen snapshot 是否错位、resize/旋转后
   是否重绘恢复）与 cmd 各一；输入、粘贴、Ctrl+C。
4. 新建/停止/恢复/归档：手机上建 pi 与 cmd，stop 后 resume，
   archive 后列表变化与桌面一致。
5. 断线：飞行模式 30 s 后恢复，overview + reattach、无重复
   会话、输入不丢不重（已知无 terminalResume 时 snapshot
   全量回放的表现）。
6. 通知：远程 pi working→idle/needsYou 时手机通知与角标，
   查看后清除；与桌面通知是否重复。
7. controller：手机 attach 已被桌面控制的会话，尺寸归谁、
   桌面横幅、手机接管后桌面表现。

Runner15 本身的版本/构建号记进报告；手机侧无日志收集，
以截图 + 时间点与 host/client zip 对时。

## 7. HP 目录场景

HP 是已知远程目录超时问题的主机（boss 已裁定暂不修 delegate
侧问题；本场景只测 own client 下是否复现、量级如何）：

1. 脚本对 HP 跑 relay 与（若可达）direct 各一轮，重点看
   timings：directory-refresh、overview、catalog、createShell。
   catalog 超时/慢时记录秒数与 error code，不要只写「很慢」。
2. GUI 手工：打开 HP 节点计时到 overview 呈现；打开新建会话
   picker 计时到 catalog/目录列表呈现；重复 3 次取中位，
   与 delegate 基线同法对照（同一时段、同一网络）。
3. 记录 HP 的 online/paired/routes、HP 上官方 Runner 版本、
   HP 是否睡眠/锁屏、client 与 HP 的网络位置（同 LAN/
   Tailscale/纯 relay）。
4. 判据：不设绝对秒数门槛（基线本身有已知超时）；结论写成
   「own client 下复现/未复现/更慢，数字如下」，是否修另行裁定。

## 8. 错误码速查（记录时写全 code + message）

| code | 含义 | 下一步 |
|---|---|---|
| noCredential | 本机未 enrollment，目录/relay 无凭据 | 先 enrollment（另一工作线 UI）；纯直连已配对可继续测 direct |
| needsPin / notPaired | 无 client key 或 relay 回 unknownDevice 后停驻 | `-Pair` 重新 PIN 配对（relay） |
| wrongPin | PIN 不对（已计一次失败） | 核对 host PIN 后只重试一次；连错 5 次锁定 |
| noPin | host 未设 PIN | host 侧设置 PIN 后再配 |
| pinLocked | PIN 已锁定 | host 本地解锁；不要继续猜 |
| unknownDevice | host 信任表无此 client key | 重新配对；直连时可能连错机器，核对指纹 |
| unauthenticated | credential 被 hub 拒（4401/401） | enrollment 状态/账号核对，勿反复重连 |
| offline / notFound | relay 目标离线/不存在（4409/4404） | host presence、目录 stale、alias 行 |
| badHandshake | 握手格式/模式错误（含直连 PIN、link 配 own host） | 核对路由与配对模式（§0） |
| unknownRequest / featureMissing | host 不广告该能力 | own host 预期降级，记录不报 bug |
| timeout | 请求 30 s 无回 | 记录哪一步、路由、HP 场景秒数 |

## 9. 报告与退出门槛

每轮交付：client zip + host zip（+ Runner15 截图/记录），
汇总写明：矩阵格（A/B/C/D）× 路由、PASS/FAIL/SKIP 计数、
timings 对照、未验证项清单。CI 绿、脚本 PASS 都不等于
互操作通过——GUI/手机项未做就是未验证。

P2 退出门槛沿用 05 §4.6：boss 全部常用 host 经 own client
可达且真机验收通过、双轨回退演练一次成功。在此之前
delegate 仍是默认，own client 只作显式开启的测试路径。
