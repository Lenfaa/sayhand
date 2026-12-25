//! Sharp pictures of what was on the screen before, kept in memory only: nothing is written to disk, and one leaves the PC only when
//! the model asks to see it again.
use crate::frame::{FULL, Frame, FrameStore};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A picture that stands still for this long is worth keeping.
const STILL: Duration = Duration::from_millis(700);
const EVERY: Duration = Duration::from_millis(200);
const MOST: usize = 40;
const OLDEST: Duration = Duration::from_secs(1800);
/// So many are offered to the model.
const LISTED: usize = 12;
const QUALITY: u8 = 85;
/// Two pictures are the same page, perhaps with a few more words on it, if no more than this share of their cells differ.
const SAME: f32 = 0.03;
const CELLS: (usize, usize) = (96, 54);

type Thumb = Vec<u8>;

pub struct Page {
    pub id: i32,
    title: String,
    display: usize,
    first: Instant,
    last: Instant,
    thumb: Thumb,
    pub jpeg: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Kept {
    pages: VecDeque<Page>,
    count: i32,
}

#[derive(Default)]
pub struct Pages(Mutex<Kept>);

/// The brightness of every cell, from a part of its pixels.
fn thumb(f: &Frame) -> Thumb {
    let (w, h, px) = (f.w as usize, f.h as usize, f.bgra.as_chunks::<4>().0);
    let mut out = Vec::with_capacity(CELLS.0 * CELLS.1);
    for cy in 0..CELLS.1 {
        for cx in 0..CELLS.0 {
            let (x0, x1, y0, y1) = (cx * w / CELLS.0, (cx + 1) * w / CELLS.0, cy * h / CELLS.1, (cy + 1) * h / CELLS.1);
            let (mut sum, mut n) = (0u32, 0u32);
            for y in (y0..y1).step_by(2) {
                for p in px[y * w + x0..y * w + x1].iter().step_by(2) {
                    sum += (p[0] as u32 + 2 * p[1] as u32 + p[2] as u32) / 4;
                    n += 1;
                }
            }
            out.push((sum / n.max(1)) as u8);
        }
    }
    out
}

fn differ(a: &Thumb, b: &Thumb) -> f32 {
    a.iter().zip(b).filter(|(a, b)| a.abs_diff(**b) > 6).count() as f32 / a.len().max(1) as f32
}

impl Pages {
    /// Keeps an eye on the screen for as long as somebody holds the result. `title`: the name of the window in front.
    pub fn start(store: Arc<FrameStore>, title: impl Fn() -> String + Send + 'static) -> Arc<Self> {
        let pages = Arc::new(Self::default());
        let weak = Arc::downgrade(&pages);
        std::thread::spawn(move || {
            let mut seen: Option<(Arc<Frame>, Instant, String, Option<i32>)> = None;
            loop {
                std::thread::sleep(EVERY);
                let Some(me) = weak.upgrade() else { break };
                let Some(f) = store.latest() else { continue };
                let now = Instant::now();
                match &mut seen {
                    Some((old, since, title, id)) if f.same_place(old) && !store.differs(old, &f, now) => match id {
                        Some(id) => me.still_there(*id, now),
                        None if now - *since >= STILL => *id = me.keep(&f, title, *since),
                        None => {}
                    },
                    _ => seen = Some((f, now, title(), None)),
                }
            }
        });
        pages
    }

    fn still_there(&self, id: i32, now: Instant) {
        if let Some(p) = self.0.lock().unwrap().pages.iter_mut().find(|p| p.id == id) {
            p.last = now;
        }
    }

    /// The newest picture of a page takes the place of the one before.
    pub fn keep(&self, f: &Frame, title: &str, since: Instant) -> Option<i32> {
        let (thumb, jpeg) = (thumb(f), Arc::new(f.jpeg(QUALITY, FULL).ok()?.0));
        let now = Instant::now();
        let mut k = self.0.lock().unwrap();
        k.pages.retain(|p| now - p.last < OLDEST);
        let known = k.pages.iter().position(|p| p.display == f.display && differ(&p.thumb, &thumb) <= SAME);
        let page = match known.and_then(|i| k.pages.remove(i)) {
            Some(p) => Page { title: title.into(), last: now, thumb, jpeg, ..p },
            None => {
                k.count += 1;
                Page { id: k.count, title: title.into(), display: f.display, first: since, last: now, thumb, jpeg }
            }
        };
        let id = page.id;
        k.pages.push_back(page);
        if k.pages.len() > MOST {
            k.pages.pop_front();
        }
        Some(id)
    }

    /// The number of the newest one.
    pub fn newest(&self) -> i32 {
        self.0.lock().unwrap().count
    }

    /// What can be looked at again, for the model, apart from what is on the screen now. `after`: only those with a higher number.
    pub fn list(&self, now: &Frame, after: i32) -> String {
        let t = thumb(now);
        let k = self.0.lock().unwrap();
        let old: Vec<_> = k.pages.iter().filter(|p| p.id > after && p.last.elapsed() < OLDEST && (p.display != now.display || differ(&p.thumb, &t) > SAME)).collect();
        if old.is_empty() {
            return String::new();
        }
        let mut s = String::from("\nEarlier screens, newest last; look_back shows them again:");
        for p in &old[old.len().saturating_sub(LISTED)..] {
            let title: String = p.title.chars().take(60).collect();
            s += &format!("\n- {}: {title:?}, {} s ago, there for {} s", p.id, p.last.elapsed().as_secs(), (p.last - p.first).as_secs());
        }
        s
    }

    pub fn get(&self, id: i32) -> Option<Arc<Vec<u8>>> {
        self.0.lock().unwrap().pages.iter().find(|p| p.id == id).map(|p| p.jpeg.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(name: &str) -> Frame {
        Frame::load(std::path::Path::new(&format!("testdata/sim/{name}.png"))).unwrap()
    }

    #[test]
    fn pages_are_told_apart_and_small_changes_are_not_new_ones() {
        let t: Vec<_> = ["prices", "prices_down", "calendar", "chat", "desktop", "notepad", "browser", "calc"].iter().map(|n| (*n, thumb(&picture(n)))).collect();
        for (i, a) in t.iter().enumerate() {
            for b in &t[i + 1..] {
                let d = differ(&a.1, &b.1);
                println!("{} / {}: {d:.3}", a.0, b.0);
                assert!(d > SAME, "{} and {} are different pages", a.0, b.0);
            }
        }
        for (a, b) in [("notepad", "notepad_text"), ("w_inst1", "w_inst2"), ("chat", "chat_sent")] {
            println!("{a} / {b}: {:.3}", differ(&thumb(&picture(a)), &thumb(&picture(b))));
        }
        assert!(differ(&thumb(&picture("notepad")), &thumb(&picture("notepad_text"))) <= SAME, "a few words more");
    }

    #[test]
    fn going_through_pages_leaves_a_picture_of_each() {
        let store = Arc::new(FrameStore::default());
        let title = Arc::new(Mutex::new(String::new()));
        let t2 = title.clone();
        let pages = Pages::start(store.clone(), move || t2.lock().unwrap().clone());
        // the menu is gone before it can be read
        for (name, ms) in [("prices", 1300), ("start", 300), ("calendar", 1300), ("prices", 1300)] {
            *title.lock().unwrap() = name.into();
            store.push(picture(name));
            std::thread::sleep(Duration::from_millis(ms));
        }
        let s = pages.list(&store.latest().unwrap(), 0);
        assert!(s.contains("\"calendar\"") && !s.contains("\"start\"") && !s.contains("\"prices\""), "what is on the screen is not listed: {s}");
        assert_eq!((pages.list(&picture("desktop"), pages.newest()).as_str(), pages.newest()), ("", 2));
        let s = pages.list(&picture("desktop"), 0);
        assert!(s.find("calendar").unwrap() < s.find("prices").unwrap() && s.matches("prices").count() == 1, "the newest comes last: {s}");
        let (w, h) = image::load_from_memory(&pages.get(1).unwrap()).map(|i| (i.width(), i.height())).unwrap();
        assert_eq!((w, h), (1920, 1080));
        assert!(pages.get(99).is_none());
    }
}
