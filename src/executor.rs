//! Carries out one action at a time on its own thread: human-like pointer path, last-moment checks, instant abort.
//! The path is walked by our own pointer. The user's pointer is borrowed only for the click itself and then put back.
use crate::action::Action;
use crate::input::{InputSink, Button};
use crate::config::Speed;
use crate::frame::{Drift, Frame, FrameStore, Rect, Settle};
use crate::annotate::Watch;
use crate::keys::{Combo, ENTER, TAB, modifier};
use crate::pointer_lease::{Lease, Point};
use crate::overlay::{Tip, way_in};
use futures_util::FutureExt;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Half size of the area around a click target that must still look like the picture the model saw.
const REGION: (i32, i32) = (60, 40);

/// How long a button stays down, and how long the pointer stays afterwards: some programs ask where the pointer is
/// only when they handle the click, context menus above all.
const HOLD: u64 = 18;
const STAY: u64 = 20;
const STAY_MENU: u64 = 40;
const NOTCH: u64 = 10;
/// A loan that lasts longer than this has gone wrong; the mouse hook then takes the pointer back.
const LOAN: Duration = Duration::from_millis(800);
/// The same while a mouse button stays down, which is looked after all the time.
const LONG_LOAN: Duration = Duration::from_secs(5);
/// So long a program that was just opened may take to show its window, if something is to be typed there.
const APPEARS: Duration = Duration::from_millis(if cfg!(test) { 800 } else { 5000 });

/// Something is dragged at so many pixels a second, or programs miss where it went, and no way takes less or more than this.
const DRAGGING: f64 = 2200.0;
const DRAG: [f64; 2] = [0.12, 3.0];
/// A button is down for so long before it is moved, and has come to rest for so long before it is let go.
const TAKE: Duration = Duration::from_millis(60);
const DROP: Duration = Duration::from_millis(80);
/// How often what is held down is looked after.
const BEAT: Duration = Duration::from_millis(10);
/// Nobody holds anything for so long without a further step: something has gone wrong.
const TOO_LONG: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
/// The user pulls the mouse this far while a button is held: they want it back.
const TUG: i32 = 40;
/// A key that is held repeats, as on a real keyboard.
const REPEATS_AFTER: Duration = Duration::from_millis(500);
const REPEATS_EVERY: Duration = Duration::from_millis(33);

/// A reason, once for the model and once for the user.
pub type Why = (&'static str, &'static str);
pub const OUT_OF_REACH: Why = (
    "the window there runs as administrator and this program does not, so Windows lets no click and no key through. It can only be looked at. \
Other windows and the taskbar can still be clicked. It would work if the user started this program as administrator",
    "目标窗口以管理员身份运行，本程序没有权限操作",
);
/// Changed samples near the target, or anywhere for typing, that count as a small reaction; a blinking caret stays below.
const SMALL_CHANGE: u32 = 24;
const OTHER_WINDOW: Why = ("another window came to the front after your screenshot", "前台窗口已切换");
const OTHER_DISPLAY: Why = ("the view moved to another screen after your screenshot", "画面已切换到另一块屏幕");
pub const TARGET_CHANGED: Why = ("the target area changed after your screenshot", "目标区域已变化");
const MARKS_CHANGED: Why = ("your marks on the screen changed after your screenshot; look at a fresh one before clicking", "标注已变化，需要新截图");
const KEY_HELD: Why = ("the user is holding a modifier key", "用户按住了修饰键");
const MOUSE_BUSY: Why = ("the user kept using the mouse", "用户正在使用鼠标");
const LOOK_AGAIN: Why = ("needs a fresh look", "需要新截图");
const REFUSED: Why = ("Windows refused the input", "Windows 拒绝了输入");
const NO_START: Why = ("the start menu did not open", "开始菜单未打开");
const NO_NAME: Why = ("the name did not show up in the start menu", "开始菜单中没有该程序");
const FORBIDDEN: Why = ("this key combination is not allowed", "不允许的组合键");
const NOTHING_OPENED: Why = ("nothing opened after this key", "按键没有打开窗口");
const NOT_IN_FRONT: Why = ("no window of it came to the front in time, so the steps that belong into it were not begun", "窗口未切换到前台");
const LET_GO: Why = ("everything held was let go: no further step came for 20 s", "按住超时，已释放");
const TAKEN_BACK: Why = ("the user pulled the mouse away; everything held was let go", "用户移动了鼠标，已释放");
const BROKEN_OFF: Why = ("everything held was let go, because what was being done was broken off", "已释放全部按键");
const BUTTON_DOWN: Why = ("a mouse button is held down already; release first", "鼠标键已处于按下状态");
const KEYS_DOWN: Why = ("keys are still held down, so this would not be typed as text; release first", "仍有按键处于按下状态");
const BAD_KEY: Why = ("unknown key name in this combination", "未知按键");

/// For a step that follows another one of the same answer: the first may just have brought its window to the front, which is no reason to
/// leave out the second.
pub const ANY_WINDOW: u64 = u64::MAX;

/// What the model was looking at when it chose the step.
#[derive(Clone)]
pub struct Basis {
    pub frame: Arc<Frame>,
    pub foreground: u64,
    /// Which marks of ours were on the screen, as `Watch::rev` counts them.
    pub marks: u64,
    /// The answer before this one was sent back because its target had changed. That is done once and not again and again: on a screen
    /// that does not keep still nothing would ever be pressed.
    pub insist: bool,
}

pub enum Job {
    /// Start moving; the click itself follows in `Do` with the same point.
    Aim { gen_: u64, x: i32, y: i32, basis: Basis },
    /// `follows`: right after another step of the same answer.
    Do { gen_: u64, step: usize, action: Action, basis: Basis, follows: bool },
}

/// What the agent has in store after the step being done, from the same answer of the model. It may turn up while that step still waits
/// for the screen.
#[derive(Default)]
pub struct Next(AtomicU8);

impl Next {
    const KEYS: u8 = 1;
    const POINTER: u8 = 2;
    const PAUSE: u8 = 3;
    const WAIT: u8 = 4;
    const NONE_COMES: u8 = 5;

    /// `again`: at a place that was pressed before in this answer.
    pub fn set(&self, a: Option<&Action>, again: bool) {
        let v = a.map_or(0, |a| match a {
            Action::Pause { .. } => Self::PAUSE,
            Action::Wait { .. } => Self::WAIT,
            a if a.point().is_some() && !again => Self::POINTER,
            _ => Self::KEYS,
        });
        self.0.store(v, Ordering::Relaxed);
    }
    /// The answer is complete, and the step being done is its last one.
    pub fn none_comes(&self) {
        self.0.store(Self::NONE_COMES, Ordering::Relaxed);
    }
    pub fn last(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::NONE_COMES
    }
    fn get(&self) -> u8 {
        Some(self.0.load(Ordering::Relaxed)).filter(|&v| v != Self::NONE_COMES).unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Done { changed: bool },
    /// The screen is no longer what the model saw; nothing was pressed.
    Stale(Why),
    /// Our own text with this id lies over the target, so the model cannot know what is there; nothing was pressed.
    Covered(String),
    /// The user took over or changed their mind.
    Aborted { typed: usize },
    Failed(Why),
}

pub struct Outcome {
    /// 0: no step, but something that was held had to be let go.
    pub step: usize,
    pub kind: Kind,
    /// The next step of the same answer was waiting, so nobody looked for long whether the screen reacted.
    pub hurried: bool,
    /// A pause that turned out to be the last step: it went by the screen and not by its time.
    pub rested: bool,
    /// The target did not look as it had on the model's picture, and was pressed even so.
    pub drifted: bool,
    /// First input event of this step.
    pub started: Option<Instant>,
    /// Last input event of this step.
    pub acted: Instant,
}

/// What stays down from one step to the next, also while the model looks and thinks.
#[derive(Default)]
pub struct Grip {
    gen_: u64,
    keys: Vec<u16>,
    button: Option<Button>,
    /// Where the user's own pointer was when the button went down.
    home: Point,
    /// The end of the newest step.
    used: Option<Instant>,
    repeats: Option<(u16, Instant)>,
}

impl Grip {
    fn holds(&self) -> bool {
        self.button.is_some() || !self.keys.is_empty()
    }
}

/// Everything there is to do, `all`, and then the end of the executor's thread, which lets go of what is still held down. That also holds
/// when `all` ends in a crash: Windows would leave the key down for good once we are gone.
pub async fn until_let_go(all: impl Future<Output = ()>, generation: Arc<AtomicU64>, executor: std::thread::JoinHandle<()>) {
    let end = std::panic::AssertUnwindSafe(all).catch_unwind().await;
    if end.is_err() {
        // nobody can call off the step they are at any more
        generation.fetch_add(1, Ordering::Relaxed);
    }
    let _ = tokio::task::spawn_blocking(move || executor.join()).await;
    if let Err(crash) = end {
        std::panic::resume_unwind(crash);
    }
}

/// Result of a finished `Aim`: generation, point, whether it got there, and when it began.
type Aimed = (u64, i32, i32, Result<(), Kind>, Instant);

pub struct Executor {
    pub body: Box<dyn InputSink>,
    /// Our own pointer.
    pub tip: Tip,
    /// Our marks on the screen.
    pub marks: Watch,
    pub lease: Arc<Lease>,
    /// The user's mouse must rest this long before it is borrowed, and we wait this long for that.
    pub still: Duration,
    pub patience: Duration,
    pub store: Arc<FrameStore>,
    pub speed: Speed,
    pub settle: Settle,
    /// Bumped by anything that invalidates what is being done; every loop here watches it.
    pub generation: Arc<AtomicU64>,
    /// Combinations the model must never press: our own hotkeys.
    pub reserved: Vec<Combo>,
    pub aimed: Option<Aimed>,
    /// Record-only on the real screen: nothing will react, so missing reactions are not failures.
    pub practice: bool,
    /// When the newest event that can change the screen was sent.
    pub last_press: Instant,
    pub hurried: bool,
    pub rested: bool,
    pub drifted: bool,
    pub next: Arc<Next>,
    /// The step being done comes right after another one.
    pub follows: bool,
    pub grip: Grip,
    /// Typing into the search of the start menu, which begins to search while it is still opening.
    pub search: bool,
}

/// Points of a slightly curved path with a smooth start and stop.
pub fn path(from: (i32, i32), to: (i32, i32), speed: Speed) -> (Vec<(i32, i32)>, Duration) {
    let (dx, dy) = ((to.0 - from.0) as f64, (to.1 - from.1) as f64);
    let dist = dx.hypot(dy);
    let (base, per_1000px, max) = match speed {
        Speed::Deliberate => (260.0, 620.0, 1000.0),
        Speed::Balanced => (90.0, 170.0, 380.0),
        Speed::Fast => (30.0, 60.0, 130.0),
    };
    if dist < 1.0 {
        return (vec![], Duration::ZERO);
    }
    let ms = (base + per_1000px * dist / 1000.0).min(max);
    let n = (ms / 7.0).ceil().max(2.0) as usize;
    let bend = (dist * 0.06).min(28.0) * if (from.0 ^ to.1) & 1 == 0 { 1.0 } else { -1.0 };
    let pts = (1..=n)
        .map(|i| {
            let t = i as f64 / n as f64;
            let s = t * t * t * (10.0 - 15.0 * t + 6.0 * t * t);
            let off = bend * (std::f64::consts::PI * s).sin();
            let (x, y) = (from.0 as f64 + dx * s - dy / dist * off, from.1 as f64 + dy * s + dx / dist * off);
            if i == n { to } else { (x.round() as i32, y.round() as i32) }
        })
        .collect();
    (pts, Duration::from_secs_f64(ms / 1000.0))
}

fn has_win(keys: &str) -> bool {
    keys.to_lowercase().split('+').any(|k| k.trim() == "win")
}

/// Enter, function keys and shortcuts may bring up something new; tab, arrows and the like only move within what is there.
fn may_open(keys: &str) -> bool {
    keys.to_lowercase().split('+').any(|k| ["enter", "ctrl", "alt", "f"].iter().any(|p| k.trim().starts_with(p)))
}

fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

impl Executor {
    pub fn run(mut self, rx: Receiver<Job>, on: impl Fn(Outcome)) {
        loop {
            let job = if self.grip.holds() {
                match rx.recv_timeout(BEAT) {
                    Ok(j) => j,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(why) = self.care() {
                            self.drop_everything(why, &on);
                        }
                        continue;
                    }
                }
            } else {
                match rx.recv() {
                    Ok(j) => j,
                    Err(_) => break,
                }
            };
            match job {
                // while something is held the way there is part of the step
                Job::Aim { .. } if self.grip.button.is_some() => {}
                Job::Aim { gen_, x, y, basis } => {
                    let t = Instant::now();
                    let r = self.check(&basis, None).and_then(|_| self.travel(gen_, x, y));
                    self.aimed = Some((gen_, x, y, r, t));
                }
                Job::Do { gen_, step, action, basis, follows } => {
                    let mut started = None;
                    (self.hurried, self.rested, self.drifted, self.follows) = (false, false, false, follows);
                    if self.grip.gen_ != gen_ {
                        self.drop_everything(BROKEN_OFF, &on);
                    }
                    self.grip.gen_ = gen_;
                    let kind = match self.act(gen_, &action, &basis, &mut started) {
                        Ok(changed) => Kind::Done { changed },
                        Err(k) => k,
                    };
                    self.free();
                    self.grip.used = Some(Instant::now());
                    let acted = self.last_press;
                    match kind {
                        Kind::Aborted { .. } => self.drop_everything(BROKEN_OFF, &on),
                        Kind::Failed(TAKEN_BACK) => self.let_go(),
                        _ => {}
                    }
                    on(Outcome { step, kind, hurried: self.hurried, rested: self.rested, drifted: self.drifted, started, acted });
                }
            }
        }
        self.let_go();
    }

    // ---- what stays down ----

    /// Let go of what a single step has pressed, but not of what is to stay down.
    fn free(&mut self) {
        self.body.release_but(&self.grip.keys, self.grip.button);
    }

    /// The button first: what is dragged with ctrl held is copied only if ctrl is still down then.
    fn let_go(&mut self) {
        if let Some(b) = self.grip.button.take() {
            self.body.button(b, false);
            nap(STAY);
            self.give_back();
        }
        for k in std::mem::take(&mut self.grip.keys).into_iter().rev() {
            self.body.key(k, false);
        }
        self.grip.repeats = None;
        self.lease.hold_keys(false);
    }

    fn drop_everything(&mut self, why: Why, on: &impl Fn(Outcome)) {
        if self.grip.holds() {
            self.let_go();
            on(Outcome { step: 0, kind: Kind::Failed(why), hurried: false, rested: false, drifted: false, started: None, acted: Instant::now() });
        }
    }

    /// Called again and again between two steps while something is held. Returns why it has to be let go, if so.
    fn care(&mut self) -> Option<Why> {
        if self.live(self.grip.gen_).is_err() {
            Some(BROKEN_OFF)
        } else if self.tend().is_err() {
            Some(TAKEN_BACK)
        } else if self.grip.used.is_none_or(|t| t.elapsed() > TOO_LONG) {
            Some(LET_GO)
        } else {
            None
        }
    }

    /// What has to be done all the time while something is held.
    fn tend(&mut self) -> Result<(), Kind> {
        if self.grip.button.is_some() && !self.practice {
            self.lease.extend(LONG_LOAN);
            let far = |h: Point| (h.0 - self.grip.home.0).abs().max((h.1 - self.grip.home.1).abs()) > TUG;
            if self.lease.home().is_some_and(far) {
                return Err(Kind::Failed(TAKEN_BACK));
            }
        }
        let now = Instant::now();
        if let Some((k, _)) = self.grip.repeats.filter(|r| now >= r.1) {
            self.body.key(k, true);
            self.grip.repeats = Some((k, now + REPEATS_EVERY));
        }
        Ok(())
    }

    /// Let time go by.
    fn pass(&mut self, gen_: u64, until: Instant) -> Result<(), Kind> {
        self.pass_until(gen_, until, |_| false).map(drop)
    }

    /// The same, but not after `enough`. Returns whether that came first.
    fn pass_until(&mut self, gen_: u64, until: Instant, enough: impl Fn(&Self) -> bool) -> Result<bool, Kind> {
        loop {
            self.live(gen_)?;
            self.tend()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            if enough(self) {
                return Ok(true);
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }

    /// Nothing more is to be done before the next picture: until the screen has reacted to what was done at `from` and come to rest.
    fn rest(&mut self, gen_: u64, from: Instant, s: Settle) -> Result<(), Kind> {
        loop {
            self.live(gen_)?;
            self.tend()?;
            // in short pieces, for the user may change their mind, and what is held down has to be looked after
            let (piece, cut) = (Instant::now() + BEAT, Cell::new(false));
            self.store.settle(from, s, || {
                cut.set(Instant::now() >= piece);
                cut.get()
            });
            if !cut.get() {
                return Ok(());
            }
        }
    }

    /// Press a button where the real pointer is now, and keep it down.
    fn grab(&mut self, gen_: u64, b: Button) -> Result<(), Kind> {
        self.grip.home = self.lease.home().unwrap_or_default();
        self.last_press = Instant::now();
        self.tip.press();
        self.grip.button = Some(b);
        Self::sent(self.body.button(b, true))?;
        self.pass(gen_, Instant::now() + TAKE)
    }

    /// Move with a button down: the real pointer goes all the way.
    fn carry(&mut self, gen_: u64, to: Point) -> Result<(), Kind> {
        let from = self.tip.last().unwrap_or(to);
        let (dx, dy) = ((to.0 - from.0) as f64, (to.1 - from.1) as f64);
        let dur = Duration::from_secs_f64((dx.hypot(dy) / DRAGGING).clamp(DRAG[0], DRAG[1]));
        let (t0, n) = (Instant::now(), (dur.as_millis() / 7).max(2) as u32);
        for i in 1..=n {
            self.pass(gen_, t0 + dur * i / n)?;
            let t = i as f64 / n as f64;
            let s = t * t * (3.0 - 2.0 * t);
            let p = if i == n { to } else { ((from.0 as f64 + dx * s).round() as i32, (from.1 as f64 + dy * s).round() as i32) };
            self.tip.at(p.0, p.1);
            if !self.practice {
                self.last_press = Instant::now();
                Self::sent(self.body.move_to(p.0, p.1))?;
            }
        }
        Ok(())
    }

    /// From where the pointer is to a point, in one step.
    fn drag(&mut self, gen_: u64, to: Point) -> Result<(), Kind> {
        let r = self.grab(gen_, Button::Left).and_then(|_| self.carry(gen_, to)).and_then(|_| self.pass(gen_, Instant::now() + DROP));
        self.last_press = Instant::now();
        self.grip.button = None;
        let up = self.body.button(Button::Left, false);
        r.and_then(|_| Self::sent(up))
    }

    /// Keys, or a mouse button where our pointer was last.
    fn hold(&mut self, gen_: u64, what: &str) -> Result<(), Kind> {
        let r = match what.trim() {
            "mouse_left" => self.hold_button(gen_, Button::Left),
            "mouse_right" => self.hold_button(gen_, Button::Right),
            "mouse_middle" => self.hold_button(gen_, Button::Middle),
            keys => return self.hold_keys(keys),
        };
        if r.is_err() && self.grip.button.is_none() {
            self.give_back();
        }
        r
    }

    fn hold_button(&mut self, gen_: u64, b: Button) -> Result<(), Kind> {
        if self.grip.button.is_some() {
            return Err(Kind::Failed(BUTTON_DOWN));
        }
        let at = self.tip.last().unwrap_or_else(|| self.body.cursor());
        if self.body.out_of_reach_at(at.0, at.1) {
            return Err(Kind::Failed(OUT_OF_REACH));
        }
        self.wait_for_mouse(gen_)?;
        self.tip.at(at.0, at.1);
        if !self.practice {
            self.lease.begin(|| self.body.cursor(), LONG_LOAN);
            Self::sent(self.body.move_to(at.0, at.1))?;
        }
        self.grab(gen_, b)
    }

    fn hold_keys(&mut self, keys: &str) -> Result<(), Kind> {
        let c = Combo::parse(keys).map_err(|_| Kind::Failed(BAD_KEY))?;
        let new: Vec<u16> = c.keys.into_iter().filter(|k| !self.grip.keys.contains(k)).collect();
        self.allowed(&new)?;
        for k in new {
            // before the key goes down, so that nothing of the user's gets in between
            self.lease.hold_keys(!self.practice);
            self.last_press = Instant::now();
            if !self.body.key(k, true) {
                self.let_go();
                return Err(Kind::Failed(REFUSED));
            }
            self.grip.keys.push(k);
            if modifier(k) == 0 {
                self.grip.repeats = Some((k, Instant::now() + REPEATS_AFTER));
            }
        }
        Ok(())
    }

    /// Whether these keys may go down together with those that are down already.
    fn allowed(&self, more: &[u16]) -> Result<(), Kind> {
        let keys: Vec<u16> = self.grip.keys.iter().chain(more).copied().collect();
        let c = Combo { mods: keys.iter().fold(0, |m, &k| m | modifier(k)), keys };
        let lock = Combo::parse("win+l").expect("valid");
        if self.reserved.iter().chain([&lock]).any(|r| r.same(&c)) { Err(Kind::Failed(FORBIDDEN)) } else { Ok(()) }
    }

    // ---- one step ----

    fn live(&self, gen_: u64) -> Result<(), Kind> {
        if self.generation.load(Ordering::Relaxed) == gen_ { Ok(()) } else { Err(Kind::Aborted { typed: 0 }) }
    }

    fn sent(ok: bool) -> Result<(), Kind> {
        if ok { Ok(()) } else { Err(Kind::Failed(REFUSED)) }
    }

    fn check(&mut self, b: &Basis, region: Option<(i32, i32)>) -> Result<(), Kind> {
        if b.foreground != ANY_WINDOW && self.body.foreground() != b.foreground {
            return Err(Kind::Stale(OTHER_WINDOW));
        }
        if self.store.latest().is_some_and(|now| !now.same_place(&b.frame)) {
            return Err(Kind::Stale(OTHER_DISPLAY));
        }
        if let (Some((x, y)), Some(now)) = (region, self.store.latest()) {
            match self.store.drift(&b.frame, &now, Rect::around(x, y, REGION.0, REGION.1)) {
                Drift::Same => {}
                Drift::Changed if !b.insist => return Err(Kind::Stale(TARGET_CHANGED)),
                _ => self.drifted = true,
            }
        }
        Ok(())
    }

    /// A click has to hit what the model saw. Our own marks let clicks through, so one that hides the target is no obstacle
    /// for the click, only for the model, which cannot see what it would press.
    fn marks_agree(&self, a: &Action, b: &Basis) -> Result<(), Kind> {
        let Some((x, y)) = a.point().filter(|_| a.presses()) else { return Ok(()) };
        if let Some(id) = self.marks.cover_at(x, y) {
            return Err(Kind::Covered(id));
        }
        if self.marks.rev() != b.marks { Err(Kind::Stale(MARKS_CHANGED)) } else { Ok(()) }
    }

    /// Moves only our own pointer.
    fn travel(&mut self, gen_: u64, x: i32, y: i32) -> Result<(), Kind> {
        // when it is not on the screen it comes in from the edge
        let from = self.tip.get().unwrap_or_else(|| {
            let f = self.store.latest();
            f.map_or((x, y), |f| way_in((x, y), [f.x, f.y, f.x + f.w as i32, f.y + f.h as i32]))
        });
        // in a row of steps the eye follows anyway
        let speed = if self.follows && self.speed != Speed::Deliberate { Speed::Fast } else { self.speed };
        let (pts, dur) = path(from, (x, y), speed);
        let (t0, n) = (Instant::now(), pts.len());
        for (i, p) in pts.into_iter().enumerate() {
            self.live(gen_)?;
            self.tip.at(p.0, p.1);
            std::thread::sleep((t0 + dur * (i as u32 + 1) / n as u32).saturating_duration_since(Instant::now()));
        }
        // shows it again if it was hidden and has nowhere to go
        self.tip.at(x, y);
        Ok(())
    }

    /// The user's mouse has to rest before it can be borrowed.
    fn wait_for_mouse(&mut self, gen_: u64) -> Result<(), Kind> {
        let t0 = Instant::now();
        while !self.practice && (self.body.buttons_held() || self.lease.in_use(self.still)) {
            if t0.elapsed() > self.patience {
                return Err(Kind::Stale(MOUSE_BUSY));
            }
            self.pass(gen_, Instant::now() + Duration::from_millis(5))?;
        }
        Ok(())
    }

    /// Bring the user's pointer to the target, do something there, and put it back whatever happened.
    /// With `park` it stays there until the user moves the mouse or the next step begins.
    fn borrow(&mut self, gen_: u64, to: Point, basis: &Basis, park: bool, f: impl FnOnce(&mut Self) -> Result<(), Kind>) -> Result<(), Kind> {
        self.wait_for_mouse(gen_)?;
        // the last look at the target, just before anything there can react to the pointer
        self.check(basis, Some(to))?;
        self.live(gen_)?;
        if self.practice {
            return f(self);
        }
        self.lease.begin(|| self.body.cursor(), LOAN);
        let r = Self::sent(self.body.move_to(to.0, to.1)).and_then(|_| f(self));
        self.free();
        if park && r.is_ok() {
            self.lease.park();
        } else {
            self.give_back();
        }
        r
    }

    fn give_back(&mut self) {
        if self.grip.button.is_some() {
            return;
        }
        if let Some(p) = self.lease.home() {
            self.body.move_to(p.0, p.1);
            // the user may have moved a little more in the meantime
            if let Some(q) = self.lease.end().filter(|q| *q != p) {
                self.body.move_to(q.0, q.1);
            }
        }
    }

    /// Carry out one step and wait for the screen to react. Returns whether it did.
    fn act(&mut self, gen_: u64, a: &Action, basis: &Basis, started: &mut Option<Instant>) -> Result<bool, Kind> {
        let one_line = |s: &str| s.replace(['\n', '\r', '\t'], " ").trim().to_string();
        let key = |k: &str| Action::Hotkey { keys: k.into() };
        if !self.grip.keys.is_empty() && matches!(a, Action::OpenApp { .. } | Action::Type { .. }) {
            return Err(Kind::Failed(KEYS_DOWN));
        }
        match a {
            Action::Pause { ms } => {
                started.get_or_insert_with(Instant::now);
                let (before, from) = (self.store.latest(), if self.follows { self.last_press } else { Instant::now() });
                let ms = Duration::from_millis(*ms);
                // how long something is held down may well be what is meant
                if self.pass_until(gen_, from + ms, |h| !h.grip.holds() && h.next.last())? {
                    self.rested = true;
                    let s = Settle::patient(self.settle.quiet);
                    self.rest(gen_, from, Settle { first: s.first.min(ms), ..s })?;
                }
                Ok(before.zip(self.store.latest()).is_some_and(|(b, now)| self.store.differs(&b, &now, from)))
            }
            Action::Wait { .. } => {
                started.get_or_insert_with(Instant::now);
                let (before, from) = (self.store.latest(), if self.follows { self.last_press } else { Instant::now() });
                self.rest(gen_, from, Settle::patient(self.settle.quiet))?;
                Ok(before.zip(self.store.latest()).is_some_and(|(b, now)| self.store.differs(&b, &now, from)))
            }
            Action::OpenApp { name } => {
                let front = self.body.foreground();
                // win would close a start menu that is still open, for example after a correction; its search text is replaced instead
                if self.body.start_menu_open() {
                    self.single(gen_, &key("ctrl+a"), Some(basis), started)?;
                } else if !self.single(gen_, &key("win"), Some(basis), started)? && !self.practice {
                    return Err(Kind::Failed(NO_START));
                }
                self.live(gen_)?;
                // search results come in after the text, so give them a little longer to settle
                let normal = self.settle;
                self.settle.quiet = normal.quiet.max(Duration::from_millis(200));
                self.search = true;
                let typed = self.single(gen_, &Action::Type { text: one_line(name) }, None, started);
                (self.settle, self.search) = (normal, false);
                let typed = typed?;
                self.live(gen_)?;
                if !typed && !self.practice {
                    return Err(Kind::Failed(NO_NAME));
                }
                let changed = self.enter_and_wait(gen_, started)?;
                // the start menu is gone long before a slow program is there; until then the keys would go to the window from before
                if !matches!(self.next.get(), 0 | Next::POINTER | Next::WAIT) && !self.practice {
                    let t0 = Instant::now();
                    while self.body.start_menu_open() || self.body.foreground() == front {
                        if t0.elapsed() > APPEARS {
                            return Err(Kind::Failed(NOT_IN_FRONT));
                        }
                        self.live(gen_)?;
                        nap(20);
                    }
                    self.store.settle(self.last_press, self.settle, || self.generation.load(Ordering::Relaxed) != gen_);
                }
                Ok(changed)
            }
            // what comes after scrolling is compared with the picture, so that has to have come to rest
            _ => self.press_and_release(gen_, a, Some(basis), started, !matches!(a, Action::Scroll { .. })),
        }
    }

    /// Windows and pages take a moment to appear; a longer wait here saves a useless look at the old screen.
    fn enter_and_wait(&mut self, gen_: u64, started: &mut Option<Instant>) -> Result<bool, Kind> {
        let normal = self.settle;
        self.settle.first = normal.first.max(Duration::from_millis(1000));
        let r = self.single(gen_, &Action::Hotkey { keys: "enter".into() }, None, started);
        self.settle = normal;
        r
    }

    fn single(&mut self, gen_: u64, a: &Action, basis: Option<&Basis>, started: &mut Option<Instant>) -> Result<bool, Kind> {
        self.press_and_release(gen_, a, basis, started, false)
    }

    /// `whole`: this is all there is to the step, so the next one of the same answer may come as soon as it can be done.
    fn press_and_release(&mut self, gen_: u64, a: &Action, basis: Option<&Basis>, started: &mut Option<Instant>, whole: bool) -> Result<bool, Kind> {
        let before = self.store.latest();
        self.press(gen_, a, basis, started)?;
        self.free();
        self.body.finished(a);
        if matches!(a, Action::Hold { .. }) {
            // there is nothing to see yet
            return Ok(false);
        }
        let gone = || self.generation.load(Ordering::Relaxed) != gen_;
        let next = || if whole { self.next.get() } else { 0 };
        let mut moved = self.store.settle(self.last_press, self.settle, || gone() || next() != 0);
        let mut opens = false;
        if next() != 0 && !gone() {
            self.hurried = true;
            // a target that was on the picture already can be pressed at once; the keyboard needs the focus in its place first
            if next() == Next::KEYS || a.point().is_none() {
                let s = self.before_keys(a);
                opens = matches!(a, Action::Hotkey { keys } if has_win(keys));
                moved = self.store.settle(self.last_press, s, gone);
            }
        }
        let (Some(b), Some(now)) = (before, self.store.latest()) else { return Ok(false) };
        if moved && self.store.differs(&b, &now, self.last_press) {
            return Ok(true);
        }
        // a focus ring, a ticked box or a few typed letters are too small to count on the whole screen
        let near = a.point().map(|(x, y)| Rect::around(x, y, 120, 80));
        let small = self.store.changed_samples(&b, &now, self.last_press, near) >= SMALL_CHANGE;
        // what was meant for the start menu or the run box must not end up in the window that is still in front
        if opens && !moved && !small && !self.practice && self.generation.load(Ordering::Relaxed) == gen_ {
            return Err(Kind::Failed(NOTHING_OPENED));
        }
        Ok(small)
    }

    /// How long the next step of the same answer waits for what this one does to the screen.
    fn before_keys(&self, a: &Action) -> Settle {
        let ms = Duration::from_millis;
        match a {
            Action::Hotkey { keys } if has_win(keys) => Settle { first: self.settle.first.max(ms(1000)), ..self.settle },
            Action::Hotkey { keys } if may_open(keys) => self.settle,
            _ => Settle { first: self.settle.first.min(ms(150)), quiet: self.settle.quiet.min(ms(50)), max: self.settle.max.min(ms(400)) },
        }
    }

    fn press(&mut self, gen_: u64, a: &Action, basis: Option<&Basis>, started: &mut Option<Instant>) -> Result<(), Kind> {
        self.live(gen_)?;
        self.last_press = Instant::now();
        // keys go to the window in front, a click to the window under the pointer
        let blocked = match (a, a.point()) {
            (Action::Release, _) => false,
            // it finds out for itself where the button goes down
            (Action::Hold { keys }, _) if keys.starts_with("mouse_") => false,
            (_, Some((x, y))) => self.body.out_of_reach_at(x, y),
            _ => self.body.out_of_reach(),
        };
        if blocked {
            return Err(Kind::Failed(OUT_OF_REACH));
        }
        // keys the user is still holding would turn our click or text into something else
        let t0 = Instant::now();
        while self.body.modifiers_held() {
            if t0.elapsed() > Duration::from_millis(600) {
                return Err(Kind::Stale(KEY_HELD));
            }
            nap(20);
            self.live(gen_)?;
        }
        if let Some(to) = a.point().filter(|_| self.grip.button.is_some()) {
            if a.presses() {
                return Err(Kind::Failed(BUTTON_DOWN));
            }
            *started = Some(Instant::now());
            self.carry(gen_, to)?;
            return self.pointer_step(gen_, a);
        }
        if let Some((x, y)) = a.point() {
            let Some(basis) = basis else { return Err(Kind::Stale(LOOK_AGAIN)) };
            self.marks_agree(a, basis)?;
            match self.aimed.take() {
                Some((g, ax, ay, r, t)) if (g, ax, ay) == (gen_, x, y) => {
                    *started = Some(t);
                    r?;
                }
                _ => {
                    *started = Some(Instant::now());
                    self.travel(gen_, x, y)?;
                }
            }
            return self.borrow(gen_, (x, y), basis, matches!(a, Action::Move { .. }), |me| me.pointer_step(gen_, a));
        }
        self.give_back();
        if let Some(b) = basis {
            self.check(b, None)?;
        }
        started.get_or_insert_with(Instant::now);
        let hold = match self.speed {
            Speed::Deliberate => 60,
            Speed::Balanced => 30,
            Speed::Fast => 15,
        };
        self.last_press = Instant::now();
        match a {
            Action::Hotkey { keys } => self.hotkey(keys, hold)?,
            Action::Type { text } => self.type_text(gen_, text)?,
            Action::Hold { keys } => self.hold(gen_, keys)?,
            Action::Release => {
                if self.grip.button.is_some() {
                    self.pass(gen_, Instant::now() + DROP)?;
                }
                self.last_press = Instant::now();
                self.let_go();
            }
            Action::OpenApp { .. } | Action::Pause { .. } | Action::Wait { .. } => unreachable!("taken apart above"),
            _ => unreachable!("pointer steps return above, everything else is handled by the agent"),
        }
        Ok(())
    }

    fn click(&mut self, b: Button) -> Result<(), Kind> {
        self.last_press = Instant::now();
        self.tip.press();
        Self::sent(self.body.button(b, true))?;
        nap(HOLD);
        Self::sent(self.body.button(b, false))
    }

    /// The part of a pointer step that happens at the target.
    fn pointer_step(&mut self, gen_: u64, a: &Action) -> Result<(), Kind> {
        self.last_press = Instant::now();
        match a {
            Action::Click { .. } => self.click(Button::Left)?,
            Action::RightClick { .. } => {
                self.click(Button::Right)?;
                nap(STAY_MENU - STAY);
            }
            Action::DoubleClick { .. } => {
                self.click(Button::Left)?;
                nap(HOLD);
                self.click(Button::Left)?;
            }
            Action::Drag { to, .. } => self.drag(gen_, *to)?,
            Action::Scroll { down, notches, .. } => {
                for _ in 0..*notches {
                    self.live(gen_)?;
                    self.last_press = Instant::now();
                    Self::sent(self.body.wheel(if *down { -120 } else { 120 }))?;
                    nap(NOTCH);
                }
            }
            _ => {}
        }
        nap(STAY);
        Ok(())
    }

    fn hotkey(&mut self, keys: &str, hold: u64) -> Result<(), Kind> {
        let c = Combo::parse(keys).map_err(|_| Kind::Failed(BAD_KEY))?;
        // what is held already stays as it is
        let keys: Vec<u16> = c.keys.into_iter().filter(|k| !self.grip.keys.contains(k)).collect();
        self.allowed(&keys)?;
        for &k in &keys {
            self.last_press = Instant::now();
            Self::sent(self.body.key(k, true))?;
            nap(hold / 3);
        }
        nap(hold);
        for &k in keys.iter().rev() {
            Self::sent(self.body.key(k, false))?;
        }
        Ok(())
    }

    fn type_text(&mut self, gen_: u64, text: &str) -> Result<(), Kind> {
        let units = text.chars().count().max(1) as u64;
        // the official one was seen to take 3 to 4 ms a letter
        let gap = match self.speed {
            Speed::Deliberate => 40,
            _ if self.search => 12,
            Speed::Balanced => 3,
            Speed::Fast => 2,
        };
        // long texts are typed faster instead of taking many seconds
        let gap = gap.min((1200 / units).max(2));
        for (i, c) in text.replace("\r\n", "\n").chars().enumerate() {
            self.live(gen_).map_err(|_| Kind::Aborted { typed: i })?;
            self.last_press = Instant::now();
            let ok = match c {
                '\n' | '\r' => self.body.key(ENTER, true) && self.body.key(ENTER, false),
                '\t' => self.body.key(TAB, true) && self.body.key(TAB, false),
                c => c.encode_utf16(&mut [0; 2]).iter().all(|&u| self.body.unicode(u)),
            };
            Self::sent(ok)?;
            nap(gap);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::tests::flat;
    use crate::annotate::{Cmd, Ink, tests::text};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{Sender, channel};

    #[derive(Default)]
    struct Shared {
        events: Mutex<Vec<String>>,
        fg: AtomicU64,
        refuse: AtomicBool,
        start: AtomicBool,
        /// An administrator window is in front and covers x < `admin_right`.
        admin: AtomicBool,
        admin_right: std::sync::atomic::AtomicI32,
        /// Runs while a button is being pressed.
        meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    struct FakeBody {
        at: (i32, i32),
        s: Arc<Shared>,
        held: Vec<u16>,
        buttons: Vec<Button>,
    }

    impl FakeBody {
        fn log(&self, e: String) -> bool {
            self.s.events.lock().unwrap().push(e);
            !self.s.refuse.load(Ordering::Relaxed)
        }
    }

    impl InputSink for FakeBody {
        fn cursor(&self) -> (i32, i32) {
            self.at
        }
        fn move_to(&mut self, x: i32, y: i32) -> bool {
            self.at = (x, y);
            self.s.events.lock().unwrap().push(format!("to {x},{y}"));
            true
        }
        fn button(&mut self, b: Button, down: bool) -> bool {
            if let Some(f) = self.s.meanwhile.lock().unwrap().take() {
                f();
            }
            if down { self.buttons.push(b) } else { self.buttons.retain(|&h| h != b) }
            self.log(format!("{b:?} {}", if down { "down" } else { "up" }))
        }
        fn key(&mut self, vk: u16, down: bool) -> bool {
            if down { self.held.push(vk) } else { self.held.retain(|&k| k != vk) }
            self.log(format!("key {vk:#x} {down}"))
        }
        fn unicode(&mut self, u: u16) -> bool {
            self.log(format!("u{u:x}"))
        }
        fn wheel(&mut self, d: i32) -> bool {
            self.log(format!("wheel {d}"))
        }
        fn foreground(&self) -> u64 {
            self.s.fg.load(Ordering::Relaxed)
        }
        fn start_menu_open(&self) -> bool {
            self.s.start.load(Ordering::Relaxed)
        }
        fn out_of_reach(&self) -> bool {
            self.s.admin.load(Ordering::Relaxed)
        }
        fn out_of_reach_at(&self, x: i32, _: i32) -> bool {
            self.out_of_reach() && x < self.s.admin_right.load(Ordering::Relaxed)
        }
        fn release_but(&mut self, keys: &[u16], button: Option<Button>) {
            for k in std::mem::take(&mut self.held) {
                if keys.contains(&k) { self.held.push(k) } else { self.log(format!("key {k:#x} false")); }
            }
            for b in std::mem::take(&mut self.buttons) {
                if button == Some(b) { self.buttons.push(b) } else { self.log(format!("{b:?} up")); }
            }
        }
    }

    /// Where the user's pointer rests.
    const HOME: Point = (30, 40);

    struct Rig {
        s: Arc<Shared>,
        store: Arc<FrameStore>,
        gen_: Arc<AtomicU64>,
        lease: Arc<Lease>,
        tx: Sender<Job>,
        rx: Receiver<Outcome>,
        basis: Basis,
        ink: Ink,
        next: Arc<Next>,
        thread: std::thread::JoinHandle<()>,
    }

    fn rig(speed: Speed) -> Rig {
        rig_with(speed, false)
    }

    fn rig_with(speed: Speed, practice: bool) -> Rig {
        let ms = Duration::from_millis;
        let (s, store, gen_) = (Arc::new(Shared::default()), Arc::new(FrameStore::default()), Arc::new(AtomicU64::new(1)));
        store.push(flat(800, 600, 200));
        let lease = Arc::new(Lease::default());
        let ink = Ink::unseen(|_| ());
        let next = Arc::new(Next::default());
        let h = Executor {
            body: Box::new(FakeBody { at: HOME, s: s.clone(), held: vec![], buttons: vec![] }),
            tip: Tip::default(),
            marks: ink.watch.clone(),
            lease: lease.clone(),
            still: ms(50),
            patience: ms(200),
            store: store.clone(),
            speed,
            settle: Settle { first: ms(30), quiet: ms(20), max: ms(100) },
            generation: gen_.clone(),
            reserved: vec![Combo::parse("ctrl+alt+shift+enter").unwrap()],
            aimed: None,
            practice,
            last_press: Instant::now(),
            hurried: false,
            rested: false,
            drifted: false,
            next: next.clone(),
            follows: false,
            grip: Grip::default(),
            search: false,
        };
        let ((tx, jrx), (otx, rx)) = (channel(), channel());
        let thread = std::thread::spawn(move || h.run(jrx, move |o| drop(otx.send(o))));
        let basis = Basis { frame: store.latest().unwrap(), foreground: 0, marks: 0, insist: false };
        Rig { s, store, gen_, lease, tx, rx, basis, ink, next, thread }
    }

    impl Rig {
        fn go(&self, action: Action) -> Kind {
            self.outcome(action).kind
        }
        fn outcome(&self, action: Action) -> Outcome {
            self.tx.send(Job::Do { gen_: 1, step: 0, action, basis: self.basis.clone(), follows: false }).unwrap();
            self.rx.recv_timeout(Duration::from_secs(3)).unwrap()
        }
        /// A picture like the first one with a small dark patch, once the body has done something.
        fn patch_after_input(&self, r: Rect) {
            let (store, s) = (self.store.clone(), self.s.clone());
            std::thread::spawn(move || {
                for _ in 0..200 {
                    if !s.events.lock().unwrap().is_empty() {
                        let mut f = flat(800, 600, 200);
                        crate::frame::tests::paint(&mut f, r, 0);
                        return store.push(f);
                    }
                    nap(2);
                }
            });
        }
        fn events(&self) -> Vec<String> {
            std::mem::take(&mut self.s.events.lock().unwrap())
        }
    }

    /// The program crashes with a key and a mouse button down and in the middle of a step.
    #[tokio::test]
    async fn a_crash_leaves_nothing_held_down() {
        let r = rig(Speed::Fast);
        for a in [Action::Move { x: 100, y: 100 }, hold("w"), hold("mouse_left")] {
            assert_eq!(r.go(a), FINE);
        }
        r.events();
        r.tx.send(Job::Do { gen_: 1, step: 0, action: Action::Pause { ms: 10_000 }, basis: r.basis.clone(), follows: true }).unwrap();
        r.next.set(Some(&Action::Click { x: 9, y: 9 }), false);
        nap(100);
        let (s, t, tx) = (r.s.clone(), Instant::now(), r.tx);
        let crash = async move {
            let _the_way_to_the_hands = tx;
            tokio::task::yield_now().await;
            panic!("a crash, on purpose");
        };
        let end = tokio::spawn(until_let_go(crash, r.gen_.clone(), r.thread)).await;
        assert!(end.unwrap_err().is_panic(), "it is still a crash");
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let e = std::mem::take(&mut *s.events.lock().unwrap());
        let e = buttons_and_keys(&e);
        assert_eq!(e[e.len() - 2..], ["Left up", "key 0x57 false"], "{e:?}");
    }

    #[test]
    fn click_after_aim() {
        let r = rig(Speed::Fast);
        r.tx.send(Job::Aim { gen_: 1, x: 400, y: 300, basis: r.basis.clone() }).unwrap();
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Done { changed: false });
        assert_eq!(r.events(), ["to 400,300", "Left down", "Left up", "to 30,40"], "borrowed only for the click");
        r.go(Action::DoubleClick { x: 50, y: 50 });
        assert_eq!(r.events(), ["to 50,50", "Left down", "Left up", "Left down", "Left up", "to 30,40"]);
        r.go(Action::Scroll { x: 9, y: 9, down: true, notches: 2 });
        assert_eq!(r.events(), ["to 9,9", "wheel -120", "wheel -120", "to 30,40"]);
    }

    #[test]
    fn a_pause_counts_from_the_step_before_and_can_be_cut_short() {
        let r = rig(Speed::Fast);
        let then = |action| r.tx.send(Job::Do { gen_: 1, step: 0, action, basis: r.basis.clone(), follows: true }).unwrap();
        let done = || r.rx.recv_timeout(Duration::from_secs(3)).unwrap();
        r.next.set(Some(&Action::Pause { ms: 300 }), false);
        let (_, t) = (r.outcome(Action::Click { x: 400, y: 300 }), Instant::now());
        r.next.set(Some(&Action::Click { x: 400, y: 300 }), true);
        then(Action::Pause { ms: 300 });
        assert_eq!(done().kind, Kind::Done { changed: false });
        assert!((200..340).contains(&t.elapsed().as_millis()), "{:?}", t.elapsed());
        r.events();
        then(Action::Pause { ms: 60_000 });
        nap(30);
        r.gen_.store(2, Ordering::Relaxed);
        assert_eq!(done().kind, Kind::Aborted { typed: 0 }, "the user has something else in mind");
        assert!(r.events().is_empty());
    }

    impl Rig {
        /// The next step of the same answer; how long it took, and whether it went by the screen.
        fn then(&self, action: Action) -> (Kind, bool, u128) {
            let t = Instant::now();
            self.tx.send(Job::Do { gen_: 1, step: 0, action, basis: self.basis.clone(), follows: true }).unwrap();
            let o = self.rx.recv_timeout(Duration::from_secs(4)).unwrap();
            (o.kind, o.rested, t.elapsed().as_millis())
        }
        /// The screen changes after so many milliseconds.
        fn changes_after(&self, ms: u64) {
            let store = self.store.clone();
            std::thread::spawn(move || {
                nap(ms);
                store.push(flat(800, 600, 90));
            });
        }
    }

    #[test]
    fn a_pause_with_nothing_after_it_goes_by_the_screen() {
        let clicked = || {
            let r = rig(Speed::Fast);
            r.next.set(Some(&Action::Pause { ms: 900 }), false);
            r.go(Action::Click { x: 400, y: 300 });
            r
        };
        let r = clicked();
        r.next.none_comes();
        r.changes_after(100);
        let (kind, rested, took) = r.then(Action::Pause { ms: 900 });
        assert!(kind == Kind::Done { changed: true } && rested && (80..400).contains(&took), "it changed and came to rest: {took}");
        let r = clicked();
        r.next.none_comes();
        let (_, rested, took) = r.then(Action::Pause { ms: 900 });
        assert!(rested && (700..1100).contains(&took), "if nothing happens, no longer than was asked for: {took}");
        // it may turn out only on the way
        let r = clicked();
        r.next.set(None, false);
        let next = r.next.clone();
        std::thread::spawn(move || {
            nap(200);
            next.none_comes();
        });
        r.changes_after(50);
        let (_, rested, took) = r.then(Action::Pause { ms: 900 });
        assert!(rested && (180..500).contains(&took), "{took}");
        // before another step, or as long as nobody knows, the time counts
        for next in [None, Some(Action::Click { x: 9, y: 9 })] {
            let r = clicked();
            r.next.set(next.as_ref(), false);
            r.changes_after(50);
            let (_, rested, took) = r.then(Action::Pause { ms: 900 });
            assert!(!rested && (700..1100).contains(&took), "{took}");
        }
        // and as long as something is held down, for that may be what is meant
        let r = rig(Speed::Fast);
        r.go(Action::Hold { keys: "w".into() });
        r.next.none_comes();
        let (_, rested, took) = r.then(Action::Pause { ms: 600 });
        assert!(!rested && took >= 500, "{took}");
    }

    #[test]
    fn waiting_for_the_next_picture_is_patient_and_can_be_cut_short() {
        let r = rig(Speed::Fast);
        r.next.set(Some(&Action::Wait { on: crate::action::WaitFor::Screen }), false);
        let wait = || Action::Wait { on: crate::action::WaitFor::Screen };
        r.go(Action::Click { x: 400, y: 300 });
        r.changes_after(700);
        let (kind, _, took) = r.then(wait());
        assert!(kind == Kind::Done { changed: true } && (650..1100).contains(&took), "a page that comes late: {took}");
        r.go(Action::Click { x: 400, y: 300 });
        let (kind, _, took) = r.then(wait());
        assert!(kind == Kind::Done { changed: false } && (1300..1800).contains(&took), "nothing comes at all: {took}");
        r.tx.send(Job::Do { gen_: 1, step: 0, action: wait(), basis: r.basis.clone(), follows: true }).unwrap();
        r.gen_.store(2, Ordering::Relaxed);
        assert_eq!(r.rx.recv_timeout(Duration::from_millis(500)).unwrap().kind, Kind::Aborted { typed: 0 }, "the user has something else in mind");
    }

    #[test]
    fn typing_waits_for_the_window_of_a_program_just_opened() {
        for comes in [true, false] {
            let r = rig(Speed::Fast);
            // the start menu, and the letters in it
            r.patch_after_input(Rect { x0: 100, y0: 100, x1: 500, y1: 500 });
            let (s, store) = (r.s.clone(), r.store.clone());
            std::thread::spawn(move || {
                nap(60);
                store.push(flat(800, 600, 90));
                nap(400);
                if comes {
                    s.fg.store(5, Ordering::Relaxed);
                }
            });
            r.next.set(Some(&Action::Type { text: "a".into() }), false);
            let (t, kind) = (Instant::now(), r.go(Action::OpenApp { name: "n".into() }));
            if comes {
                assert!(matches!(kind, Kind::Done { .. }) && t.elapsed() >= Duration::from_millis(440), "{kind:?} {:?}", t.elapsed());
            } else {
                assert_eq!(kind, Kind::Failed(NOT_IN_FRONT), "or the text would end up in the window from before");
            }
        }
    }

    #[test]
    fn a_waiting_step_shortens_the_look_at_the_screen() {
        let r = rig(Speed::Fast);
        let key = |k: &str| Action::Hotkey { keys: k.into() };
        r.next.set(Some(&Action::Click { x: 9, y: 9 }), false);
        let o = r.outcome(Action::Click { x: 400, y: 300 });
        assert!(o.hurried && o.acted.elapsed() < Duration::from_millis(45), "{:?}", o.acted.elapsed());
        r.next.set(Some(&key("enter")), false);
        let o = r.outcome(Action::Type { text: "ab".into() });
        assert!(o.hurried && o.kind == Kind::Done { changed: false }, "typing goes on even if nothing is to be seen");
        assert_eq!(r.outcome(key("ctrl+a")).kind, Kind::Done { changed: false });
        assert_eq!(r.outcome(key("win+r")).kind, Kind::Failed(NOTHING_OPENED), "the text would go to the window behind it");
        r.next.set(None, false);
        let o = r.outcome(key("win+r"));
        assert!(!o.hurried && o.kind == Kind::Done { changed: false });
    }

    #[test]
    fn the_loan_is_short() {
        let r = rig(Speed::Deliberate);
        r.tx.send(Job::Aim { gen_: 1, x: 400, y: 300, basis: r.basis.clone() }).unwrap();
        let t = Arc::new(Mutex::new(None));
        let t2 = t.clone();
        *r.s.meanwhile.lock().unwrap() = Some(Box::new(move || *t2.lock().unwrap() = Some(Instant::now())));
        r.tx.send(Job::Do { gen_: 1, step: 0, action: Action::Click { x: 400, y: 300 }, basis: r.basis.clone(), follows: false }).unwrap();
        while r.s.events.lock().unwrap().len() < 4 {
            nap(1);
        }
        let ms = t.lock().unwrap().unwrap().elapsed().as_millis();
        assert!(ms < 80, "{ms} ms");
    }

    #[test]
    fn what_the_user_moves_meanwhile_is_kept() {
        let r = rig(Speed::Fast);
        let l = r.lease.clone();
        *r.s.meanwhile.lock().unwrap() = Some(Box::new(move || {
            l.on_move((6, -4), Instant::now());
        }));
        r.go(Action::Click { x: 400, y: 300 });
        assert_eq!(r.events().last().unwrap(), "to 36,36");
    }

    #[test]
    fn waits_for_a_moving_mouse_but_not_forever() {
        let r = rig(Speed::Fast);
        r.lease.on_move((1, 1), Instant::now());
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Done { changed: false }, "it stopped in time");
        r.events();
        let (l, on) = (r.lease.clone(), Arc::new(AtomicBool::new(true)));
        let on2 = on.clone();
        std::thread::spawn(move || {
            while on2.load(Ordering::Relaxed) {
                l.on_move((1, 1), Instant::now());
                nap(5);
            }
        });
        nap(20);
        assert_eq!(r.go(Action::Click { x: 100, y: 300 }), Kind::Stale(MOUSE_BUSY));
        assert!(r.events().is_empty(), "the pointer was not touched");
        on.store(false, Ordering::Relaxed);
    }

    #[test]
    fn the_pointer_comes_back_after_every_trouble() {
        let r = rig(Speed::Fast);
        r.s.refuse.store(true, Ordering::Relaxed);
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Failed(REFUSED));
        assert_eq!(r.events(), ["to 400,300", "Left down", "Left up", "to 30,40"]);
        // the user clicks while we scroll
        let r = rig(Speed::Fast);
        r.tx.send(Job::Do { gen_: 1, step: 0, action: Action::Scroll { x: 9, y: 9, down: true, notches: 30 }, basis: r.basis.clone(), follows: false }).unwrap();
        while r.s.events.lock().unwrap().len() < 3 {
            nap(1);
        }
        r.gen_.store(2, Ordering::Relaxed);
        assert_eq!(r.rx.recv().unwrap().kind, Kind::Aborted { typed: 0 });
        let e = r.events();
        assert!(e.len() < 10 && e.last().unwrap() == "to 30,40", "{e:?}");
        assert_eq!(r.lease.home(), None);
    }

    #[test]
    fn hovering_parks_the_pointer_until_the_next_step() {
        let r = rig(Speed::Fast);
        r.go(Action::Move { x: 400, y: 300 });
        assert_eq!(r.events(), ["to 400,300"]);
        r.go(Action::Click { x: 420, y: 330 });
        assert_eq!(r.events(), ["to 420,330", "Left down", "Left up", "to 30,40"], "home is still the user's place");
        r.go(Action::Move { x: 400, y: 300 });
        r.go(Action::Hotkey { keys: "a".into() });
        assert_eq!(r.events(), ["to 400,300", "to 30,40", "key 0x41 true", "key 0x41 false"]);
    }

    #[test]
    fn practice_never_touches_the_pointer() {
        let r = rig_with(Speed::Fast, true);
        r.lease.on_move((1, 1), Instant::now());
        r.go(Action::Click { x: 400, y: 300 });
        assert_eq!(r.events(), ["Left down", "Left up"], "these go to a body that ignores them");
        assert_eq!(r.lease.home(), None, "the user's movement is never held back");
    }

    #[test]
    fn stale_screen_means_no_click() {
        let r = rig(Speed::Fast);
        r.store.push(flat(800, 600, 20));
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Stale(TARGET_CHANGED));
        r.store.push(flat(800, 600, 200));
        r.s.fg.store(9, Ordering::Relaxed);
        assert!(matches!(r.go(Action::Type { text: "x".into() }), Kind::Stale(_)));
        assert!(r.events().is_empty());
    }

    #[test]
    fn a_changed_target_is_sent_back_once_and_not_for_ever() {
        let mut r = rig(Speed::Fast);
        r.store.push(flat(800, 600, 20));
        let o = r.outcome(Action::Click { x: 400, y: 300 });
        assert_eq!((o.kind, o.drifted), (Kind::Stale(TARGET_CHANGED), false));
        r.basis.insist = true;
        let o = r.outcome(Action::Click { x: 400, y: 300 });
        assert_eq!((o.kind, o.drifted), (Kind::Done { changed: false }, true));
        assert!(r.events().contains(&"Left down".to_string()));
        // another window is another matter
        r.s.fg.store(9, Ordering::Relaxed);
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Stale(OTHER_WINDOW));
    }

    /// A game: everything moves all the time, but for a menu bar at the top.
    #[test]
    fn what_never_stops_moving_is_pressed_at_once() {
        let mut r = rig(Speed::Fast);
        let (store, on) = (r.store.clone(), Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let bar = Arc::new(AtomicU8::new(200));
        let (going, shade) = (on.clone(), bar.clone());
        let h = std::thread::spawn(move || {
            for i in 0u32.. {
                if !going.load(Ordering::Relaxed) {
                    break;
                }
                let mut f = flat(800, 600, if i % 2 == 0 { 10 } else { 120 });
                crate::frame::tests::paint(&mut f, Rect { x0: 0, y0: 0, x1: 800, y1: 128 }, shade.load(Ordering::Relaxed));
                store.push(f);
                nap(30);
            }
        });
        nap(1000);
        let mut n = 0;
        for _ in 0..6 {
            r.basis.frame = r.store.latest().unwrap();
            // the time the model takes
            nap(215);
            let o = r.outcome(Action::Click { x: 400, y: 400 });
            assert!(matches!(o.kind, Kind::Done { .. }), "{:?}", o.kind);
            n += o.drifted as u32;
        }
        assert!(n > 0, "at least one of them looked different by then");
        // the bar does not move by itself, so a change there still counts
        r.basis.frame = r.store.latest().unwrap();
        assert!(!r.outcome(Action::Click { x: 400, y: 50 }).drifted);
        r.basis.frame = r.store.latest().unwrap();
        bar.store(30, Ordering::Relaxed);
        nap(100);
        assert_eq!(r.go(Action::Click { x: 400, y: 50 }), Kind::Stale(TARGET_CHANGED));
        on.store(false, Ordering::Relaxed);
        h.join().unwrap();
    }

    #[test]
    fn a_target_under_our_own_text_is_not_clicked() {
        let mut r = rig(Speed::Fast);
        r.ink.run(text("t1", (380.0, 290.0), "点这里"));
        r.basis.marks = r.ink.watch.rev();
        for a in [Action::Click { x: 400, y: 300 }, Action::DoubleClick { x: 400, y: 300 }, Action::RightClick { x: 400, y: 300 }] {
            assert_eq!(r.go(a), Kind::Covered("t1".into()));
        }
        assert!(r.events().is_empty(), "nothing was pressed");
        assert_eq!(r.go(Action::Click { x: 300, y: 300 }), Kind::Done { changed: false }, "beside it is fine");
        r.go(Action::Scroll { x: 400, y: 300, down: true, notches: 1 });
        assert!(r.events().contains(&"wheel -120".to_string()), "the wheel goes through to the page");
        r.ink.run(Cmd::Move { id: "t1".into(), corner: (600.0, 500.0) });
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Stale(MARKS_CHANGED), "free now, but the picture still shows the text");
        r.basis.marks = r.ink.watch.rev();
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Done { changed: false });
        r.events();
        r.ink.run(Cmd::Close { id: "t1".into() });
        assert_eq!(r.go(Action::Click { x: 400, y: 300 }), Kind::Done { changed: false }, "what the user closes is no reason to look again");
    }

    #[test]
    fn takeover_stops_before_the_click() {
        let r = rig(Speed::Deliberate);
        r.tx.send(Job::Do { gen_: 1, step: 0, action: Action::Click { x: 700, y: 500 }, basis: r.basis.clone(), follows: false }).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        let t = Instant::now();
        r.gen_.store(2, Ordering::Relaxed);
        assert_eq!(r.rx.recv().unwrap().kind, Kind::Aborted { typed: 0 });
        assert!(t.elapsed() < Duration::from_millis(40), "{:?}", t.elapsed());
        assert!(r.events().is_empty());
    }

    #[test]
    fn typing_can_be_interrupted() {
        let r = rig(Speed::Deliberate);
        r.tx.send(Job::Do { gen_: 1, step: 0, action: Action::Type { text: "a".repeat(80) }, basis: r.basis.clone(), follows: false }).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        r.gen_.store(2, Ordering::Relaxed);
        let Kind::Aborted { typed } = r.rx.recv().unwrap().kind else { panic!() };
        assert!((2..40).contains(&typed), "{typed}");
        assert_eq!(r.events().len(), typed);
    }

    #[test]
    fn long_texts_do_not_take_long() {
        let r = rig(Speed::Balanced);
        r.s.start.store(true, Ordering::Relaxed);
        let took = |n: usize, app: bool| {
            let text = "a".repeat(n);
            let t = Instant::now();
            r.go(if app { Action::OpenApp { name: text } } else { Action::Type { text } });
            assert_eq!(r.events().iter().filter(|e| *e == "u61").count(), n, "nothing is lost");
            t.elapsed().as_millis()
        };
        let (short, long) = (took(40, false), took(500, false));
        println!("40 letters {short} ms, 500 letters {long} ms");
        assert!(short < 400 && long < 2500, "{short} {long}");
        assert!(took(40, true) > 480, "the start menu gets its time");
    }

    #[test]
    fn keys_text_and_refusals() {
        let r = rig(Speed::Fast);
        r.go(Action::Hotkey { keys: "ctrl+s".into() });
        assert_eq!(r.events(), ["key 0x11 true", "key 0x53 true", "key 0x53 false", "key 0x11 false"]);
        r.go(Action::Type { text: "你\n😀".into() });
        assert_eq!(r.events(), ["u4f60", "key 0xd true", "key 0xd false", "ud83d", "ude00"]);
        for bad in ["ctrl+alt+shift+enter", "win+l", "ctrl+nonsense"] {
            assert!(matches!(r.go(Action::Hotkey { keys: bad.into() }), Kind::Failed(_)), "{bad}");
        }
        assert!(r.events().is_empty());
        r.s.refuse.store(true, Ordering::Relaxed);
        assert!(matches!(r.go(Action::Hotkey { keys: "ctrl+s".into() }), Kind::Failed(_)));
        assert_eq!(r.events().last().unwrap(), "key 0x11 false", "nothing stays pressed after a refusal");
    }

    #[test]
    fn open_app_types_only_into_an_open_start_menu() {
        let r = rig(Speed::Fast);
        assert!(matches!(r.go(Action::OpenApp { name: "计算器".into() }), Kind::Failed(_)));
        assert_eq!(r.events(), ["key 0x5b true", "key 0x5b false"], "nothing typed, no enter");

        let r = rig(Speed::Fast);
        let (store, s) = (r.store.clone(), r.s.clone());
        std::thread::spawn(move || {
            // the screen answers every event burst
            let mut seen = 0;
            for _ in 0..400 {
                let n = s.events.lock().unwrap().len();
                if n != seen {
                    seen = n;
                    store.push(flat(800, 600, n as u8 * 30));
                }
                nap(3);
            }
        });
        assert_eq!(r.go(Action::OpenApp { name: "a\nb".into() }), Kind::Done { changed: true });
        assert_eq!(r.events(), ["key 0x5b true", "key 0x5b false", "u61", "u20", "u62", "key 0xd true", "key 0xd false"]);
    }

    #[test]
    fn an_administrator_window_gets_nothing_and_the_others_can_still_be_clicked() {
        let r = rig(Speed::Fast);
        r.s.admin.store(true, Ordering::Relaxed);
        r.s.admin_right.store(300, Ordering::Relaxed);
        assert_eq!(r.go(Action::Click { x: 200, y: 100 }), Kind::Failed(OUT_OF_REACH));
        assert_eq!(r.go(Action::Type { text: "x".into() }), Kind::Failed(OUT_OF_REACH), "keys go to the window in front");
        assert!(r.events().is_empty());
        assert_eq!(r.go(Action::Click { x: 400, y: 100 }), Kind::Done { changed: false });
        assert!(r.events().contains(&"Left down".to_string()));
    }

    #[test]
    fn tools_that_run_as_administrator_can_be_opened() {
        let r = rig(Speed::Fast);
        assert_eq!(r.go(Action::Hotkey { keys: "ctrl+shift+esc".into() }), Kind::Done { changed: false });
        assert_eq!(r.events().len(), 6);
        r.s.start.store(true, Ordering::Relaxed);
        r.go(Action::OpenApp { name: "任务管理器".into() });
        assert!(r.events().contains(&"u4efb".to_string()), "typed into the start menu like any other name");
    }

    fn buttons_and_keys(e: &[String]) -> Vec<&str> {
        e.iter().map(String::as_str).filter(|e| !e.starts_with("to ")).collect()
    }

    fn hold(keys: &str) -> Action {
        Action::Hold { keys: keys.into() }
    }

    const FINE: Kind = Kind::Done { changed: false };

    #[test]
    fn dragging_takes_the_pointer_all_the_way_and_brings_it_back() {
        let r = rig(Speed::Fast);
        let t = Instant::now();
        assert_eq!(r.go(Action::Drag { x: 100, y: 100, to: (500, 100) }), FINE);
        assert!(t.elapsed() < Duration::from_millis(900), "{:?}", t.elapsed());
        let e = r.events();
        let at = |what: &str| e.iter().position(|e| e == what).unwrap();
        let (down, up) = (at("Left down"), at("Left up"));
        assert_eq!(e[down - 1], "to 100,100");
        let way = &e[down + 1..up];
        assert!(way.len() > 10 && way.iter().all(|e| e.starts_with("to ") && e.ends_with(",100")) && way.last().unwrap() == "to 500,100", "{e:?}");
        assert_eq!((e.last().unwrap().as_str(), r.lease.home()), ("to 30,40", None));
    }

    #[test]
    fn a_held_button_stays_down_between_answers_and_drags() {
        let r = rig(Speed::Fast);
        r.go(Action::Move { x: 100, y: 100 });
        assert_eq!(r.go(hold("mouse_left")), FINE);
        assert_eq!(buttons_and_keys(&r.events()), ["Left down"]);
        nap(150);
        assert!(r.events().is_empty(), "nothing happens while the model thinks");
        assert_eq!(r.go(Action::Click { x: 9, y: 9 }), Kind::Failed(BUTTON_DOWN));
        assert_eq!(r.go(Action::Move { x: 300, y: 200 }), FINE);
        let e = r.events();
        assert!(e.len() > 5 && e.iter().all(|e| e.starts_with("to ")) && e.last().unwrap() == "to 300,200", "{e:?}");
        assert_eq!(r.go(Action::Release), FINE);
        assert_eq!(r.events(), ["Left up", "to 30,40"]);
    }

    #[test]
    fn held_keys_stay_for_the_steps_that_follow() {
        let r = rig(Speed::Fast);
        for a in [hold("ctrl"), Action::Click { x: 90, y: 90 }, Action::Click { x: 200, y: 90 }, Action::Hotkey { keys: "ctrl+c".into() }] {
            assert_eq!(r.go(a), FINE);
        }
        assert!(r.lease.keys_held(), "the hooks have to know");
        assert_eq!(r.go(Action::Type { text: "abc".into() }), Kind::Failed(KEYS_DOWN));
        assert_eq!(r.go(Action::Release), FINE);
        let e = r.events();
        assert_eq!(buttons_and_keys(&e), ["key 0x11 true", "Left down", "Left up", "Left down", "Left up", "key 0x43 true", "key 0x43 false", "key 0x11 false"]);
        assert!(!r.lease.keys_held());
        r.go(hold("ctrl+alt+shift"));
        assert_eq!(r.go(Action::Hotkey { keys: "enter".into() }), Kind::Failed(FORBIDDEN), "together they would be our own hotkey");
    }

    #[test]
    fn a_held_key_repeats_like_a_real_one() {
        let r = rig(Speed::Fast);
        r.go(hold("w"));
        r.go(Action::Pause { ms: 650 });
        r.go(Action::Release);
        let e = r.events();
        let n = e.iter().filter(|e| *e == "key 0x57 true").count();
        assert!((3..=7).contains(&n) && e.last().unwrap() == "key 0x57 false", "{e:?}");
    }

    #[test]
    fn nothing_stays_down_for_ever() {
        let next = |r: &Rig| {
            let o = r.rx.recv_timeout(Duration::from_secs(3)).unwrap();
            (o.step, o.kind)
        };
        // no further step comes
        let r = rig(Speed::Fast);
        r.go(hold("shift"));
        assert_eq!(next(&r), (0, Kind::Failed(LET_GO)));
        assert_eq!(r.events().last().unwrap(), "key 0x10 false");
        // the user clicks, or stops everything
        let r = rig(Speed::Fast);
        r.go(Action::Move { x: 100, y: 100 });
        r.go(hold("mouse_left"));
        let t = Instant::now();
        r.gen_.store(2, Ordering::Relaxed);
        assert_eq!(next(&r), (0, Kind::Failed(BROKEN_OFF)));
        assert!(t.elapsed() < Duration::from_millis(80), "{:?}", t.elapsed());
        assert!(r.events().ends_with(&["Left up".into(), "to 30,40".into()]));
        // the user pulls the mouse away
        let r = rig(Speed::Fast);
        r.go(Action::Move { x: 100, y: 100 });
        r.go(hold("mouse_left"));
        r.lease.on_move((60, 0), Instant::now());
        assert_eq!(next(&r), (0, Kind::Failed(TAKEN_BACK)));
        let e = r.events();
        assert_eq!(e[e.len() - 2..], ["Left up", "to 90,40"], "back to where the user's hand is by now");
        // the program ends
        let r = rig(Speed::Fast);
        r.go(hold("shift"));
        let s = r.s.clone();
        drop(r);
        nap(50);
        assert_eq!(s.events.lock().unwrap().last().unwrap(), "key 0x10 false");
    }

    #[test]
    fn a_few_typed_letters_count_as_a_change() {
        let r = rig(Speed::Fast);
        r.patch_after_input(Rect { x0: 100, y0: 100, x1: 112, y1: 110 });
        let o = r.outcome(Action::Type { text: "ab".into() });
        assert_eq!(o.kind, Kind::Done { changed: true });
        r.events();
        // a caret is not
        let r = rig(Speed::Fast);
        r.patch_after_input(Rect { x0: 100, y0: 100, x1: 102, y1: 118 });
        assert_eq!(r.go(Action::Type { text: "ab".into() }), Kind::Done { changed: false });
    }

    #[test]
    fn a_small_change_counts_only_near_the_click() {
        let r = rig(Speed::Fast);
        r.patch_after_input(Rect { x0: 700, y0: 40, x1: 712, y1: 50 });
        assert_eq!(r.go(Action::Click { x: 300, y: 300 }), Kind::Done { changed: false }, "far away: something else");
        let r = rig(Speed::Fast);
        r.patch_after_input(Rect { x0: 320, y0: 310, x1: 332, y1: 320 });
        let o = r.outcome(Action::Click { x: 300, y: 300 });
        assert_eq!(o.kind, Kind::Done { changed: true });
    }

    #[test]
    fn an_open_start_menu_gets_new_text_instead_of_win() {
        let r = rig(Speed::Fast);
        r.s.start.store(true, Ordering::Relaxed);
        let (store, s) = (r.store.clone(), r.s.clone());
        std::thread::spawn(move || {
            let mut seen = 0;
            for _ in 0..400 {
                let n = s.events.lock().unwrap().len();
                if n != seen {
                    seen = n;
                    store.push(flat(800, 600, n as u8 * 30));
                }
                nap(3);
            }
        });
        assert_eq!(r.go(Action::OpenApp { name: "c".into() }), Kind::Done { changed: true });
        assert_eq!(r.events(), ["key 0x11 true", "key 0x41 true", "key 0x41 false", "key 0x11 false", "u63", "key 0xd true", "key 0xd false"]);
    }

    #[test]
    fn path_is_smooth_and_exact() {
        for (sp, max) in [(Speed::Deliberate, 1000), (Speed::Balanced, 380), (Speed::Fast, 130)] {
            let (p, d) = path((10, 10), (1800, 900), sp);
            assert_eq!(*p.last().unwrap(), (1800, 900));
            assert!(d <= Duration::from_millis(max));
            let first = (p[0].0 - 10).abs() + (p[0].1 - 10).abs();
            assert!(first < 60, "{sp:?} starts gently: {first}");
        }
        assert!(path((5, 5), (5, 5), Speed::Fast).0.is_empty());
    }
}
