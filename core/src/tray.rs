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
//! already-open window), and 停止 daemon (MessageBox
//! confirmation first -- stopping kills every own
//! session, same semantics as Settings stop /
//! `--daemon-stop`). Closing the GUI still leaves the
//! daemon running, unchanged.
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

#[cfg(windows)]
mod win {
    use super::status_text;
    use crate::daemon_runtime::Runtime;
    use serde_json::json;
    use std::sync::Arc;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{
        HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_GUID, NIF_ICON, NIF_MESSAGE,
        NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW,
        DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW,
        GetWindowLongPtrW, KillTimer, LoadIconW, MessageBoxW,
        PostMessageW, RegisterClassW, RegisterWindowMessageW,
        SetForegroundWindow, SetTimer, SetWindowLongPtrW,
        TrackPopupMenu, TranslateMessage, GWLP_USERDATA,
        HICON, HMENU, HWND_MESSAGE, IDI_APPLICATION, IDYES,
        MB_ICONWARNING, MB_SETFOREGROUND, MB_YESNO,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP,
        WM_TIMER, WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_APP + 1;
    const TIMER_ID: usize = 1;
    const MENU_OPEN: usize = 1;
    const MENU_STOP: usize = 2;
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

    fn confirm_stop(hwnd: HWND, sessions: usize) -> bool {
        let text = wide(&format!(
            "停止 daemon 将结束全部自有会话（当前运行中 {sessions} 个），确定？"
        ));
        let caption = wide("RunnerQt daemon");
        unsafe {
            MessageBoxW(
                hwnd,
                text.as_ptr(),
                caption.as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND,
            ) == IDYES
        }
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
            let stop = wide("停止 daemon（结束自有会话）");
            AppendMenuW(menu, MF_STRING, MENU_STOP, stop.as_ptr());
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
                MENU_STOP => {
                    if confirm_stop(
                        hwnd,
                        state.runtime.running_session_count(),
                    ) {
                        // Same shutdown command as Settings
                        // stop / --daemon-stop: snapshot,
                        // kill sessions, stop flag. The
                        // serve loop then returns and
                        // run_daemon_with removes the icon.
                        state.runtime.handle_command(
                            None,
                            &json!({"cmd": "shutdown",
                                    "host": "local"}),
                        );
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
    use super::status_text;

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
}
