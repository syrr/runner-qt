use std::io::{self, Write};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Console::*;

pub fn size() -> io::Result<(u16, u16)> {
    unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        let r = info.srWindow;
        Ok((
            ((r.Right - r.Left + 1) as u16).clamp(20, 512),
            ((r.Bottom - r.Top + 1) as u16).clamp(8, 256),
        ))
    }
}

pub struct RawMode {
    input: HANDLE,
    output: HANDLE,
    old_input: u32,
    old_output: u32,
}

impl RawMode {
    pub fn enter() -> io::Result<Self> {
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let output = GetStdHandle(STD_OUTPUT_HANDLE);
            let (mut old_input, mut old_output) = (0, 0);
            if GetConsoleMode(input, &mut old_input) == 0 || GetConsoleMode(output, &mut old_output) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mode = Self { input, output, old_input, old_output };
            let flags = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS;
            let vt = ENABLE_PROCESSED_OUTPUT
                | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                | ENABLE_WRAP_AT_EOL_OUTPUT
                | DISABLE_NEWLINE_AUTO_RETURN;
            if SetConsoleMode(output, old_output | vt) == 0 || SetConsoleMode(input, flags) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(mode)
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x18\x1b[?2026l\x1b[?1049l\x1b[?1l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[0m\r\n");
        let _ = out.flush();
        unsafe {
            SetConsoleMode(self.input, self.old_input);
            SetConsoleMode(self.output, self.old_output);
        }
    }
}

// Windows console stdout requires complete UTF-8 sequences. A daemon frame
// can end in the middle of a codepoint, even at the end of the snapshot.
pub struct Terminal {
    pending: Vec<u8>,
    original_title: Vec<u16>,
    filter: TitleFilter,
}

impl Terminal {
    pub fn new(title: &str) -> io::Result<Self> {
        let mut original_title = vec![0u16; 32768];
        let title: Vec<u16> =
            title.chars().take(240).collect::<String>().encode_utf16().chain(Some(0)).collect();
        unsafe {
            let len = GetConsoleTitleW(original_title.as_mut_ptr(), original_title.len() as u32);
            if SetConsoleTitleW(title.as_ptr()) == 0 {
                return Err(io::Error::last_os_error());
            }
            original_title.truncate(len as usize);
        }
        original_title.push(0);
        Ok(Self { pending: Vec::new(), original_title, filter: TitleFilter::default() })
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            SetConsoleTitleW(self.original_title.as_ptr());
        }
    }
}

// Drop application title changes (OSC 0/2) even across pipe frames.
// Keep all other controls, including OSC 8 links, byte-for-byte.
#[derive(Default)]
struct TitleFilter {
    prefix: Vec<u8>,
    skipping: bool,
}

impl TitleFilter {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            if self.skipping && !self.prefix.is_empty() {
                self.skipping = false;
                if b == b'\\' {
                    self.prefix.clear();
                    continue;
                }
            }
            if self.skipping {
                if b == 0x1b {
                    self.prefix.push(b);
                }
                if matches!(b, 7 | 0x18 | 0x1a) {
                    self.skipping = false;
                }
                continue;
            }
            if self.prefix.is_empty() && b != 0x1b {
                out.push(b);
                continue;
            }
            self.prefix.push(b);
            match self.prefix.as_slice() {
                b"\x1b" | b"\x1b]" | b"\x1b]0" | b"\x1b]2" => continue,
                b"\x1b]0;" | b"\x1b]2;" => self.skipping = true,
                _ => out.extend_from_slice(&self.prefix),
            }
            self.prefix.clear();
        }
    }
}

impl Write for Terminal {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.filter.feed(bytes, &mut self.pending);
        let mut out = io::stdout().lock();
        let mut rest = self.pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(_) => {
                    out.write_all(rest)?;
                    rest = &[];
                    break;
                }
                Err(e) => {
                    out.write_all(&rest[..e.valid_up_to()])?;
                    rest = &rest[e.valid_up_to()..];
                    let Some(n) = e.error_len() else { break };
                    out.write_all("�".as_bytes())?;
                    rest = &rest[n..];
                }
            }
        }
        self.pending.drain(..self.pending.len() - rest.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

#[repr(C)]
#[derive(Default)]
struct Replay {
    screen: *mut u8,
    screen_len: usize,
    tail: *mut u8,
    tail_len: usize,
    alternate: bool,
}

#[link(name = "runner_snapshot", kind = "static")]
extern "C" {
    fn runner_snapshot(data: *const u8, len: usize, out: *mut Replay) -> i32;
}

#[link(name = "ghostty-vt-static", kind = "static")]
#[link(name = "ntdll")]
extern "C" {
    fn ghostty_free(allocator: *const std::ffi::c_void, buf: *mut u8, len: usize);
}

impl Drop for Replay {
    fn drop(&mut self) {
        unsafe {
            ghostty_free(std::ptr::null(), self.screen, self.screen_len);
            ghostty_free(std::ptr::null(), self.tail, self.tail_len);
        }
    }
}

impl runner_qt_core::term::Screen for Terminal {
    fn restore(&mut self, snapshot: &[u8]) -> io::Result<()> {
        let mut replay = Replay::default();
        let rc = unsafe { runner_snapshot(snapshot.as_ptr(), snapshot.len(), &mut replay) };
        if rc != 0 {
            return Err(io::Error::other(format!("本机会话快照转换失败（Ghostty {rc}）")));
        }
        if replay.alternate {
            self.write_all(b"\x1b[?1049h")?;
        }
        for (ptr, len) in [(replay.screen, replay.screen_len), (replay.tail, replay.tail_len)] {
            if len > 0 {
                // Owned by replay until write_all returns, including on errors.
                self.write_all(unsafe { std::slice::from_raw_parts(ptr, len) })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppress_titles_only_even_if_split() {
        let input = b"a\x1b]0;dev\x07b\x1b]2;test\x1b\\\x1b[1m\x1b]8;;https://example.org\x07c";
        let mut out = Vec::new();
        let mut filter = TitleFilter::default();
        for chunk in input.chunks(1) {
            filter.feed(chunk, &mut out);
        }
        assert_eq!(out, b"ab\x1b[1m\x1b]8;;https://example.org\x07c");
    }

    #[test]
    fn malformed_binary_is_not_printed_as_vt() {
        let mut replay = Replay::default();
        let data = b"not a snapshot";
        assert_ne!(unsafe { runner_snapshot(data.as_ptr(), data.len(), &mut replay) }, 0);
    }
}
