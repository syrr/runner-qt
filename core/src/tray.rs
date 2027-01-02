//! Daemon tray icon (boss ruling 2027-01-02, superseding
//! the earlier no-tray rule from the GUI-only era).
//!
//! The tray lives in the `--daemon` process, not the GUI:
//! the daemon is the resident process whose invisibility
//! was the problem ("关闭主界面后进程没有退出"), so the
//! icon must survive GUI close. Plain Win32
//! `Shell_NotifyIcon` on a dedicated thread with a
//! message-only window; the daemon gains no Qt/GUI
//! dependency. Menu is deliberately three things only:
//! status line, 打开主界面 (launch this exe without
//! `--daemon`; the GUI single-instance guard wakes an
//! already-open window), and 退出 (boss 2027-01-02:
//! confirmation dialog with 保持后台运行 / 完全退出 /
//! 取消; 完全退出 closes the GUI via a `closeGui`
//! broadcast, then stops the daemon through the same
//! shutdown command as Settings stop / `--daemon-stop`,
//! ending every own session). The earlier standalone
//! 停止 daemon item merged into 完全退出 -- same
//! shutdown, one less duplicate entry. Closing the GUI
//! still leaves the daemon running, unchanged.
//!
//! Duplicate icons: the icon is registered with a fixed
//! GUID, so a second daemon process (which is about to
//! fail binding the pipe anyway) cannot add a second
//! icon -- `NIM_ADD` with an already-registered GUID
//! fails and this thread just logs and exits. Explorer
//! restart is handled via the `TaskbarCreated` broadcast
//! (re-add). Non-Windows: no-op stub.

use std::sync::Arc;

use crate::daemon_runtime::Runtime;

/// Tooltip / menu status line. Pure, unit-tested.
pub fn status_text(sessions: usize) -> String {
    format!("RunnerQt daemon 运行中 · 运行中会话 {sessions}")
}

/// 退出 confirmation choice. Pure mapping from dialog
/// button id, unit-tested; the Win32 dialog is a thin
/// shell over this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitChoice {
    /// Close the GUI only; daemon + tray keep running.
    KeepBackground,
    /// Close the GUI and stop the daemon (ends every
    /// own session).
    FullExit,
    /// Do nothing.
    Cancel,
}

pub const EXIT_BTN_KEEP: usize = 1001;
pub const EXIT_BTN_FULL: usize = 1002;
/// IDCANCEL: Esc / dialog close button.
pub const EXIT_BTN_CANCEL: usize = 2;

impl ExitChoice {
    pub fn from_button_id(id: usize) -> ExitChoice {
        match id {
            EXIT_BTN_KEEP => ExitChoice::KeepBackground,
            EXIT_BTN_FULL => ExitChoice::FullExit,
            _ => ExitChoice::Cancel,
        }
    }
}

/// 退出 dialog body. Must state the session cost of
/// 完全退出 with the live running count. Pure.
pub fn exit_dialog_text(sessions: usize) -> String {
    format!(
        "退出 RunnerQt？\n\n\
         保持后台运行：关闭主界面，daemon 与全部会话继续运行。\n\
         完全退出：关闭主界面并停止 daemon，将结束全部自有会话（当前运行中 {sessions} 个）。"
    )
}

#[cfg(windows)]
mod win {
    use super::{
        exit_dialog_text, status_text, ExitChoice,
        EXIT_BTN_CANCEL, EXIT_BTN_FULL, EXIT_BTN_KEEP,
    };
    use crate::daemon_runtime::Runtime;
    use serde_json::json;
    use std::sync::Arc;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{
        HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetDeviceCaps, GetStockObject, DEFAULT_GUI_FONT,
        LOGPIXELSX,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_GUID, NIF_ICON, NIF_MESSAGE,
        NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
    };
    use windows_sys::Win32::UI::Controls::SS_LEFT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW,
        DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, KillTimer,
        LoadIconW, PostMessageW, RegisterClassW,
        RegisterWindowMessageW, SendMessageW,
        SetForegroundWindow, SetTimer, SetWindowLongPtrW,
        TrackPopupMenu, TranslateMessage, BS_DEFPUSHBUTTON,
        BS_PUSHBUTTON, GWLP_USERDATA, HICON, HMENU,
        HWND_MESSAGE, IDI_APPLICATION, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, MSG, SM_CXSCREEN,
        SM_CYSCREEN, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP,
        WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION,
        WS_CHILD, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU,
        WS_TABSTOP, WS_VISIBLE,
    };

    const WM_TRAY: u32 = WM_APP + 1;
    const TIMER_ID: usize = 1;
    const MENU_OPEN: usize = 1;
    const MENU_EXIT: usize = 2;
    /// Fixed icon GUID: second NIM_ADD with the same GUID
    /// fails, which is the duplicate-icon guard.
    const ICON_GUID: GUID = GUID::from_u128(
        0x7271_6461_656d_6f6e_7472_6179_0000_0001,
    );

    struct TrayState {
        runtime: Arc<Runtime>,
        taskbar_created: u32,
        last_tip: String,
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn fill_tip(data: &mut NOTIFYICONDATAW, tip: &str) {
        data.szTip = [0; 128];
        for (dst, src) in data
            .szTip
            .iter_mut()
            .take(127)
            .zip(tip.encode_utf16())
        {
            *dst = src;
        }
    }

    fn notify_data(hwnd: HWND, icon: HICON, tip: &str)
        -> NOTIFYICONDATAW
    {
        let mut data: NOTIFYICONDATAW =
            unsafe { std::mem::zeroed() };
        data.cbSize =
            std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_GUID;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = icon;
        data.guidItem = ICON_GUID;
        fill_tip(&mut data, tip);
        data
    }

    fn load_icon(instance: HINSTANCE) -> HICON {
        // The exe resource script names the brand icon
        // IDI_ICON1 (CMakeLists runner-qt.rc); fall back
        // to the stock application icon rather than no
        // icon at all.
        let name = wide("IDI_ICON1");
        let icon = unsafe {
            LoadIconW(instance, name.as_ptr())
        };
        if icon != 0 {
            return icon;
        }
        unsafe { LoadIconW(0, IDI_APPLICATION) }
    }

    fn add_icon(hwnd: HWND, icon: HICON, tip: &str) -> bool {
        let mut data = notify_data(hwnd, icon, tip);
        let ok = unsafe {
            Shell_NotifyIconW(NIM_ADD, &data) != 0
        };
        if ok {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            unsafe {
                Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
        }
        ok
    }

    fn open_gui() {
        match std::env::current_exe() {
            Ok(exe) => {
                // No --daemon arg: the GUI path. Its
                // single-instance guard wakes an existing
                // window instead of opening a second one.
                if let Err(e) =
                    std::process::Command::new(exe).spawn()
                {
                    eprintln!(
                        "[runner-qt daemon] tray 打开主界面失败: {e}"
                    );
                }
            }
            Err(e) => eprintln!(
                "[runner-qt daemon] tray current_exe: {e}"
            ),
        }
    }

    /// 退出 confirmation: native dialog window with the
    /// exact three choices (MessageBox cannot label its
    /// buttons). Modal message loop on the tray thread;
    /// default button is the safe 保持后台运行.
    struct ExitDialogState {
        choice: ExitChoice,
    }

    unsafe extern "system" fn exit_dlg_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA)
            as *mut ExitDialogState;
        match msg {
            WM_COMMAND => {
                let id = (wparam & 0xffff) as usize;
                if !state_ptr.is_null() {
                    (*state_ptr).choice =
                        ExitChoice::from_button_id(id);
                }
                DestroyWindow(hwnd);
                0
            }
            WM_CLOSE => {
                if !state_ptr.is_null() {
                    (*state_ptr).choice = ExitChoice::Cancel;
                }
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn confirm_exit(sessions: usize) -> ExitChoice {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("RunnerQtExitDialog");
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(exit_dlg_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: 0,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&class);
            // Scale from the primary display DPI; the
            // dialog is small and text-led.
            let hdc = windows_sys::Win32::Graphics::Gdi::GetDC(0);
            let dpi = if hdc != 0 {
                let d = GetDeviceCaps(hdc, LOGPIXELSX as i32);
                windows_sys::Win32::Graphics::Gdi::ReleaseDC(0, hdc);
                if d > 0 { d } else { 96 }
            } else {
                96
            };
            let s = |v: i32| v * dpi / 96;
            let (w, h) = (s(460), s(190));
            let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
            let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
            let title = wide("退出 RunnerQt");
            let hwnd = CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                x,
                y,
                w,
                h,
                0,
                0,
                instance,
                std::ptr::null(),
            );
            if hwnd == 0 {
                return ExitChoice::Cancel;
            }
            let state = Box::new(ExitDialogState {
                choice: ExitChoice::Cancel,
            });
            let state_ptr = Box::into_raw(state);
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                state_ptr as isize,
            );
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let mut add = |class: &str,
                           text: &str,
                           style: u32,
                           id: usize,
                           cx: i32,
                           cy: i32,
                           cw: i32,
                           ch: i32|
             -> HWND {
                let cls = wide(class);
                let txt = wide(text);
                let child = CreateWindowExW(
                    0,
                    cls.as_ptr(),
                    txt.as_ptr(),
                    WS_CHILD | WS_VISIBLE | style,
                    s(cx),
                    s(cy),
                    s(cw),
                    s(ch),
                    hwnd,
                    id as _,
                    instance,
                    std::ptr::null(),
                );
                if child != 0 {
                    SendMessageW(
                        child,
                        WM_SETFONT,
                        font as WPARAM,
                        1,
                    );
                }
                child
            };
            add(
                "STATIC",
                &exit_dialog_text(sessions),
                SS_LEFT as u32,
                0,
                16,
                14,
                428,
                96,
            );
            let keep = add(
                "BUTTON",
                "保持后台运行",
                BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
                EXIT_BTN_KEEP,
                16,
                122,
                128,
                30,
            );
            add(
                "BUTTON",
                "完全退出",
                BS_PUSHBUTTON as u32 | WS_TABSTOP,
                EXIT_BTN_FULL,
                156,
                122,
                128,
                30,
            );
            add(
                "BUTTON",
                "取消",
                BS_PUSHBUTTON as u32 | WS_TABSTOP,
                EXIT_BTN_CANCEL,
                296,
                122,
                128,
                30,
            );
            SetForegroundWindow(hwnd);
            if keep != 0 {
                SetFocus(keep);
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let choice = (*state_ptr).choice;
            drop(Box::from_raw(state_ptr));
            choice
        }
    }

    /// Close the GUI window(s) via pipe broadcast; the
    /// GUI's onEvent handles `closeGui`. External
    /// (paired-device) peers never see broadcasts.
    fn close_gui(state: &TrayState) {
        state.runtime.broadcast_event(json!({
            "event": "closeGui",
            "host": "local",
        }));
    }

    fn show_menu(hwnd: HWND, state: &TrayState) {
        unsafe {
            let menu: HMENU = CreatePopupMenu();
            if menu == 0 {
                return;
            }
            let status =
                wide(&status_text(state.runtime.running_session_count()));
            AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                status.as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let open = wide("打开主界面");
            AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let exit = wide("退出…");
            AppendMenuW(menu, MF_STRING, MENU_EXIT, exit.as_ptr());
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            // Required so the menu dismisses on click-away.
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                std::ptr::null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            match cmd as usize {
                MENU_OPEN => open_gui(),
                MENU_EXIT => {
                    match confirm_exit(
                        state.runtime.running_session_count(),
                    ) {
                        ExitChoice::KeepBackground => {
                            // GUI closes; daemon, tray and
                            // sessions keep running.
                            close_gui(state);
                        }
                        ExitChoice::FullExit => {
                            // Close GUI first so it cannot
                            // relaunch the daemon on
                            // disconnect, give it a moment
                            // to exit, then the same
                            // shutdown command as Settings
                            // stop / --daemon-stop: snapshot,
                            // kill sessions, stop flag. The
                            // serve loop then returns and
                            // run_daemon_with removes the
                            // icon.
                            close_gui(state);
                            std::thread::sleep(
                                std::time::Duration::from_millis(300),
                            );
                            state.runtime.handle_command(
                                None,
                                &json!({"cmd": "shutdown",
                                        "host": "local"}),
                            );
                        }
                        ExitChoice::Cancel => {}
                    }
                }
                _ => {}
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr =
            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayState;
        if !state_ptr.is_null() {
            let state = &mut *state_ptr;
            if msg == state.taskbar_created {
                // Explorer restarted: icon is gone, re-add.
                let instance = GetModuleHandleW(std::ptr::null());
                let tip =
                    status_text(state.runtime.running_session_count());
                add_icon(hwnd, load_icon(instance), &tip);
                state.last_tip = tip;
                return 0;
            }
            match msg {
                WM_TRAY => {
                    // NOTIFYICON_VERSION_4: event in the
                    // low word of lParam.
                    match (lparam as u32) & 0xffff {
                        WM_RBUTTONUP => show_menu(hwnd, state),
                        WM_LBUTTONDBLCLK => open_gui(),
                        _ => {}
                    }
                    return 0;
                }
                WM_TIMER => {
                    let tip = status_text(
                        state.runtime.running_session_count(),
                    );
                    if tip != state.last_tip {
                        let instance =
                            GetModuleHandleW(std::ptr::null());
                        let data = notify_data(
                            hwnd,
                            load_icon(instance),
                            &tip,
                        );
                        Shell_NotifyIconW(NIM_MODIFY, &data);
                        state.last_tip = tip;
                    }
                    return 0;
                }
                WM_CLOSE => {
                    DestroyWindow(hwnd);
                    return 0;
                }
                WM_DESTROY => {
                    KillTimer(hwnd, TIMER_ID);
                    let data = notify_data(
                        hwnd,
                        0,
                        "",
                    );
                    Shell_NotifyIconW(NIM_DELETE, &data);
                    // GetMessage loop ends via WM_QUIT
                    // posted by the default destroy path
                    // below is not automatic for
                    // message-only windows; post it here.
                    windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub struct TrayHandle {
        hwnd: isize,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn stop(mut self) {
            if self.hwnd != 0 {
                unsafe {
                    PostMessageW(
                        self.hwnd as HWND,
                        WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    pub fn spawn(runtime: Arc<Runtime>) -> TrayHandle {
        let (tx, rx) = std::sync::mpsc::channel::<isize>();
        let join = std::thread::spawn(move || {
            let hwnd = run(runtime, tx);
            let _ = hwnd;
        });
        let hwnd = rx.recv().unwrap_or(0);
        TrayHandle { hwnd, join: Some(join) }
    }

    fn run(
        runtime: Arc<Runtime>,
        tx: std::sync::mpsc::Sender<isize>,
    ) -> isize {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("RunnerQtDaemonTray");
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: 0,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                0,
                instance,
                std::ptr::null(),
            );
            if hwnd == 0 {
                eprintln!(
                    "[runner-qt daemon] tray window 创建失败"
                );
                let _ = tx.send(0);
                return 0;
            }
            let taskbar_created = RegisterWindowMessageW(
                wide("TaskbarCreated").as_ptr(),
            );
            let tip = status_text(runtime.running_session_count());
            let state = Box::new(TrayState {
                runtime,
                taskbar_created,
                last_tip: tip.clone(),
            });
            let state_ptr = Box::into_raw(state);
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                state_ptr as isize,
            );
            if !add_icon(hwnd, load_icon(instance), &tip) {
                // Most likely the GUID is already
                // registered by the real daemon and this
                // process is a duplicate about to fail
                // binding the pipe. No second icon.
                eprintln!(
                    "[runner-qt daemon] tray icon 添加失败（可能已有 daemon 在运行）"
                );
                let _ = tx.send(0);
                DestroyWindow(hwnd);
                drop(Box::from_raw(state_ptr));
                return 0;
            }
            SetTimer(hwnd, TIMER_ID, 5000, None);
            let _ = tx.send(hwnd as isize);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(
                &mut msg,
                0,
                0,
                0,
            ) > 0
            {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            drop(Box::from_raw(state_ptr));
            hwnd as isize
        }
    }
}

#[cfg(windows)]
pub use win::{spawn, TrayHandle};

#[cfg(not(windows))]
pub struct TrayHandle;

#[cfg(not(windows))]
impl TrayHandle {
    pub fn stop(self) {}
}

#[cfg(not(windows))]
pub fn spawn(_runtime: Arc<Runtime>) -> TrayHandle {
    TrayHandle
}

#[cfg(test)]
mod tests {
    use super::{
        exit_dialog_text, status_text, ExitChoice,
        EXIT_BTN_CANCEL, EXIT_BTN_FULL, EXIT_BTN_KEEP,
    };

    #[test]
    fn status_text_reports_session_count() {
        assert_eq!(
            status_text(0),
            "RunnerQt daemon 运行中 · 运行中会话 0"
        );
        assert_eq!(
            status_text(3),
            "RunnerQt daemon 运行中 · 运行中会话 3"
        );
    }

    #[test]
    fn exit_choice_maps_buttons_and_defaults_cancel() {
        assert_eq!(
            ExitChoice::from_button_id(EXIT_BTN_KEEP),
            ExitChoice::KeepBackground
        );
        assert_eq!(
            ExitChoice::from_button_id(EXIT_BTN_FULL),
            ExitChoice::FullExit
        );
        assert_eq!(
            ExitChoice::from_button_id(EXIT_BTN_CANCEL),
            ExitChoice::Cancel
        );
        // Esc / close / unknown ids never exit anything.
        assert_eq!(
            ExitChoice::from_button_id(0),
            ExitChoice::Cancel
        );
        assert_eq!(
            ExitChoice::from_button_id(9999),
            ExitChoice::Cancel
        );
    }

    #[test]
    fn exit_dialog_text_states_session_cost() {
        let text = exit_dialog_text(2);
        assert!(text.contains("保持后台运行"));
        assert!(text.contains("完全退出"));
        assert!(text.contains("结束全部自有会话"));
        assert!(text.contains("运行中 2 个"));
    }
}
