//! A pretend desktop for tests: still pictures plus rules such as "click in this box -> show that picture".
//! It may have a second display; boxes are in desktop coordinates, so a box on the second display starts at its x.
use crate::action::Action;
use crate::frame::{Frame, FrameStore, Rect};
use crate::annotate::{Draw, Layer, Measure, Painter, Rf};
use crate::annotate_window::D2;
use crate::keys;
use crate::log::Log;
use crate::displays::{Display, View};
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct RuleFile {
    /// Action name, or several separated by "|".
    r#do: String,
    /// Target box for pointer actions: x0, y0, x1, y1.
    r#box: Option<[f64; 4]>,
    /// Where something that is dragged has to be let go.
    drop: Option<[f64; 4]>,
    /// Pattern for typed text or the normalized key combination.
    text: Option<String>,
    to: String,
    /// Time until the new picture appears.
    #[serde(default = "default_delay")]
    delay_ms: u64,
}

fn default_delay() -> u64 {
    80
}

#[derive(Clone, Deserialize)]
struct Then {
    to: String,
    after_ms: u64,
}

#[derive(Deserialize)]
struct StateFile {
    /// The primary display.
    image: String,
    /// The second display, if the pretend desktop has one; otherwise the file's `second`.
    #[serde(default)]
    second: Option<String>,
    /// Display of the window in front.
    #[serde(default)]
    front: usize,
    /// The window in front runs as administrator.
    #[serde(default)]
    admin: bool,
    /// Where that window is; the rest of the screen belongs to normal windows. Missing: all of it.
    #[serde(default)]
    admin_box: Option<[f64; 4]>,
    /// What comes next all by itself, for the first state counted from the first sound.
    #[serde(default)]
    then: Option<Then>,
    /// Rules shared by several states.
    #[serde(default)]
    also: Vec<String>,
    #[serde(default)]
    on: Vec<RuleFile>,
}

#[derive(Deserialize)]
struct SimFile {
    start: String,
    /// x, y of a second display right next to the first one, the same size.
    #[serde(default)]
    second_at: Option<[i32; 2]>,
    #[serde(default)]
    second: Option<String>,
    states: HashMap<String, StateFile>,
    #[serde(default)]
    shared: HashMap<String, Vec<RuleFile>>,
}

struct Rule {
    names: Vec<String>,
    area: Option<Rect>,
    drop: Option<Rect>,
    text: Option<Regex>,
    to: String,
    delay: Duration,
}

struct State {
    images: Vec<Arc<Frame>>,
    front: usize,
    admin: bool,
    admin_box: Option<Rect>,
    then: Option<Then>,
    rules: Vec<Arc<Rule>>,
}

pub struct Sim {
    states: HashMap<String, State>,
    current: Mutex<String>,
    displays: Vec<Display>,
    view: Mutex<Option<Arc<View>>>,
    /// Our marks, which lie over every picture as they do on a real screen; and whether the store has yet to see the newest ones.
    marks: Mutex<Option<Layer>>,
    marked: AtomicBool,
    /// Where the pointer was put last, and where a mouse button went down that is still held.
    hand: Mutex<((i32, i32), Option<(i32, i32)>)>,
    store: Arc<FrameStore>,
    log: Log,
}

/// Paints marks over the pretend desktop.
pub struct SimPainter {
    d2: D2,
    sim: Arc<Sim>,
}

impl SimPainter {
    pub fn new(sim: Arc<Sim>) -> Result<Self> {
        Ok(Self { d2: D2::new()?, sim })
    }
}

impl Measure for SimPainter {
    fn text(&self, text: &str, font: f32, max_w: f32) -> (f32, f32) {
        self.d2.text(text, font, max_w)
    }
}

impl Painter for SimPainter {
    fn show(&mut self, draws: &[Draw], area: Option<Rf>) -> Result<()> {
        let layer = area.filter(|_| !draws.is_empty()).map(|a| self.d2.layer(draws, a)).transpose()?;
        *self.sim.marks.lock().unwrap() = layer;
        // the watcher passes it on at its own pace, like a screen capture
        self.sim.marked.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fn copy(f: &Frame) -> Frame {
    Frame { bgra: f.bgra.clone(), at: Instant::now(), ..*f }
}

impl Sim {
    pub fn load(path: &Path, start: Option<&str>, store: Arc<FrameStore>, log: Log) -> Result<Arc<Self>> {
        let text = std::fs::read_to_string(path).with_context(|| format!("无法读取 {}", path.display()))?;
        let f: SimFile = serde_json::from_str(&text).with_context(|| format!("{} 格式错误", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        let rule = |r: RuleFile| -> Result<Arc<Rule>> {
            let rect = |b: [f64; 4]| Rect { x0: b[0] as i32, y0: b[1] as i32, x1: b[2].ceil() as i32, y1: b[3].ceil() as i32 };
            let names = r.r#do.split('|').map(str::to_string).collect();
            let text = r.text.map(|t| Regex::new(&t)).transpose()?;
            Ok(Arc::new(Rule { names, area: r.r#box.map(rect), drop: r.drop.map(rect), text, to: r.to, delay: Duration::from_millis(r.delay_ms) }))
        };
        let mut shared: HashMap<String, Vec<Arc<Rule>>> = HashMap::new();
        for (k, v) in f.shared {
            shared.insert(k, v.into_iter().map(&rule).collect::<Result<_>>()?);
        }
        let mut states = HashMap::new();
        for (k, s) in f.states {
            let mut rules = s.on.into_iter().map(&rule).collect::<Result<Vec<_>>>()?;
            for a in s.also {
                rules.extend(shared.get(&a).with_context(|| format!("缺少共用规则 {a}"))?.iter().cloned());
            }
            let mut images = vec![Arc::new(Frame::load(&dir.join(&s.image)).with_context(|| s.image.clone())?)];
            if let Some(at) = f.second_at {
                let name = s.second.as_ref().or(f.second.as_ref()).context("第二块屏缺少图片")?;
                let im = Frame::load(&dir.join(name)).with_context(|| name.clone())?;
                images.push(Arc::new(Frame { x: at[0], y: at[1], display: 1, ..im }));
            }
            let admin_box = s.admin_box.map(|b| Rect { x0: b[0] as i32, y0: b[1] as i32, x1: b[2] as i32, y1: b[3] as i32 });
            states.insert(k, State { images, front: s.front, admin: s.admin, admin_box, then: s.then, rules });
        }
        for s in states.values() {
            for to in s.rules.iter().map(|r| &r.to).chain(s.then.as_ref().map(|t| &t.to)) {
                states.get(to).with_context(|| format!("规则指向不存在的画面 {to}"))?;
            }
        }
        let start = start.unwrap_or(&f.start).to_string();
        let first = &states.get(&start).with_context(|| format!("缺少画面 {start}"))?.images;
        let displays = first.iter().map(|i| Display { x: i.x, y: i.y, w: i.w, h: i.h, scale: 100, primary: i.display == 0 }).collect();
        store.push(copy(&first[0]));
        Ok(Arc::new(Self { states, current: Mutex::new(start), displays, view: Mutex::new(None), marks: Mutex::new(None), marked: AtomicBool::new(false), hand: Mutex::default(), store, log }))
    }

    pub fn displays(&self) -> Vec<Display> {
        self.displays.clone()
    }

    /// Like the capture thread: shows the display the view wants and moves the view along with the window in front.
    /// `shots`: every picture that stays for a moment is kept in this folder, for a person to look at.
    pub fn watch(self: &Arc<Self>, view: Arc<View>, shots: Option<PathBuf>) {
        *self.view.lock().unwrap() = Some(view.clone());
        let me = self.clone();
        std::thread::spawn(move || {
            let mut shown = 0;
            let (mut last, mut since, mut n) = (None::<Arc<Frame>>, Some(Instant::now()), 0);
            let (mut state, mut entered) = (String::new(), Instant::now());
            while Arc::strong_count(&me) > 1 {
                let now = me.state();
                if now != state || me.log.since_audio().is_none() {
                    (state, entered) = (now, Instant::now());
                } else if let Some(t) = me.states[&state].then.as_ref().filter(|t| entered.elapsed() >= Duration::from_millis(t.after_ms)) {
                    me.log.ev("sim", json!({"from": state, "action": "by itself", "to": t.to}));
                    me.enter(&t.to);
                }
                if let (Some(dir), Some(f)) = (&shots, me.store.latest()) {
                    if last.as_ref().is_none_or(|l| !Arc::ptr_eq(l, &f)) {
                        (last, since) = (Some(f), Some(Instant::now()));
                    } else if since.take_if(|t| t.elapsed() > Duration::from_millis(350)).is_some() {
                        let ms = me.log.since_audio().map_or(0, |t| t.as_millis());
                        let path = dir.join(format!("{n:02}-{ms:05}ms.png"));
                        n += 1;
                        std::thread::spawn(move || f.save(&path));
                    }
                }
                let front = me.states[&me.state()].front;
                view.follow(me.foreground(), Some(front));
                if view.want() != shown || me.marked.swap(false, Ordering::Relaxed) {
                    shown = view.want();
                    me.show();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
    }

    /// Show the display the view wants now, without waiting for the watcher.
    pub fn refresh(&self) {
        self.show();
    }

    fn show(&self) {
        let want = self.view.lock().unwrap().as_ref().map_or(0, |v| v.want());
        let images = &self.states[&self.state()].images;
        let mut f = copy(&images[want.min(images.len() - 1)]);
        if let Some(l) = &*self.marks.lock().unwrap() {
            l.onto(&mut f.bgra, f.w as i32, (f.x, f.y));
        }
        self.store.push(f);
    }

    pub fn state(&self) -> String {
        self.current.lock().unwrap().clone()
    }

    /// The pretend start menu, with or without search results.
    pub fn start_menu_open(&self) -> bool {
        let s = self.state();
        s == "start" || s.starts_with("s_")
    }

    pub fn admin(&self) -> bool {
        self.states[&self.state()].admin
    }

    pub fn admin_at(&self, x: i32, y: i32) -> bool {
        let s = &self.states[&self.state()];
        s.admin && s.admin_box.is_none_or(|b| b.contains(x, y))
    }

    fn enter(&self, to: &str) {
        *self.current.lock().unwrap() = to.into();
        if let Some(v) = self.view.lock().unwrap().clone() {
            v.follow(self.foreground(), Some(self.states[to].front));
        }
        self.show();
    }

    pub fn foreground(&self) -> u64 {
        self.state().bytes().fold(5381, |h: u64, b| h.wrapping_mul(33) ^ b as u64)
    }

    pub fn apply(self: &Arc<Self>, a: &Action) {
        // a button that is held, moved and let go does the same as dragging in one step
        let mut hand = self.hand.lock().unwrap();
        hand.0 = a.point().unwrap_or(hand.0);
        let dragged = match a {
            Action::Hold { keys } if keys.starts_with("mouse_") => {
                hand.1 = Some(hand.0);
                None
            }
            Action::Release => hand.1.take().map(|(x, y)| Action::Drag { x, y, to: hand.0 }),
            _ => None,
        };
        drop(hand);
        let a = dragged.as_ref().unwrap_or(a);
        let d = a.describe();
        let name = d.split('(').next().unwrap_or("").to_string();
        let text = match a {
            Action::Type { text } => text.trim().to_lowercase(),
            Action::Hotkey { keys } | Action::Hold { keys } => keys::normalize(keys),
            _ => String::new(),
        };
        let from = self.state();
        let hit = self.states[&from].rules.iter().find(|r| {
            r.names.contains(&name)
                && r.area.is_none_or(|b| a.point().is_some_and(|p| b.contains(p.0, p.1)))
                && r.drop.is_none_or(|b| matches!(a, Action::Drag { to, .. } if b.contains(to.0, to.1)))
                && r.text.as_ref().is_none_or(|t| t.is_match(&text))
        });
        self.log.ev("sim", json!({"from": from, "action": name, "to": hit.map(|r| &r.to)}));
        if let Some(r) = hit.cloned() {
            let me = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(r.delay);
                me.enter(&r.to);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotate::{Cmd, Ink, Look, Place, Shape, Stay, Which};
    use crate::overlay::Tip;
    use crate::track::{News, Target, Tracker};

    /// Wait for a picture that `ok` likes.
    fn wait_for(store: &FrameStore, what: &str, ok: impl Fn(&Frame) -> bool) -> Arc<Frame> {
        for _ in 0..200 {
            let f = store.latest().unwrap();
            if ok(&f) {
                return f;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("never on the picture: {what}");
    }

    #[test]
    fn marks_are_on_the_pictures_the_model_gets() {
        let dir = std::env::temp_dir().join(format!("sayhand-sim-{}", std::process::id()));
        let store = Arc::new(FrameStore::default());
        let sim = Sim::load(Path::new("testdata/sim/answer.json"), Some("prices_down"), store.clone(), Log::open(&dir, false).unwrap()).unwrap();
        sim.watch(Arc::new(View::new(sim.displays(), 0)), None);
        let (ours, painted) = (store.clone(), sim.clone());
        let on_areas = move |a: &[Rf]| {
            let r = |a: &Rf| Rect { x0: a[0].floor() as i32, y0: a[1].floor() as i32, x1: a[2].ceil() as i32, y1: a[3].ceil() as i32 };
            ours.set_ours(&a.iter().map(r).collect::<Vec<_>>())
        };
        let ink = Ink::start(move || Ok(Box::new(SimPainter::new(painted)?) as Box<dyn Painter>), on_areas, Tip::default()).unwrap();
        let place = Place { bounds: [0.0, 0.0, 1920.0, 1080.0], scale: 1.0 };
        let put = |id: &str, shape: Shape, text: &str, look: Look| {
            ink.run(Cmd::Put { id: id.into(), shape, text: text.into(), look, stay: Stay::Keep, answer: false, with: None, place })
        };
        let px = |f: &Frame, x: usize, y: usize| -> [u8; 3] { f.bgra[(y * f.w as usize + x) * 4..][..3].try_into().unwrap() };
        let bare = store.latest().unwrap();

        // white letters on red, on an empty part of the page, and a red circle around the cheapest price
        put("t", Shape::Text((1200.0, 640.0)), "最便宜", Look::named("white", "red", "auto"));
        put("c", Shape::Circle([648.0, 456.0, 716.0, 488.0]), "", Look::named("red", "auto", "auto"));
        let red = |p: [u8; 3]| p[2] > 200 && p[0] < 120 && p[1] < 120;
        let count = |f: &Frame, r: [usize; 4], ok: &dyn Fn([u8; 3]) -> bool| (r[1]..r[3]).flat_map(|y| (r[0]..r[2]).map(move |x| (x, y))).filter(|&(x, y)| ok(px(f, x, y))).count();
        // the last stroke, and then the watcher has to pass it on
        std::thread::sleep(ink.watch.seen().settled_at.unwrap() - Instant::now() + Duration::from_millis(150));
        let seen = wait_for(&store, "a red plate and a red circle", |f| count(f, [1200, 640, 1240, 660], &red) > 300 && count(f, [600, 430, 760, 510], &red) > 200);
        let a = ink.watch.seen().marks[0].area.map(|v| v as usize);
        assert!(count(&seen, [a[0], a[1], a[2], a[3]], &|p| p.iter().all(|&c| c > 230)) > 100, "the letters can be read");
        assert!(count(&bare, [600, 430, 760, 510], &red) == 0 && px(&seen, 30, 700) == px(&bare, 30, 700), "nothing else changed");
        assert_eq!(store.changed_samples(&bare, &seen, Instant::now(), None), 0, "and it does not count as a reaction of the screen");

        // the button that closes a text is for the user only
        ink.watch.mouse_at(a[0] as i32 + 10, a[1] as i32 + 10);
        let corner = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            (a[0] as i32..a[2] as i32 + 30).find(|&x| ink.watch.button_at(x, a[1] as i32).is_some())
        });
        assert!(corner.is_some());
        std::thread::sleep(Duration::from_millis(100));
        assert!(store.latest().unwrap().bgra == seen.bgra, "no picture shows it");

        // the page scrolls below them
        sim.apply(&Action::Scroll { x: 960, y: 500, down: false, notches: 3 });
        let other = &sim.states["prices"].images[0];
        let on_other = wait_for(&store, "the other page", |f| px(f, 1300, 200) == px(other, 1300, 200) && f.bgra != seen.bgra);
        assert!(count(&on_other, [1200, 640, 1240, 660], &red) > 300, "marks stay where they are");

        ink.run(Cmd::Erase { which: Which::All });
        wait_for(&store, "the page without marks", |f| f.bgra == other.bgra);

        // the first model on the lower part of the list is the last one on the upper part, so its circle scrolls along
        sim.apply(&Action::Scroll { x: 960, y: 500, down: true, notches: 3 });
        let basis = wait_for(&store, "the lower part", |f| f.bgra == bare.bgra);
        let (tell, news) = std::sync::mpsc::channel();
        let tracker = Tracker::start(store.clone(), ink.watch.clone(), move |n| tell.send(n).is_ok());
        put("c", Shape::Circle([130.0, 205.0, 200.0, 235.0]), "", Look::named("red", "auto", "auto"));
        let m = ink.watch.seen().marks.remove(0);
        tracker.put(Target { id: m.id, stamp: 1, group: 1, aim: m.aim, with: None, area: m.area, scale: 1.0, frame: basis });
        assert!(news.recv_timeout(Duration::from_millis(1500)).is_err(), "a mark drawn around it does not hide it");
        sim.apply(&Action::Scroll { x: 960, y: 500, down: false, notches: 3 });
        let Ok(News::Moved { marks, by, .. }) = news.recv_timeout(Duration::from_secs(5)) else { panic!("not found again") };
        assert!(marks == [("c".to_string(), 1)] && by.0 == 0.0 && by.1 > 100.0, "{by:?}");
        ink.run(Cmd::Follow { ids: vec!["c".into()], by });
        let (y0, y1) = ((205.0 + by.1) as usize - 30, (235.0 + by.1) as usize + 30);
        wait_for(&store, "the circle around the same words", |f| count(f, [90, y0, 240, y1], &red) > 200 && count(f, [90, 175, 240, 265], &red) == 0);
        assert!(news.recv_timeout(Duration::from_millis(1000)).is_err(), "and there it stays");
    }

    #[test]
    fn some_things_happen_by_themselves() {
        let dir = std::env::temp_dir().join(format!("sayhand-sim-w-{}", std::process::id()));
        let (store, log) = (Arc::new(FrameStore::default()), Log::open(&dir, false).unwrap());
        let sim = Sim::load(Path::new("testdata/sim/watch.json"), Some("installed"), store.clone(), log.clone()).unwrap();
        sim.watch(Arc::new(View::new(sim.displays(), 0)), None);
        log.audio_started();
        sim.apply(&Action::Click { x: 1240, y: 718 });
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(sim.state(), "app_start");
        std::thread::sleep(Duration::from_millis(2300));
        assert_eq!(sim.state(), "app_error", "after a while, without a click");
        sim.apply(&Action::Click { x: 1020, y: 620 });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(sim.state(), "app_ok");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
