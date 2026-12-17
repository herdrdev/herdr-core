//! Windows console raw mode and input handling (attach, picker).

use std::fs::File;
use std::io::Write;
use std::mem::zeroed;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::ReadFile;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::core::BOOL;

static TERMINATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
    TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
    1
}

/// Ctrl+Break, closing the window, logoff: a flag the input loop sees, so
/// the console is given back.
pub fn catch_termination() {
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
}

pub fn terminated() -> bool {
    TERMINATED.load(std::sync::atomic::Ordering::SeqCst)
}

fn std(which: STD_HANDLE) -> HANDLE {
    unsafe { GetStdHandle(which) }
}

/// Keys as VT bytes in, VT sequences out, nothing cooked.
pub struct RawMode(Option<(u32, u32, u32, u32)>);

impl RawMode {
    pub fn enter() -> RawMode {
        unsafe {
            let (mut input, mut output) = (0u32, 0u32);
            if GetConsoleMode(std(STD_INPUT_HANDLE), &mut input) == 0
                || GetConsoleMode(std(STD_OUTPUT_HANDLE), &mut output) == 0
            {
                return RawMode(None);
            }
            let (cp_out, cp_in) = (GetConsoleOutputCP(), GetConsoleCP());
            let raw_in = (input & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            SetConsoleMode(std(STD_INPUT_HANDLE), raw_in);
            SetConsoleMode(
                std(STD_OUTPUT_HANDLE),
                output | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN,
            );
            // Both ways: keys are read as bytes in the input code page,
            // and the program's console takes UTF-8.
            SetConsoleOutputCP(65001);
            SetConsoleCP(65001);
            RawMode(Some((input, output, cp_out, cp_in)))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some((input, output, cp_out, cp_in)) = self.0 {
            unsafe {
                SetConsoleMode(std(STD_INPUT_HANDLE), input);
                SetConsoleMode(std(STD_OUTPUT_HANDLE), output);
                SetConsoleOutputCP(cp_out);
                SetConsoleCP(cp_in);
            }
        }
    }
}

pub fn stdin() -> std::mem::ManuallyDrop<File> {
    std::mem::ManuallyDrop::new(unsafe { File::from_raw_handle(std(STD_INPUT_HANDLE) as RawHandle) })
}

pub fn stdout() -> std::mem::ManuallyDrop<File> {
    std::mem::ManuallyDrop::new(unsafe { File::from_raw_handle(std(STD_OUTPUT_HANDLE) as RawHandle) })
}

/// False once nobody reads stdout anymore (a closed pipe).
pub fn out(bytes: &[u8]) -> bool {
    !matches!(stdout().write_all(bytes), Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe)
}

pub fn window_size() -> (u16, u16) {
    unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = zeroed();
        if GetConsoleScreenBufferInfo(std(STD_OUTPUT_HANDLE), &mut info) != 0 {
            let w = info.srWindow;
            return ((w.Right - w.Left + 1) as u16, (w.Bottom - w.Top + 1) as u16);
        }
    }
    (80, 24)
}

/// Waits up to `ms` for keys; returns what arrived (empty: nothing yet,
/// None: input closed). Console events that aren't keys (focus, resize,
/// mouse) wake the wait without bytes: those are taken off and skipped.
pub fn read_stdin(ms: i32) -> Option<Vec<u8>> {
    unsafe {
        let h = std(STD_INPUT_HANDLE);
        if WaitForSingleObject(h, ms.max(0) as u32) != WAIT_OBJECT_0 {
            return Some(Vec::new());
        }
        let mut mode = 0u32;
        if GetConsoleMode(h, &mut mode) != 0 {
            let mut events: [INPUT_RECORD; 32] = zeroed();
            let mut n = 0u32;
            if PeekConsoleInputW(h, events.as_mut_ptr(), events.len() as u32, &mut n) == 0 {
                return None;
            }
            // Shift, Ctrl, Alt, Win or a lock key alone type nothing, and
            // ReadFile would wait for a key that does. (Arrows count: VT
            // mode turns them into bytes as they are read.)
            let modifier = |vk: u16| matches!(vk, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0x90 | 0x91 | 0xA0..=0xA5);
            let key = events[..n as usize].iter().any(|e| {
                e.EventType == KEY_EVENT as u16
                    && e.Event.KeyEvent.bKeyDown != 0
                    && !modifier(e.Event.KeyEvent.wVirtualKeyCode)
            });
            if !key {
                ReadConsoleInputW(h, events.as_mut_ptr(), n, &mut n);
                return Some(Vec::new());
            }
        }
        let mut buf = [0u8; 8192];
        let mut got = 0u32;
        if ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut got, null_mut()) == 0 || got == 0 {
            return None;
        }
        Some(buf[..got as usize].to_vec())
    }
}
