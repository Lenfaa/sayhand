//! Watches the real mouse and keyboard. Moving the mouse is always free, because we have a pointer of our own.
//! A real click, a turn of the wheel or a key press means the user takes over: the executor stops before the next event.
use crate::annotate::Watch;
use crate::keys::{ALT, CTRL, Combo, ESC, SHIFT, modifier};
use crate::pointer_lease::{Lease, Verdict};
use crate::overlay::StopButton;
use anyhow::{Result, anyhow};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Windows repeats a key that is held at least this often, whatever the user has set.
const REPEATS: Duration = Duration::from_millis(1500);

/// Which kind of input took over. Never which key: that is nobody's business.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Touch {
    Key,
    Button,
    Wheel,
}

impl std::fmt::Display for Touch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Self::Key => "键盘输入",
            Self::Button => "鼠标点击",
            Self::Wheel => "滚轮",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GuardEv {
    Takeover(Touch),
    Stop,
    Toggle,
    Confirm,
    /// The key to talk with was pressed, or let go.
    Talk(bool),
    /// The key of the session hotkey with the wrong modifiers: which are missing, which are too many.
    Miss { missing: u8, extra: u8 },
    /// The button that closes the text with this id was pressed. No takeover: the click never reaches another program.
    Close(String),
    /// The stop button beside our pointer was pressed. No takeover either.
    Halt,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mouse {
    /// How far this event wants to move the pointer.
    Move(i32, i32),
    /// Button number, pressed or released.
    Button(u8, bool),
    Wheel,
}

/// Pure decision logic, so it can be tested without hooks.
pub struct Core {
    toggle: Combo,
    confirm: Combo,
    lease: Arc<Lease>,
    marks: Watch,
    stop: StopButton,
    last_esc: Option<Instant>,
    swallowed: Option<u16>,
    /// The key that is held to talk, if there is one; and when it was last heard of while it is down.
    talk: Option<u16>,
    talking: Option<Instant>,
    /// Modifiers the executor has pressed and not let go yet.
    ours: u8,
    /// Buttons whose press was hidden, so the release has to be hidden too.
    hidden: u8,
}

impl Core {
    pub fn new(toggle: Combo, confirm: Combo, lease: Arc<Lease>, marks: Watch, stop: StopButton) -> Self {
        Self { toggle, confirm, lease, marks, stop, last_esc: None, swallowed: None, talk: None, talking: None, ours: 0, hidden: 0 }
    }

    /// The user holds this key to talk.
    pub fn talking_with(self, talk: Option<Combo>) -> Self {
        Self { talk: talk.and_then(|c| c.main()), ..self }
    }

    /// Returns (event, hide this key from other programs).
    /// `held` are the modifiers Windows says are down. Counting them here would go wrong for good after one missed release.
    pub fn key(&mut self, vk: u16, down: bool, injected: bool, held: u8, now: Instant) -> (Option<GuardEv>, bool) {
        if injected {
            self.ours = if down { self.ours | modifier(vk) } else { self.ours & !modifier(vk) };
        }
        // a modifier alone may be the start of one of our own hotkeys
        if injected || modifier(vk) != 0 {
            return (None, false);
        }
        // one whose release nobody saw
        self.ours &= held;
        if self.talk == Some(vk) {
            if !down && self.talking.take().is_some() {
                return (Some(GuardEv::Talk(false)), true);
            }
            // together with another key it is for the program in front, unless that key is one we hold down ourselves: the user talks while
            // the executor is at work, and these may just be pressing a shortcut
            if down && (self.talking.is_some() || held & !self.ours == 0 || self.lease.keys_held()) {
                // while it is down it repeats many times a second. After a longer silence it is pressed again, and nobody saw it go up:
                // that happens on the lock screen, for one
                let repeat = self.talking.replace(now).is_some_and(|t| now - t < REPEATS);
                return ((!repeat).then_some(GuardEv::Talk(true)), true);
            }
        }
        if !down {
            let hide = self.swallowed == Some(vk);
            if hide {
                self.swallowed = None;
            }
            return (None, hide);
        }
        for (c, ev) in [(&self.toggle, GuardEv::Toggle), (&self.confirm, GuardEv::Confirm)] {
            if c.mods == held && c.main() == Some(vk) {
                let repeat = self.swallowed == Some(vk);
                self.swallowed = Some(vk);
                return ((!repeat).then_some(ev), true);
            }
        }
        // our own hotkey still held down while its modifiers were already let go
        if self.swallowed == Some(vk) {
            return (None, true);
        }
        // the plain key belongs to other programs, but with some of the modifiers it was meant for us
        if self.toggle.main() == Some(vk) && held & self.toggle.mods != 0 {
            return (Some(GuardEv::Miss { missing: self.toggle.mods & !held, extra: held & !self.toggle.mods }), false);
        }
        // together with the keys we hold down it would be a shortcut nobody meant
        let hide = self.lease.keys_held();
        if hide {
            self.swallowed = Some(vk);
        }
        if vk == ESC {
            let twice = self.last_esc.is_some_and(|t| now - t <= Duration::from_secs(1));
            self.last_esc = (!twice).then_some(now);
            return (twice.then_some(GuardEv::Stop), hide);
        }
        // volume and media keys have nothing to do with the screen
        if (0xAD..=0xB7).contains(&vk) {
            return (None, hide);
        }
        (Some(GuardEv::Takeover(Touch::Key)), hide)
    }

    /// `at`: where the pointer is with this event.
    pub fn mouse(&mut self, m: Mouse, at: (i32, i32), injected: bool, now: Instant) -> (Option<GuardEv>, Verdict) {
        if injected {
            return (None, Verdict::default());
        }
        match m {
            Mouse::Move(dx, dy) => {
                let v = self.lease.on_move((dx, dy), now);
                // while the pointer is on loan it is not where the user's mouse is
                if !v.hide {
                    self.marks.mouse_at(at.0, at.1);
                }
                (None, v)
            }
            Mouse::Button(b, false) => {
                let hide = self.hidden & (1 << b) != 0;
                self.hidden &= !(1 << b);
                (None, Verdict { hide, warp: None })
            }
            Mouse::Button(b, true) => {
                // while the pointer is on loan the user's mouse is where it was borrowed
                let hand = self.lease.home().unwrap_or(at);
                if b == 0 && self.stop.at(hand.0, hand.1) {
                    self.hidden |= 1;
                    return (Some(GuardEv::Halt), Verdict { hide: true, warp: None });
                }
                if b == 0 && self.lease.home().is_none()
                    && let Some(id) = self.marks.button_at(at.0, at.1)
                {
                    self.hidden |= 1;
                    return (Some(GuardEv::Close(id)), Verdict { hide: true, warp: None });
                }
                let mut v = self.lease.on_press(now);
                v.hide |= self.lease.keys_held();
                self.hidden |= (v.hide as u8) << b;
                (Some(GuardEv::Takeover(Touch::Button)), v)
            }
            Mouse::Wheel => {
                let mut v = self.lease.on_press(now);
                v.hide |= self.lease.keys_held();
                (Some(GuardEv::Takeover(Touch::Wheel)), v)
            }
        }
    }
}

fn held() -> u8 {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    [CTRL, ALT, SHIFT, 0x5B, 0x5C].into_iter().filter(|&k| unsafe { GetAsyncKeyState(k as i32) } < 0).fold(0, |m, k| m | modifier(k))
}

type Sink = Box<dyn Fn(GuardEv)>;

thread_local! {
    static STATE: RefCell<Option<(Core, Sink)>> = const { RefCell::new(None) };
}

unsafe extern "system" fn key_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let injected = k.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0) != 0;
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let hide = STATE.with_borrow_mut(|s| {
            let Some((core, sink)) = s else { return false };
            let (ev, hide) = core.key(k.vkCode as u16, down, injected, held(), Instant::now());
            if let Some(ev) = ev {
                sink(ev);
            }
            hide
        });
        if hide {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

unsafe extern "system" fn mouse_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        let injected = m.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0;
        let ev = match w.0 as u32 {
            WM_MOUSEMOVE => {
                let mut p = Default::default();
                let _ = unsafe { GetCursorPos(&mut p) };
                Some(Mouse::Move(m.pt.x - p.x, m.pt.y - p.y))
            }
            WM_LBUTTONDOWN => Some(Mouse::Button(0, true)),
            WM_LBUTTONUP => Some(Mouse::Button(0, false)),
            WM_RBUTTONDOWN => Some(Mouse::Button(1, true)),
            WM_RBUTTONUP => Some(Mouse::Button(1, false)),
            WM_MBUTTONDOWN => Some(Mouse::Button(2, true)),
            WM_MBUTTONUP => Some(Mouse::Button(2, false)),
            WM_XBUTTONDOWN => Some(Mouse::Button(3, true)),
            WM_XBUTTONUP => Some(Mouse::Button(3, false)),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(Mouse::Wheel),
            _ => None,
        };
        let v = STATE.with_borrow_mut(|s| {
            let (Some((core, sink)), Some(ev)) = (s, ev) else { return Verdict::default() };
            let (g, v) = core.mouse(ev, (m.pt.x, m.pt.y), injected, Instant::now());
            if let Some(g) = g {
                sink(g);
            }
            v
        });
        // outside the borrow above: moving the pointer may call this hook again
        if let Some((x, y)) = v.warp {
            let _ = unsafe { SetCursorPos(x, y) };
        }
        if v.hide {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Install the hooks on a dedicated thread. `generation` is bumped right inside the hook, so the executor stops without
/// waiting for any other thread.
pub fn start(core: Core, generation: Arc<AtomicU64>, on: impl Fn(GuardEv) + Send + 'static) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || unsafe {
        let sink = move |ev| {
            if matches!(ev, GuardEv::Takeover(_) | GuardEv::Stop | GuardEv::Halt) {
                generation.fetch_add(1, Ordering::Relaxed);
            }
            on(ev)
        };
        STATE.set(Some((core, Box::new(sink))));
        let module = GetModuleHandleW(None).ok().map(|m| m.into());
        let hooks = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), module, 0)
            .and_then(|k| Ok((k, SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0)?)));
        let ok = hooks.is_ok();
        let _ = tx.send(hooks.map(|_| ()).map_err(|e| anyhow!("无法安装键鼠钩子：{e}")));
        let mut msg = MSG::default();
        while ok && GetMessageW(&mut msg, None, 0, 0).as_bool() {}
    });
    rx.recv()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::vk;

    /// A core with a keyboard: knows which modifiers are really down.
    struct Desk {
        c: Core,
        held: u8,
    }

    impl Desk {
        fn key(&mut self, vk: u16, down: bool, injected: bool, now: Instant) -> (Option<GuardEv>, bool) {
            if down { self.held |= modifier(vk) } else { self.held &= !modifier(vk) }
            self.c.key(vk, down, injected, self.held, now)
        }
        fn mouse(&mut self, m: Mouse, injected: bool, now: Instant) -> (Option<GuardEv>, Verdict) {
            self.c.mouse(m, (0, 0), injected, now)
        }
    }

    fn with_marks(marks: Watch) -> Desk {
        with(marks, StopButton::default())
    }

    fn with(marks: Watch, stop: StopButton) -> Desk {
        let c = Core::new(Combo::parse("ctrl+alt+shift+f9").unwrap(), Combo::parse("ctrl+alt+shift+enter").unwrap(), Arc::default(), marks, stop);
        Desk { c, held: 0 }
    }

    fn core() -> Desk {
        with_marks(Watch::default())
    }

    #[test]
    fn the_stop_button_swallows_its_click_and_nothing_else() {
        let stop = StopButton::default();
        let (mut c, t) = (with(Watch::default(), stop.clone()), Instant::now());
        let (press, release) = (Mouse::Button(0, true), Mouse::Button(0, false));
        let normal = (Some(GuardEv::Takeover(Touch::Button)), Verdict::default());
        assert_eq!(c.c.mouse(press, (110, 110), false, t), normal, "no button there");
        c.c.mouse(release, (110, 110), false, t);
        stop.set(Some([100, 100, 120, 120]));
        assert_eq!(c.c.mouse(press, (110, 110), true, t), (None, Verdict::default()), "our own click on what lies below it goes through");
        assert_eq!(c.c.mouse(press, (130, 110), false, t), normal, "beside it");
        c.c.mouse(release, (130, 110), false, t);
        let hidden = || Verdict { hide: true, warp: None };
        assert_eq!(c.c.mouse(press, (110, 110), false, t), (Some(GuardEv::Halt), hidden()));
        assert_eq!(c.c.mouse(release, (110, 110), false, t), (None, hidden()));
        // the pointer has been borrowed while the user was about to press the button
        c.c.lease.begin(|| (110, 110), Duration::from_secs(5));
        assert_eq!(c.c.mouse(press, (700, 700), false, t), (Some(GuardEv::Halt), hidden()));
        c.c.mouse(release, (700, 700), false, t);
        c.c.lease.end();
        c.c.lease.begin(|| (500, 500), Duration::from_secs(5));
        assert_eq!(c.c.mouse(press, (110, 110), false, t).0, Some(GuardEv::Takeover(Touch::Button)), "our click is there, not the user's hand");
    }

    #[test]
    fn the_closing_button_swallows_its_click_and_nothing_else() {
        use crate::annotate::{Ink, tests::text};
        let ink = Ink::unseen(|_| ());
        ink.run(text("t1", (100.0, 100.0), "点这里"));
        let (mut c, t) = (with_marks(ink.watch.clone()), Instant::now());
        let (press, release) = (Mouse::Button(0, true), Mouse::Button(0, false));
        let normal = (Some(GuardEv::Takeover(Touch::Button)), Verdict::default());
        assert_eq!(c.c.mouse(press, (110, 110), false, t), normal, "no button yet, and the text lets the click through");
        c.c.mouse(release, (110, 110), false, t);
        // the mouse moves onto the text; the button appears on the corner
        c.c.mouse(Mouse::Move(1, 0), (110, 110), false, t);
        let corner = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            (100..400).find(|&x| ink.watch.button_at(x, 100).is_some()).map(|x| (x + 11, 100))
        });
        let corner = corner.expect("a button is shown");
        assert_eq!(c.c.mouse(press, (110, 125), false, t), normal, "the rest of the text still lets clicks through");
        c.c.mouse(release, (110, 125), false, t);
        assert_eq!(c.c.mouse(press, corner, true, t), (None, Verdict::default()), "our own clicks never close anything");
        assert_eq!(c.c.mouse(Mouse::Button(1, true), corner, false, t), normal, "nor does the right button");
        c.c.mouse(Mouse::Button(1, false), corner, false, t);
        let hidden = || Verdict { hide: true, warp: None };
        assert_eq!(c.c.mouse(press, corner, false, t), (Some(GuardEv::Close("t1".into())), Verdict { hide: true, warp: None }));
        assert_eq!(c.c.mouse(release, corner, false, t), (None, hidden()), "the program below hears nothing of it");
        assert_eq!(c.c.mouse(release, corner, false, t), (None, Verdict::default()));
        // while the executor has the pointer, the user's press is about something else
        c.c.lease.begin(|| (7, 7), Duration::from_secs(5));
        assert_eq!(c.c.mouse(press, corner, false, t).0, Some(GuardEv::Takeover(Touch::Button)));
    }

    #[test]
    fn an_incomplete_hotkey_is_explained_and_never_pauses() {
        let (mut c, t) = (core(), Instant::now());
        let f9 = vk("f9").unwrap();
        assert_eq!(c.key(f9, true, false, t), (Some(GuardEv::Takeover(Touch::Key)), false), "plain F9 is for the program in front");
        c.key(0xA2, true, false, t);
        c.key(0xA4, true, false, t);
        assert_eq!(c.key(f9, true, false, t), (Some(GuardEv::Miss { missing: 4, extra: 0 }), false));
        c.key(0xA0, true, false, t);
        c.key(0x5B, true, false, t);
        assert_eq!(c.key(f9, true, false, t).0, Some(GuardEv::Miss { missing: 0, extra: 8 }));
        c.key(0x5B, false, false, t);
        assert_eq!(c.key(f9, true, false, t).0, Some(GuardEv::Toggle));
    }

    #[test]
    fn the_key_to_talk_is_ours_from_press_to_release() {
        let mut c = core();
        let (t, ms, f8) = (Instant::now(), Duration::from_millis, vk("f8").unwrap());
        assert_eq!(c.key(f8, true, false, t), (Some(GuardEv::Takeover(Touch::Key)), false), "nobody talks with it while Live listens");
        c.c = c.c.talking_with(Some(Combo::parse("f8").unwrap()));
        assert_eq!(c.key(f8, false, false, t), (None, false));
        assert_eq!(c.key(f8, true, false, t), (Some(GuardEv::Talk(true)), true));
        for n in 1..60 {
            assert_eq!(c.key(f8, true, false, t + ms(500 + n * 33)), (None, true), "it repeats while it is down");
        }
        let t = t + ms(2600);
        assert_eq!(c.key(vk("a").unwrap(), true, false, t).0, Some(GuardEv::Takeover(Touch::Key)), "other keys mean what they always do");
        assert_eq!(c.key(f8, false, false, t), (Some(GuardEv::Talk(false)), true));
        assert_eq!(c.key(f8, false, false, t), (None, false));
        // nobody saw it go up
        c.key(f8, true, false, t);
        assert_eq!(c.key(f8, true, false, t + ms(9000)), (Some(GuardEv::Talk(true)), true));
        c.key(f8, false, false, t + ms(9100));
        // shift+F8 is for the program in front; but we may be holding shift for the model
        c.key(0xA0, true, false, t);
        assert_eq!(c.key(f8, true, false, t).0, Some(GuardEv::Takeover(Touch::Key)));
        c.c.lease.hold_keys(true);
        assert_eq!(c.key(f8, true, false, t), (Some(GuardEv::Talk(true)), true));
        assert_eq!(c.key(f8, false, true, t), (None, false), "the model lets go of its own");
    }

    /// The executor goes on while the user talks, so the key may go down in the very moment in which they press Ctrl+C.
    #[test]
    fn a_shortcut_of_our_own_does_not_get_in_the_way_of_talking() {
        let (mut c, t, f8, ctrl) = (core(), Instant::now(), vk("f8").unwrap(), 0xA2);
        c.c = c.c.talking_with(Some(Combo::parse("f8").unwrap()));
        c.key(ctrl, true, true, t);
        assert_eq!(c.key(f8, true, false, t), (Some(GuardEv::Talk(true)), true));
        c.key(vk("c").unwrap(), true, true, t);
        c.key(ctrl, false, true, t);
        assert_eq!(c.key(f8, false, false, t), (Some(GuardEv::Talk(false)), true));
        // the user's own Ctrl still makes it a shortcut for the program in front
        c.key(ctrl, true, false, t);
        assert_eq!(c.key(f8, true, false, t).0, Some(GuardEv::Takeover(Touch::Key)));
    }

    #[test]
    fn injected_input_is_ours() {
        let (mut c, t) = (core(), Instant::now());
        assert_eq!(c.key(vk("a").unwrap(), true, true, t), (None, false));
        assert_eq!(c.key(ESC, true, true, t), (None, false));
        assert_eq!(c.key(ESC, true, true, t), (None, false));
        for m in [Mouse::Button(0, true), Mouse::Wheel, Mouse::Move(500, 0)] {
            assert_eq!(c.mouse(m, true, t), (None, Verdict::default()));
        }
    }

    #[test]
    fn moving_is_free_clicking_and_typing_take_over() {
        let (mut c, t) = (core(), Instant::now());
        for _ in 0..50 {
            assert_eq!(c.mouse(Mouse::Move(90, 40), false, t), (None, Verdict::default()));
        }
        assert_eq!(c.mouse(Mouse::Button(0, true), false, t).0, Some(GuardEv::Takeover(Touch::Button)));
        assert_eq!(c.mouse(Mouse::Button(0, false), false, t), (None, Verdict::default()), "letting go is not a second click");
        assert_eq!(c.mouse(Mouse::Wheel, false, t).0, Some(GuardEv::Takeover(Touch::Wheel)));
        assert_eq!(c.key(vk("a").unwrap(), true, false, t), (Some(GuardEv::Takeover(Touch::Key)), false));
        assert_eq!(c.key(0xAF, true, false, t), (None, false), "volume");
    }

    #[test]
    fn a_click_during_a_loan_is_hidden_as_a_whole() {
        let (mut c, t) = (core(), Instant::now());
        c.c.lease.begin(|| (7, 7), Duration::from_secs(5));
        let (ev, v) = c.mouse(Mouse::Button(1, true), false, t);
        assert_eq!((ev, v), (Some(GuardEv::Takeover(Touch::Button)), Verdict { hide: true, warp: None }));
        assert_eq!(c.c.lease.end(), Some((7, 7)));
        assert!(c.mouse(Mouse::Button(1, false), false, t).1.hide);
        assert!(!c.mouse(Mouse::Button(1, false), false, t).1.hide);
        assert!(!c.mouse(Mouse::Button(1, true), false, t).1.hide, "the next click is a normal one");
    }

    #[test]
    fn while_we_hold_keys_the_user_makes_no_shortcut_by_accident() {
        let (mut c, t) = (core(), Instant::now());
        c.c.lease.hold_keys(true);
        let w = vk("w").unwrap();
        assert_eq!(c.key(w, true, true, t), (None, false), "our own keys go through");
        assert_eq!(c.key(w, true, false, t), (Some(GuardEv::Takeover(Touch::Key)), true), "ctrl+w would have closed something");
        // the executor lets go at once, and only this one press is lost
        c.c.lease.hold_keys(false);
        assert_eq!((c.key(w, true, false, t), c.key(w, false, false, t)), ((None, true), (None, true)));
        assert_eq!(c.key(w, true, false, t), (Some(GuardEv::Takeover(Touch::Key)), false));
        c.c.lease.hold_keys(true);
        let (ev, v) = c.mouse(Mouse::Button(0, true), false, t);
        assert_eq!((ev, v.hide), (Some(GuardEv::Takeover(Touch::Button)), true));
        c.c.lease.hold_keys(false);
        assert!(c.mouse(Mouse::Button(0, false), false, t).1.hide && !c.mouse(Mouse::Button(0, true), false, t).1.hide);
        c.c.lease.hold_keys(true);
        assert!(c.mouse(Mouse::Wheel, false, t).1.hide, "or it would zoom");
    }

    #[test]
    fn double_esc_stops_and_a_single_one_does_nothing() {
        let (mut c, t) = (core(), Instant::now());
        let s = Duration::from_millis;
        assert_eq!(c.key(ESC, true, false, t), (None, false));
        assert_eq!(c.key(ESC, true, false, t + s(900)).0, Some(GuardEv::Stop));
        assert_eq!(c.key(ESC, true, false, t + s(3000)).0, None);
        assert_eq!(c.key(ESC, true, false, t + s(4200)).0, None, "too slow");
    }

    #[test]
    fn own_hotkeys_need_real_keys_and_do_not_leak() {
        let (mut c, t) = (core(), Instant::now());
        for k in [0xA2, 0xA4, 0xA0] {
            assert_eq!(c.key(k, true, false, t), (None, false), "modifiers alone are not a takeover");
        }
        let f9 = vk("f9").unwrap();
        assert_eq!(c.key(f9, true, false, t), (Some(GuardEv::Toggle), true));
        assert_eq!(c.key(f9, true, false, t), (None, true), "auto-repeat");
        assert_eq!(c.key(f9, false, false, t), (None, true));
        assert_eq!(c.key(vk("enter").unwrap(), true, false, t), (Some(GuardEv::Confirm), true));
        c.key(0xA0, false, false, t);
        assert_eq!(c.key(f9, true, false, t), (Some(GuardEv::Miss { missing: 4, extra: 0 }), false), "shift was released");
        let mut c = core();
        for k in [0xA2, 0xA4, 0xA0, f9] {
            c.key(k, true, false, t);
        }
        c.key(0xA2, false, false, t);
        assert_eq!(c.key(f9, true, false, t), (None, true), "the hotkey itself never pauses, even when let go in a strange order");
        let mut c = core();
        for k in [0xA2, 0xA4, 0xA0] {
            c.key(k, true, true, t);
        }
        assert_eq!(c.key(vk("enter").unwrap(), true, true, t), (None, false), "the model cannot confirm for the user");
    }
}
