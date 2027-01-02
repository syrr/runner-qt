#pragma once

// Settings navigation shape (v0.21.0 simplification, terminal
// types moved to the Terminal page in v0.23.6; nav reordered
// v0.23.9; shortcuts own page v0.23.10; boss 2026-12-27:
// 外观与启动 moved off the Terminal page onto a new 通用 page
// first in nav): terminal types stay on the Terminal page,
// 智能体 stands alone, nav is 7 entries:
// 通用 / 终端 / 智能体 / 账户 / 通知 / 快捷键 / 关于.
// Pure data, unit-tested (tests/settings_logic_test.cpp); the
// dialog in app/main.cpp builds its nav/pages from this list so
// the two can never drift apart.
#include <string>
#include <utility>
#include <vector>

namespace settings_logic {

// Page indices, in nav order.
inline constexpr int kGeneralPage = 0;  // 外观 + 启动
inline constexpr int kTerminalPage = 1; // 终端 + 终端类型
inline constexpr int kAgentsPage = 2;   // 智能体 only
inline constexpr int kAccountPage = 3;
inline constexpr int kNotifyPage = 4;
inline constexpr int kShortcutsPage = 5;
inline constexpr int kAboutPage = 6;

// One width for every settings form input (boss 2026-12-28:
// 240px truncated "Sarasa Fixed Slab SC Nerd Font").
inline constexpr int kInputWidth = 300;

// Stop/archive confirmation (boss 2027-01-02): one shared
// property for both actions. The Settings checkbox
// （停止/归档会话前确认） and the confirmation dialog's
// 不再询问 checkbox read/write this same key; unchecked in
// Settings (or 不再询问 ticked in the dialog) means stop and
// archive execute directly with no confirmation. Default on.
inline constexpr const char *kConfirmStopArchiveKey =
    "window/confirmStopArchive";
inline constexpr bool kConfirmStopArchiveDefault = true;

inline std::vector<std::string> categories() {
    return {"通用", "终端", "智能体", "账户", "通知", "快捷键", "关于"};
}

// Clamp a requested page (palette / deep link) into range; a
// stale index past the end lands on 关于, never
// past the end.
inline int resolvePage(int requested) {
    const int count = int(categories().size());
    if (requested < 0) return 0;
    return requested >= count ? count - 1 : requested;
}

// Full shortcut table, shown on its own 快捷键 settings page
// (v0.23.10; previously About showed a short list and linked
// the README table -- boss removed that). Mirrors README
// ## Shortcuts; keep the two in sync.
inline std::vector<std::pair<std::string, std::string>>
fullShortcuts() {
    return {
        {"Alt+T（可自定义）", "新建 cmd 终端标签（设置 → 快捷键可改/禁用；另可绑定新建 shell / pi）"},
        {"Ctrl+Shift+P", "命令面板（菜单：切换会话 / Computers / Chats / 设置 / 新建）"},
        {"Ctrl+Shift+K", "切换会话（分组面板：已打开 / 本机 / 各节点）"},
        {"Ctrl+N", "新建会话（+ 同面板，按节点分组：智能体 / 终端）"},
        {"Ctrl+Shift+H", "切换节点（本机 → 在线已配对 → 在线未配对 → 离线）"},
        {"Alt+1…9 / Ctrl+1…9", "跳到第 1…9 个标签（按标签顺序，9 是第九个）"},
        {"Ctrl+Tab / Ctrl+Shift+Tab", "下一个 / 上一个标签"},
        {"Alt+W", "关闭当前标签（仅分离，不结束会话）"},
        {"Ctrl+Shift+Z", "恢复最近关闭的标签（连按逐个恢复，含分屏；仅本次运行内）"},
        {"Ctrl+Shift+X", "停止当前会话并关闭其标签（与官方 Runner 一致；停止前确认（设置可关闭），会话保留）"},
        {"Ctrl+Shift+R", "恢复当前会话（已停止时；与官方 Runner 一致）"},
        {"Ctrl+Shift+\\", "向右分屏（选择会话）"},
        {"Ctrl+Shift+-", "向下分屏（选择会话）"},
        {"Ctrl+Shift+W", "关闭当前分屏（仅分离）"},
        {"Ctrl+Shift+[ / Ctrl+Shift+]", "上一个 / 下一个分屏焦点"},
        {"Ctrl+,", "设置"},
        {"Ctrl+Shift+F", "终端查找（查找框内再按全选；Enter / Shift+Enter 上 / 下一个匹配；Esc 关闭）"},
        {"Ctrl+Shift+C / Ctrl+V", "终端复制（有选区）/ 粘贴（Ctrl+Shift+V 亦可）"},
        {"Ctrl+Shift+A", "终端全选"},
        {"Shift+PageUp / Shift+PageDown", "终端本地滚动回溯"},
        {"Ctrl+点击", "打开终端中的链接"},
        {"↑ / ↓ 或 Ctrl+N / Ctrl+P", "命令面板 / 节点切换 / 会话选择器中移动选择"},
        {"Enter / Esc", "命令面板 / 节点切换 / 会话选择器中确认 / 关闭"},
        {"拖动标签", "重新排序标签（固定标签保持在左侧，拖动不跨界）；标签横向滚动，+ 固定在设置左侧"},
        {"右键标签", "固定/取消固定、分屏、关闭等"},
        {"中键点击标签", "关闭该标签（仅分离）"},
        {"Ctrl+W / Ctrl+F", "透传给终端（VT 优先，不作应用快捷键）"},
    };
}


// Two modes only (boss 2027-01-02): builtin daemon
// (index 0, local + remote own, official relay only) or
// official daemon (index 1, both delegate; retire after
// builtin is stable). This replaces the separate 本机 /
// 远程 backend switches and the companion host toggle.
// Core state.json is authoritative; the core settings
// event carries `mode`.
inline int modeIndex(const std::string &mode) {
    return mode == "builtin" ? 0 : 1;
}
inline std::string modeName(int index) {
    return index == 0 ? "builtin" : "official";
}
// Legacy backend names, still used for the QSettings
// mirrors and localBackendText.
inline int backendIndex(const std::string &backend) {
    return backend == "own" ? 1 : 0;
}
inline std::string backendName(int index) {
    return index == 1 ? "own" : "official";
}
inline std::string localBackendText(const std::string &backend) {
    return backend == "own" ? "自有 daemon" : "本地进程";
}

// Account page (boss 2026-12-31): current user + login status
// from daemon remote_status, read-only (delegate: qt holds no
// credential, management stays in official Runner). Login
// follows upstream signed_in(): connecting/connected/
// reconnecting/paused are signed in; enrolling/confirming are
// in-progress; off/stopped/unknown are not.
inline bool accountSignedIn(const std::string &state) {
    return state == "connecting" || state == "connected" ||
           state == "reconnecting" || state == "paused";
}
inline std::string loginStatusText(const std::string &state,
                                   bool hasUser) {
    if (state == "enrolling") return "登录中（等待授权）";
    if (state == "confirming") return "登录中（等待确认）";
    if (accountSignedIn(state))
        return hasUser ? "已登录" : "已登录（用户信息未返回）";
    if (state == "stopped") return "未登录（已停止）";
    if (state == "off" || state.empty()) return "未登录";
    return "未登录（" + state + "）";
}
inline std::string remoteConnectionText(const std::string &state) {
    if (state == "connected") return "已连接";
    if (state == "connecting") return "连接中";
    if (state == "reconnecting") return "重连中";
    if (state == "paused") return "已暂停";
    if (state == "enrolling" || state == "confirming")
        return "未连接（登录中）";
    if (state == "stopped") return "未连接（已停止）";
    if (state == "off" || state.empty()) return "未连接";
    return state;
}
// "Display (username)", collapsing duplicates/empties.
inline std::string accountUserText(const std::string &display,
                                   const std::string &username) {
    if (display.empty()) return username;
    if (username.empty() || username == display) return display;
    return display + "（" + username + "）";
}

// Own enrollment (P1, Settings -> 账户 -> 自有身份注册）:
// the own daemon registers its identity with the hub via
// device code; state arrives as `enrollment` events
// (idle/starting/awaitingApproval/confirmingAccount/
// enrolled/signingOut/error). Pure shaping for the
// section's status line and button enablement; the
// dialog wires the buttons to enrollment* commands.
// Nothing here starts enrollment by itself.
inline std::string enrollmentStatusText(const std::string &state,
                                        bool paused,
                                        bool activated) {
    if (state == "starting") return "正在向 hub 申请注册…";
    if (state == "awaitingApproval")
        return "等待网页授权：打开授权页面并批准这台电脑";
    if (state == "confirmingAccount")
        return "网页已批准，请确认账号";
    if (state == "signingOut") return "正在注销自有身份…";
    if (state == "error") return "注册状态读取失败";
    if (state == "enrolled") {
        if (paused)
            return activated ? "已注册（relay 已暂停）"
                             : "已注册（未激活，relay 已暂停）";
        return activated ? "已注册（已激活）"
                         : "已注册（未激活：正在连接 relay "
                           "激活，稍候刷新）";
    }
    if (state == "idle" || state.empty()) return "未注册";
    return "未知状态（" + state + "）";
}

struct EnrollmentButtons {
    bool start = false;
    bool openUrl = false;
    bool cancel = false;
    bool confirm = false;
    bool reject = false;
    bool pause = false;
    bool resume = false;
    bool signOut = false;
    bool refresh = true;
};

inline EnrollmentButtons enrollmentButtons(
        const std::string &state, bool paused,
        bool hasVerificationUrl) {
    EnrollmentButtons b;
    if (state == "idle" || state.empty() || state == "error") {
        b.start = true;
    } else if (state == "awaitingApproval") {
        b.openUrl = hasVerificationUrl;
        b.cancel = true;
    } else if (state == "starting") {
        b.cancel = true;
    } else if (state == "confirmingAccount") {
        b.confirm = true;
        b.reject = true;
    } else if (state == "enrolled") {
        b.pause = !paused;
        b.resume = paused;
        b.signOut = true;
    }
    // signingOut / unknown: refresh only.
    return b;
}

// Link pairing window (Settings -> 账户 -> 设备配对链接):
// state arrives as `pairingLink` events (open/closed/
// error) from the own daemon. The link itself only
// rides the open reply; status never re-emits it.
inline std::string pairingLinkStatusText(
        const std::string &state, bool hasLink) {
    if (state == "open")
        return hasLink
            ? "配对窗口已打开（5 分钟内有效，只能用一次）"
            : "配对窗口已打开，但链接未保留；重新生成可换新链接";
    if (state == "error") return "配对链接生成失败";
    if (state == "closed" || state.empty())
        return "配对窗口未打开";
    return "未知状态（" + state + "）";
}
// Host pairing PIN (Settings -> 账户 -> 设备配对):
// Runner15 pairs by PIN only, so the own host needs a
// PIN set here. State arrives as `pairingPin` events;
// the PIN itself is never sent back to the GUI.
inline std::string pairingPinStatusText(
        bool hasPin, bool locked) {
    if (!hasPin) return "配对 PIN：未设置（Runner15 需先设置）";
    if (locked)
        return "配对 PIN：已设置，但已锁定（失败次数过多）";
    return "配对 PIN：已设置";
}
} // namespace settings_logic
