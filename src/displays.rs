//! The displays, which one is being looked at, and when to look at another one.
//! Only one display is captured and shown to the model at a time; it follows the window in front unless the model chose one itself.
use std::sync::{Arc, Mutex, RwLock};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect, IsIconic};
use windows::core::BOOL;

/// One display, in physical pixels of the virtual desktop. The primary one starts at (0, 0); others may start at negative values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// Windows scaling in percent.
    pub scale: u32,
    pub primary: bool,
}

impl Display {
    fn overlap(&self, r: (i32, i32, i32, i32)) -> i64 {
        let w = (r.2.min(self.x + self.w as i32) - r.0.max(self.x)).max(0) as i64;
        let h = (r.3.min(self.y + self.h as i32) - r.1.max(self.y)).max(0) as i64;
        w * h
    }
}

/// The primary display first, the others from left to right and top to bottom, so that numbers stay the same between runs.
pub fn sorted(mut v: Vec<Display>) -> Vec<Display> {
    v.sort_by_key(|d| (!d.primary, d.x, d.y));
    v
}

unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
    let out = unsafe { &mut *(out.0 as *mut Vec<Display>) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        let r = info.rcMonitor;
        let (mut dx, mut dy) = (96, 96);
        let _ = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
        out.push(Display {
            x: r.left,
            y: r.top,
            w: (r.right - r.left) as u32,
            h: (r.bottom - r.top) as u32,
            scale: dx * 100 / 96,
            primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    true.into()
}

pub fn list() -> Vec<Display> {
    let mut v: Vec<Display> = vec![];
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut v as isize)) };
    sorted(v)
}

/// Windows that belong to no display in particular: the desktop itself and the taskbars.
fn spans_all(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// The display that holds most of the window.
pub fn holding(displays: &[Display], r: (i32, i32, i32, i32)) -> Option<usize> {
    let (i, d) = displays.iter().enumerate().max_by_key(|(_, d)| d.overlap(r))?;
    (d.overlap(r) > 0).then_some(i)
}

/// The window in front and the display it is on, if it is on one.
pub fn front(displays: &[Display]) -> (u64, Option<usize>) {
    unsafe {
        let h = GetForegroundWindow();
        let mut name = [0u16; 64];
        let n = GetClassNameW(h, &mut name) as usize;
        let mut r = RECT::default();
        if h == HWND::default() || IsIconic(h).as_bool() || spans_all(&String::from_utf16_lossy(&name[..n])) || GetWindowRect(h, &mut r).is_err() {
            return (h.0 as u64, None);
        }
        (h.0 as u64, holding(displays, (r.left, r.top, r.right, r.bottom)))
    }
}

pub fn name_zh(displays: &[Display], i: usize) -> String {
    match (displays.len(), i) {
        (_, 0) => "主屏".into(),
        (2, 1) => "副屏".into(),
        _ => format!("第 {} 块屏", i + 1),
    }
}

fn side(d: &Display, of: &Display) -> &'static str {
    let (cx, cy) = (d.x + d.w as i32 / 2, d.y + d.h as i32 / 2);
    let (ox, oy) = (of.x + of.w as i32 / 2, of.y + of.h as i32 / 2);
    if (cx - ox).abs() >= (cy - oy).abs() {
        if cx < ox { "left of" } else { "right of" }
    } else if cy < oy {
        "above"
    } else {
        "below"
    }
}

/// One line for the model. Empty with a single display, so that nothing changes there.
pub fn layout(displays: &[Display], now: usize) -> String {
    if displays.len() < 2 {
        return String::new();
    }
    let mut parts = vec![];
    for (i, d) in displays.iter().enumerate() {
        let mut s = format!("screen {} is {}x{}", i + 1, d.w, d.h);
        if d.primary {
            s += " (primary: taskbar with the start button, desktop icons)";
        } else {
            s += &format!(", {} screen 1", side(d, &displays[0]));
        }
        parts.push(s);
    }
    format!(
        "Screens: {}. You see screen {}. Windows can open on any screen; if what you need is not on this one, call switch_display.",
        parts.join("; "),
        now + 1
    )
}

/// Which display is captured. Shared by the capture thread, the executor and the main loop.
pub struct View {
    displays: RwLock<Arc<Vec<Display>>>,
    want: AtomicUsize,
    /// The window in front and its display, as last seen.
    seen: Mutex<Option<(u64, Option<usize>)>>,
    /// Never followed: the console this program runs in.
    ignore: u64,
}

impl View {
    pub fn new(displays: Vec<Display>, ignore: u64) -> Self {
        let displays = if displays.is_empty() { vec![Display { x: 0, y: 0, w: 1920, h: 1080, scale: 100, primary: true }] } else { displays };
        Self { displays: RwLock::new(Arc::new(displays)), want: AtomicUsize::new(0), seen: Mutex::new(None), ignore }
    }

    pub fn displays(&self) -> Arc<Vec<Display>> {
        self.displays.read().unwrap().clone()
    }

    /// Display scaling, 1.0 at 100 %.
    pub fn scale(&self, i: usize) -> f32 {
        self.displays().get(i).map_or(1.0, |d| d.scale as f32 / 100.0)
    }

    /// The displays as they are now: plugged in or out, turned, moved, another resolution or scaling. True if anything is different.
    pub fn renew(&self, now: Vec<Display>) -> bool {
        let mut all = self.displays.write().unwrap();
        // none at all: they are switched off, and one will be back
        if now.is_empty() || **all == now {
            return false;
        }
        let old = all[self.want()];
        let to = holding(&now, (old.x, old.y, old.x + old.w as i32, old.y + old.h as i32)).unwrap_or(0);
        self.want.store(to, Ordering::Relaxed);
        *self.seen.lock().unwrap() = None;
        *all = Arc::new(now);
        true
    }

    pub fn want(&self) -> usize {
        self.want.load(Ordering::Relaxed)
    }

    /// Chosen on purpose: stays until another window comes to the front or the window moves.
    pub fn switch(&self, i: usize) -> bool {
        let all = self.displays.read().unwrap();
        if i >= all.len() {
            return false;
        }
        self.want.store(i, Ordering::Relaxed);
        true
    }

    /// Called often with the window in front. Moves the view when that window or its display changed.
    pub fn follow(&self, fg: u64, on: Option<usize>) -> Option<usize> {
        let all = self.displays.read().unwrap();
        let mut seen = self.seen.lock().unwrap();
        if *seen == Some((fg, on)) {
            return None;
        }
        *seen = Some((fg, on));
        let d = on.filter(|&d| fg != self.ignore && d < all.len() && d != self.want())?;
        self.want.store(d, Ordering::Relaxed);
        Some(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(x: i32, y: i32, w: u32, h: u32, scale: u32, primary: bool) -> Display {
        Display { x, y, w, h, scale, primary }
    }

    #[test]
    fn the_primary_comes_first_and_windows_belong_to_the_display_holding_most_of_them() {
        // a second display to the left and higher up, with another scaling
        let all = sorted(vec![d(-1920, -300, 1920, 1080, 100, false), d(0, 0, 2560, 1440, 150, true), d(2560, 0, 1280, 1024, 125, false)]);
        assert!(all[0].primary);
        assert_eq!((all[1].x, all[2].x), (-1920, 2560));
        assert_eq!(holding(&all, (-500, 100, 300, 600)), Some(1), "mostly on the left one");
        assert_eq!(holding(&all, (-100, 100, 900, 600)), Some(0));
        assert_eq!(holding(&all, (2600, 900, 2700, 1200)), Some(2));
        assert_eq!(holding(&all, (-5000, -5000, -4000, -4000)), None);
        assert_eq!(name_zh(&all, 0), "主屏");
        assert_eq!(name_zh(&all, 2), "第 3 块屏");
        assert_eq!(name_zh(&all[..2], 1), "副屏");
    }

    #[test]
    fn the_model_hears_about_screens_only_when_there_are_several() {
        let one = [d(0, 0, 2560, 1440, 100, true)];
        assert_eq!(layout(&one, 0), "");
        let two = [d(0, 0, 2560, 1440, 100, true), d(2560, 249, 2560, 1440, 100, false)];
        let l = layout(&two, 1);
        assert!(l.contains("screen 2 is 2560x1440, right of screen 1") && l.contains("You see screen 2"), "{l}");
        let above = [d(0, 0, 1920, 1080, 100, true), d(0, -1080, 1920, 1080, 100, false)];
        assert!(layout(&above, 0).contains("above screen 1"));
    }

    #[test]
    fn the_view_follows_new_windows_but_keeps_a_chosen_display() {
        let v = View::new(vec![d(0, 0, 100, 100, 100, true), d(100, 0, 100, 100, 100, false)], 99);
        assert_eq!(v.follow(99, Some(1)), None, "our own console is never followed");
        assert_eq!(v.follow(1, Some(0)), None, "already there");
        assert_eq!(v.follow(2, Some(1)), Some(1), "a new window on the other display");
        assert_eq!(v.want(), 1);
        assert!(v.switch(0));
        assert_eq!(v.follow(2, Some(1)), None, "the same window: the model's choice stays");
        assert_eq!(v.want(), 0);
        assert_eq!(v.follow(2, None), None, "the desktop or the taskbar say nothing");
        assert_eq!(v.follow(2, Some(1)), Some(1), "the window was moved");
        assert!(!v.switch(5));
        assert_eq!(View::new(vec![], 0).displays().len(), 1);
    }

    #[test]
    fn displays_may_come_go_and_change_while_it_runs() {
        let (main, side) = (d(0, 0, 2560, 1440, 100, true), d(-1920, 0, 1920, 1080, 125, false));
        let v = View::new(vec![main], 0);
        assert!(!v.renew(vec![main]) && !v.renew(vec![]), "nothing new, or all of them off for a moment");
        assert!(v.renew(vec![main, side]) && v.want() == 0 && v.switch(1));
        assert_eq!(v.scale(1), 1.25);
        // the one being looked at gets another resolution, then is turned upright, and stays the one
        assert!(v.renew(vec![main, d(-1280, 0, 1280, 720, 100, false)]) && v.want() == 1);
        assert!(v.renew(vec![main, d(-1080, 0, 1080, 1920, 100, false)]) && v.want() == 1);
        // it is unplugged: on to the one that is left, and the window in front counts anew
        assert_eq!(v.follow(7, Some(1)), None);
        assert!(v.renew(vec![main]) && v.want() == 0 && !v.switch(1));
        assert!(v.renew(vec![main, side]));
        assert_eq!(v.follow(7, Some(1)), Some(1), "plugged in again, with the same window on it");
    }

    #[test]
    fn real_displays_can_be_listed() {
        let all = list();
        assert!(!all.is_empty() && all[0].primary && (all[0].x, all[0].y) == (0, 0));
    }
}
