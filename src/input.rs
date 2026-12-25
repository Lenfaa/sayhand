//! The lowest layer: single mouse and keyboard events. `RealInput` is the only place in the program that calls SendInput.
use crate::action::Action;
use crate::keys::{ALT, CTRL, SHIFT, WIN, extended};
use crate::sim::Sim;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, POINT};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WindowFromPoint,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// The pointer here is the user's own one. Every call returns false when Windows refused the event (for example the target window runs as administrator).
pub trait InputSink: Send {
    fn cursor(&self) -> (i32, i32);
    fn move_to(&mut self, x: i32, y: i32) -> bool;
    fn button(&mut self, b: Button, down: bool) -> bool;
    fn key(&mut self, vk: u16, down: bool) -> bool;
    fn unicode(&mut self, unit: u16) -> bool;
    fn wheel(&mut self, delta: i32) -> bool;
    /// Identity of the window that would receive keys now.
    fn foreground(&self) -> u64;
    /// Let go of everything still held down, except these.
    fn release_but(&mut self, keys: &[u16], button: Option<Button>);
    /// The window in front runs as administrator and we do not: Windows would drop our input without any error.
    fn out_of_reach(&self) -> bool {
        false
    }
    /// The same for the window under a point: a click goes there, whichever window is in front.
    fn out_of_reach_at(&self, _x: i32, _y: i32) -> bool {
        self.out_of_reach()
    }
    /// The user physically holds ctrl, alt, shift or win. What we hold down ourselves does not count.
    fn modifiers_held(&self) -> bool {
        false
    }
    /// The user is pressing a mouse button, for example dragging something.
    fn buttons_held(&self) -> bool {
        false
    }
    /// Called after a whole action went through.
    fn finished(&mut self, _a: &Action) {}
    /// The start menu or its search is open and has the keyboard.
    fn start_menu_open(&self) -> bool {
        false
    }
}

/// Lower-case path of the program that owns a window, or "".
fn program_of(w: HWND) -> String {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(w, Some(&mut pid));
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let (mut buf, mut n) = ([0u16; 260], 260u32);
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        if ok { String::from_utf16_lossy(&buf[..n as usize]).to_lowercase() } else { String::new() }
    }
}

/// Start and its search belong to these programs in Windows 10 and 11.
pub fn real_start_menu_open() -> bool {
    let path = program_of(unsafe { GetForegroundWindow() });
    ["\\searchhost.exe", "\\startmenuexperiencehost.exe", "\\searchapp.exe"].iter().any(|e| path.ends_with(e))
}

/// The window in front runs as administrator and we do not.
pub fn real_admin_in_front() -> bool {
    !we_are_elevated() && window_elevated(unsafe { GetForegroundWindow() })
}

/// File name of the program in front, for messages to the user.
pub fn real_front_title() -> String {
    let mut t = [0u16; 256];
    let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(GetForegroundWindow(), &mut t) };
    String::from_utf16_lossy(&t[..n.max(0) as usize])
}

fn window_elevated(w: HWND) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
    pid != 0 && process_elevated(pid)
}

/// Where the user's mouse pointer is, and which mouse buttons and modifier keys are down.
pub fn real_pointer() -> ((i32, i32), Vec<&'static str>) {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    let keys = [
        (VK_LBUTTON.0, "the left mouse button"),
        (VK_RBUTTON.0, "the right mouse button"),
        (VK_MBUTTON.0, "the middle mouse button"),
        (CTRL, "ctrl"),
        (ALT, "alt"),
        (SHIFT, "shift"),
        (WIN, "win"),
    ];
    ((p.x, p.y), keys.iter().filter(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0).map(|k| k.1).collect())
}

/// How long neither mouse nor keyboard has been touched.
pub fn real_untouched() -> Duration {
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    match unsafe { GetLastInputInfo(&mut i) }.as_bool() {
        true => Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(i.dwTime).into()),
        // not known, so nobody is taken to be away
        false => Duration::ZERO,
    }
}

pub fn real_foreground() -> u64 {
    unsafe { GetForegroundWindow().0 as u64 }
}

fn token_elevated(process: HANDLE) -> windows::core::Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let (mut e, mut n) = (TOKEN_ELEVATION::default(), 0);
        let r = GetTokenInformation(token, TokenElevation, Some((&raw mut e).cast()), size_of::<TOKEN_ELEVATION>() as u32, &mut n);
        let _ = CloseHandle(token);
        r.map(|_| e.TokenIsElevated != 0)
    }
}

pub fn we_are_elevated() -> bool {
    token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)
}

/// Being refused the answer is an answer too: only a more privileged process can refuse.
fn process_elevated(pid: u32) -> bool {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let r = token_elevated(p).unwrap_or(true);
        let _ = CloseHandle(p);
        r
    }
}

#[derive(Default)]
pub struct RealInput {
    held: Vec<u16>,
    buttons: Vec<Button>,
}

fn send(inputs: &[INPUT]) -> bool {
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) == inputs.len() as u32 }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> bool {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    send(&[INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }])
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

/// Absolute coordinates run from 0 to 65535 over the whole virtual desktop.
fn normalized(v: i32, origin: i32, size: i32) -> i32 {
    (((v - origin) as f64 + 0.5) * 65536.0 / size.max(1) as f64) as i32
}

impl InputSink for RealInput {
    fn cursor(&self) -> (i32, i32) {
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn move_to(&mut self, x: i32, y: i32) -> bool {
        let m = |i| unsafe { GetSystemMetrics(i) };
        let nx = normalized(x, m(SM_XVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN));
        let ny = normalized(y, m(SM_YVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN));
        if !mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0) {
            return false;
        }
        // the event travels through the input queue; never press a button before the pointer has really arrived
        let t = Instant::now();
        while self.cursor() != (x, y) {
            if t.elapsed() > Duration::from_millis(20) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn button(&mut self, b: Button, down: bool) -> bool {
        self.buttons.retain(|&h| h != b);
        if down {
            self.buttons.push(b);
        }
        let f = match (b, down) {
            (Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (Button::Left, false) => MOUSEEVENTF_LEFTUP,
            (Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (Button::Right, false) => MOUSEEVENTF_RIGHTUP,
            (Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        mouse(f, 0, 0, 0)
    }

    fn key(&mut self, vk: u16, down: bool) -> bool {
        self.held.retain(|&h| h != vk);
        if down {
            self.held.push(vk);
        }
        let mut f = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
        if extended(vk) {
            f |= KEYEVENTF_EXTENDEDKEY;
        }
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        send(&[keyboard(vk, scan, f)])
    }

    fn unicode(&mut self, unit: u16) -> bool {
        send(&[keyboard(0, unit, KEYEVENTF_UNICODE), keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)])
    }

    fn wheel(&mut self, delta: i32) -> bool {
        mouse(MOUSEEVENTF_WHEEL, 0, 0, delta)
    }

    fn foreground(&self) -> u64 {
        real_foreground()
    }

    fn out_of_reach(&self) -> bool {
        real_admin_in_front()
    }

    fn out_of_reach_at(&self, x: i32, y: i32) -> bool {
        let w = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
        !we_are_elevated() && window_elevated(w)
    }

    fn modifiers_held(&self) -> bool {
        [CTRL, ALT, SHIFT, WIN].iter().any(|k| !self.held.contains(k) && unsafe { GetAsyncKeyState(*k as i32) } < 0)
    }

    fn start_menu_open(&self) -> bool {
        real_start_menu_open()
    }

    fn buttons_held(&self) -> bool {
        let all = [(Button::Left, VK_LBUTTON), (Button::Right, VK_RBUTTON), (Button::Middle, VK_MBUTTON)];
        all.iter().any(|(b, k)| !self.buttons.contains(b) && unsafe { GetAsyncKeyState(k.0 as i32) } < 0)
    }

    fn release_but(&mut self, keys: &[u16], button: Option<Button>) {
        for k in self.held.clone().into_iter().rev().filter(|k| !keys.contains(k)) {
            self.key(k, false);
        }
        for b in self.buttons.clone().into_iter().filter(|b| button != Some(*b)) {
            self.button(b, false);
        }
    }
}

impl Drop for RealInput {
    fn drop(&mut self) {
        self.release_but(&[], None);
    }
}

/// Record-only body: same timing and checks, but no event reaches Windows. With a simulator, the fake desktop reacts.
pub struct DryInput {
    pub sim: Option<Arc<Sim>>,
}

impl InputSink for DryInput {
    fn cursor(&self) -> (i32, i32) {
        if self.sim.is_some() { (960, 540) } else { RealInput::default().cursor() }
    }
    fn move_to(&mut self, _: i32, _: i32) -> bool {
        true
    }
    fn button(&mut self, _: Button, _: bool) -> bool {
        true
    }
    fn key(&mut self, _: u16, _: bool) -> bool {
        true
    }
    fn unicode(&mut self, _: u16) -> bool {
        true
    }
    fn wheel(&mut self, _: i32) -> bool {
        true
    }
    fn foreground(&self) -> u64 {
        self.sim.as_ref().map_or_else(real_foreground, |s| s.foreground())
    }
    fn release_but(&mut self, _: &[u16], _: Option<Button>) {}
    fn start_menu_open(&self) -> bool {
        self.sim.as_ref().map_or_else(real_start_menu_open, |s| s.start_menu_open())
    }
    // record-only on the real screen never reaches any window, so only the pretend desktop has administrator windows
    fn out_of_reach(&self) -> bool {
        self.sim.as_ref().is_some_and(|s| s.admin())
    }
    fn out_of_reach_at(&self, x: i32, y: i32) -> bool {
        self.sim.as_ref().is_some_and(|s| s.admin_at(x, y))
    }
    fn finished(&mut self, a: &Action) {
        if let Some(s) = &self.sim {
            s.apply(a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevation_of_known_processes() {
        assert_eq!(process_elevated(std::process::id()), we_are_elevated());
        // pid 4 is the Windows kernel, always out of reach for a normal program
        assert!(process_elevated(4) || we_are_elevated());
    }

    #[test]
    fn absolute_coordinates_hit_the_same_pixel() {
        // Windows maps back with v * size / 65536
        for (origin, size) in [(0, 1920), (0, 3840), (-1920, 4480), (0, 1080)] {
            for v in [origin, origin + 1, origin + size / 3, origin + size - 1] {
                let back = origin + (normalized(v, origin, size) as i64 * size as i64 / 65536) as i32;
                assert_eq!(back, v, "origin {origin} size {size}");
            }
        }
    }
}
