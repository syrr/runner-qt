// Settings nav shape: 7 pages 通用/终端/智能体/账户/通知/快捷键/
// 关于 (boss 2026-12-27: 外观与启动 on 通用, not Terminal),
// terminal types on the Terminal page, 智能体 alone, shortcuts
// own page, About last;
// full shortcut table present.
#include <cstdio>
#include <fstream>
#include <sstream>
#include <string>

#include "settings_logic.h"

using namespace settings_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);  \
            ++failures;                                                 \
        }                                                               \
    } while (0)

int main() {
    auto cats = categories();
    CHECK(cats.size() == 7);
    CHECK(cats[kGeneralPage] == "通用");
    CHECK(cats[kTerminalPage] == "终端");
    CHECK(cats[kAgentsPage] == "智能体");
    CHECK(cats[kAgentsPage].find("终端类型") == std::string::npos);
    CHECK(cats[kAccountPage] == "账户");
    CHECK(cats[kNotifyPage] == "通知");
    CHECK(cats[kShortcutsPage] == "快捷键");
    CHECK(cats[kAboutPage] == "关于");
    // Exact nav order.
    CHECK(cats[0] == "通用" && cats[1] == "终端" &&
          cats[2] == "智能体" && cats[3] == "账户" &&
          cats[4] == "通知" && cats[5] == "快捷键" &&
          cats[6] == "关于");
    // No standalone Appearance / terminal-types page.
    for (const auto &c : cats) {
        CHECK(c != "外观");
        CHECK(c != "终端类型");
    }
    // Page resolution clamps, incl. stale 7-page indices.
    CHECK(resolvePage(0) == 0);
    CHECK(resolvePage(kAboutPage) == kAboutPage);
    CHECK(resolvePage(7) == kAboutPage);
    CHECK(resolvePage(-1) == 0);
    CHECK(kInputWidth == 300);
    // Shortcut page: full table, palette/settings present.
    auto shortcuts = fullShortcuts();
    CHECK(shortcuts.size() >= 20);
    bool palette = false, settings = false;
    for (const auto &s : shortcuts) {
        if (s.first == "Ctrl+Shift+P") palette = true;
        if (s.first == "Ctrl+,") settings = true;
        CHECK(!s.first.empty() && !s.second.empty());
    }
    CHECK(palette && settings);
    // Bottom-spring audit (v0.23.15): every settings page must
    // hug the top -- explicit stretch or a stretch-factor fill
    // widget. About lacked it (boss report v0.23.14).
#ifdef RQ_SOURCE_DIR
    {
        // v0.23.31 split: guards read every MainWindow TU.
        std::string code;
        for (const char *f : {"/app/main.cpp", "/app/main_window.h", "/app/settings.cpp",
        "/app/picker.cpp", "/app/palette.cpp", "/app/tabs.cpp"}) {
            std::ifstream in(std::string(RQ_SOURCE_DIR) + f);
            std::ostringstream ss; ss << in.rdbuf();
            code += ss.str();
        }
        CHECK(!code.empty());
        CHECK(code.find("generalLayout->addStretch(1)") != std::string::npos);
        CHECK(code.find("termLayout->addStretch(1)") != std::string::npos);
        CHECK(code.find("agentsLayout->addStretch(1)") != std::string::npos);
        CHECK(code.find("accLayout->addWidget(directPage, 1)") != std::string::npos);
        CHECK(code.find("nLayout->addStretch()") != std::string::npos);
        CHECK(code.find("scLayout->addStretch(1)") != std::string::npos);
        CHECK(code.find("aboutLayout->addStretch(1)") != std::string::npos);
        // Section spacing hierarchy: group titles carry top air.
        CHECK(code.find("first ? 2 : 18") != std::string::npos);
        // Audit v0.23.28: custom agents table must be refilled
        // from storage before save wiring, else opening+closing
        // Settings wiped every custom agent.
        CHECK(code.find("for (const auto &a : loadCustomAgents())") != std::string::npos);
        CHECK(code.find("for (const auto &t : loadCustomTerminals())") != std::string::npos);
        // Pending shell command binds host+new session only.
        CHECK(code.find("pendingShellHost_ = host") != std::string::npos);
        CHECK(code.find("pendingShellSession_ = chat.session") == std::string::npos);
        // Test notification respects the master switch.
        CHECK(code.find("通知总开关已关闭") != std::string::npos);
        // Boss ruling v0.23.30: no CreateRole workaround --
        // custom agents are runtime/cwd/model presets only.
        CHECK(code.find("createRole") == std::string::npos);
        CHECK(code.find("pendingRole") == std::string::npos);
        // Save failures are visible, not silent.
        CHECK(code.find("设置保存失败") != std::string::npos);
        CHECK(code.find("syncSettings") != std::string::npos);
        // 外观与启动 lives on 通用 page, not Terminal (2026-12-27).
        CHECK(code.find("kGeneralPage") != std::string::npos);
        CHECK(code.find("外观与启动") == std::string::npos);
        // Every settings form input uses the shared 300px
        // width; no stale 240px input remains (2026-12-28).
        CHECK(code.find("setFixedWidth(240)") == std::string::npos);
        CHECK(code.find("settings_logic::kInputWidth") != std::string::npos);
        // Double-scrollbar audit (boss 2026-12-29): every
        // settings page scrolls at the outer frame only, and
        // every settings table fits its content instead of
        // scrolling itself. 7 pages, 4 tables (crud shared by
        // agent/terminal, node, detected, shortcuts).
        auto countOf = [&code](const char *needle) {
            int n = 0;
            for (size_t pos = 0;
                 (pos = code.find(needle, pos)) != std::string::npos;
                 ++pos)
                ++n;
            return n;
        };
        CHECK(countOf("makeScrollPage(") == 7); // one per page
        CHECK(countOf("settings_table::fitToContent(") == 4);
        CHECK(code.find("setMinimumHeight(150)") == std::string::npos);
        CHECK(code.find("setMinimumHeight(180)") == std::string::npos);
        // Context-menu shortcut hints (boss 2026-12-29):
        // tab-separated right-aligned hints, no parenthesised
        // form; stop/resume hint only on the focused chat.
        CHECK(code.find("停止会话…\\tCtrl+Shift+X") != std::string::npos);
        CHECK(code.find("恢复会话\\tCtrl+Shift+R") != std::string::npos);
        CHECK(code.find("关闭标签\\tAlt+W") != std::string::npos);
        CHECK(code.find("(Alt+W)") == std::string::npos);
        CHECK(code.find("(Ctrl+Shift+Z)") == std::string::npos);
        // Close-tab default Alt+W, stop removes tab (2027-01-01).
        CHECK(code.find("Alt+F") == std::string::npos);
        CHECK(code.find("并关闭其标签") != std::string::npos);
        // Stop/archive confirm (boss 2027-01-02): Settings
        // checkbox and dialog 不再询问 share one property --
        // both surfaces reference the shared key constant,
        // neither hard-codes the literal key.
        CHECK(code.find("停止/归档会话前确认") != std::string::npos);
        CHECK(countOf("kConfirmStopArchiveKey") >= 2);
        CHECK(code.find("window/confirmStopArchive") ==
              std::string::npos);
        CHECK(code.find("confirmStopArchive(this, \"停止会话\"") !=
              std::string::npos);
        CHECK(code.find("confirmStopArchive(this, \"归档会话\"") !=
              std::string::npos);
    }
#endif
    CHECK(std::string(kConfirmStopArchiveKey) ==
          "window/confirmStopArchive");
    CHECK(kConfirmStopArchiveDefault);
    // Account user/login status (boss 2026-12-31).
    CHECK(accountSignedIn("connected"));
    CHECK(accountSignedIn("paused"));
    CHECK(!accountSignedIn("off"));
    CHECK(!accountSignedIn("enrolling"));
    CHECK(loginStatusText("connected", true) == "已登录");
    CHECK(loginStatusText("connected", false) ==
          "已登录（用户信息未返回）");
    CHECK(loginStatusText("enrolling", false) ==
          "登录中（等待授权）");
    CHECK(loginStatusText("confirming", true) ==
          "登录中（等待确认）");
    CHECK(loginStatusText("off", false) == "未登录");
    CHECK(loginStatusText("", false) == "未登录");
    CHECK(loginStatusText("stopped", false) == "未登录（已停止）");
    CHECK(remoteConnectionText("connected") == "已连接");
    CHECK(remoteConnectionText("reconnecting") == "重连中");
    CHECK(remoteConnectionText("paused") == "已暂停");
    CHECK(remoteConnectionText("off") == "未连接");
    CHECK(accountUserText("Boss", "boss") == "Boss（boss）");
    CHECK(accountUserText("", "boss") == "boss");
    CHECK(accountUserText("boss", "boss") == "boss");
    CHECK(accountUserText("", "") == "");
    // Two modes only (boss 2027-01-02).
    CHECK(modeIndex("builtin") == 0);
    CHECK(modeIndex("official") == 1);
    CHECK(modeIndex("") == 1);
    CHECK(modeIndex("bogus") == 1);
    CHECK(modeName(0) == "builtin");
    CHECK(modeName(1) == "official");
    CHECK(modeName(7) == "official");
    // Legacy backend names (QSettings mirrors).
    CHECK(backendIndex("official") == 0);
    CHECK(backendIndex("own") == 1);
    CHECK(backendIndex("") == 0);
    CHECK(backendIndex("bogus") == 0);
    CHECK(backendName(0) == "official");
    CHECK(backendName(1) == "own");
    CHECK(backendName(7) == "official");
    CHECK(localBackendText("own") == "自有 daemon");
    CHECK(localBackendText("official") == "本地进程");
    // Own enrollment section shaping.
    CHECK(enrollmentStatusText("idle", false, false) == "未注册");
    CHECK(enrollmentStatusText("", false, false) == "未注册");
    CHECK(enrollmentStatusText("starting", false, false)
              .find("申请注册") != std::string::npos);
    CHECK(enrollmentStatusText("awaitingApproval", false, false)
              .find("网页授权") != std::string::npos);
    CHECK(enrollmentStatusText("confirmingAccount", false, false)
              .find("确认账号") != std::string::npos);
    CHECK(enrollmentStatusText("enrolled", false, true) ==
          "已注册（已激活）");
    CHECK(enrollmentStatusText("enrolled", true, true) ==
          "已注册（relay 已暂停）");
    CHECK(enrollmentStatusText("enrolled", false, false)
              .find("未激活") != std::string::npos);
    CHECK(enrollmentStatusText("signingOut", false, false)
              .find("注销") != std::string::npos);
    {
        auto b = enrollmentButtons("idle", false, false);
        CHECK(b.start && b.refresh && !b.cancel && !b.signOut);
        b = enrollmentButtons("awaitingApproval", false, true);
        CHECK(!b.start && b.openUrl && b.cancel && !b.confirm);
        b = enrollmentButtons("awaitingApproval", false, false);
        CHECK(!b.openUrl && b.cancel);
        b = enrollmentButtons("starting", false, false);
        CHECK(b.cancel && !b.start);
        b = enrollmentButtons("confirmingAccount", false, false);
        CHECK(b.confirm && b.reject && !b.cancel && !b.signOut);
        b = enrollmentButtons("enrolled", false, false);
        CHECK(b.pause && !b.resume && b.signOut && !b.start);
        b = enrollmentButtons("enrolled", true, false);
        CHECK(!b.pause && b.resume && b.signOut);
        b = enrollmentButtons("signingOut", false, false);
        CHECK(b.refresh && !b.start && !b.signOut && !b.cancel);
        b = enrollmentButtons("error", false, false);
        CHECK(b.start && b.refresh);
    }
    // Link pairing window shaping.
    CHECK(pairingLinkStatusText("closed", false)
              .find("未打开") != std::string::npos);
    CHECK(pairingLinkStatusText("open", true)
              .find("只能用一次") != std::string::npos);
    CHECK(pairingLinkStatusText("open", false)
              .find("重新生成") != std::string::npos);
    CHECK(pairingLinkStatusText("error", false)
              .find("失败") != std::string::npos);
    // Host PIN status shaping (never the PIN itself).
    CHECK(pairingPinStatusText(false, false)
              .find("未设置") != std::string::npos);
    CHECK(pairingPinStatusText(true, false)
              == "配对 PIN：已设置");
    CHECK(pairingPinStatusText(true, true)
              .find("已锁定") != std::string::npos);
    if (failures == 0)
        std::printf("settings_logic_test: all checks passed\n");
    return failures == 0 ? 0 : 1;
}
