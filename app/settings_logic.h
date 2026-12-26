#pragma once

// Settings navigation shape (v0.21.0 simplification, terminal
// types moved to the Terminal page in v0.23.6; nav reordered
// v0.23.9; shortcuts own page v0.23.10): Appearance and
// terminal types live on the Terminal page, 智能体 stands
// alone, nav is 6 entries in boss order:
// 终端 / 智能体 / 账户 / 通知 / 快捷键 / 关于.
// Pure data, unit-tested (tests/settings_logic_test.cpp); the
// dialog in app/main.cpp builds its nav/pages from this list so
// the two can never drift apart.
#include <string>
#include <utility>
#include <vector>

namespace settings_logic {

// Page indices, in nav order.
inline constexpr int kTerminalPage = 0; // 终端 + 终端类型 + 外观与启动
inline constexpr int kAgentsPage = 1;   // 智能体 only
inline constexpr int kAccountPage = 2;
inline constexpr int kNotifyPage = 3;
inline constexpr int kShortcutsPage = 4;
inline constexpr int kAboutPage = 5;

inline std::vector<std::string> categories() {
    return {"终端", "智能体", "账户", "通知", "快捷键", "关于"};
}

// Clamp a requested page (palette / deep link) into range; a
// stale index from the old 7-page layout lands on 关于, never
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
        {"Alt+F", "关闭当前标签（仅分离，不结束会话）"},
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

} // namespace settings_logic
