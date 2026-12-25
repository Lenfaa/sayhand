//! Keeps marks on what they point at when that moves: a window that is dragged, a page that scrolls. Only pictures are compared,
//! and nothing leaves the machine. Each mark remembers the small piece of the picture it points at. When that is no longer in its place
//! the whole screen is searched for it, and the mark goes along only if it was found in exactly one place and stays there.
//! Everything else is reported, so that the model can have another look.
use crate::frame::{Frame, FrameStore, Mask};
use crate::annotate::{P, Rf, Watch};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// How often to look.
const EVERY: Duration = Duration::from_millis(50);
/// Pause between searches while the screen keeps moving.
const SEARCHES: Duration = Duration::from_millis(100);
/// A new place counts once it has been the same for this long: something that is being dragged or scrolled is on its way.
const RESTS: Duration = Duration::from_millis(100);
/// Not found for this long, with a quiet screen or a longer wait: gone.
const GONE: Duration = Duration::from_millis(500);
const GONE_ANYWAY: Duration = Duration::from_secs(2);
/// Room around what a mark points at (pixels at 100 %), tried in this order until the piece is the only one of its kind.
const ROOMS: [f32; 3] = [6.0, 28.0, 72.0];
/// Brightness steps weaker than this are no edge.
const EDGE: i32 = 24;
/// Fewer edges than this say nothing, and with less than plenty a larger piece is better.
const FEWEST: usize = 24;
const PLENTY: usize = 40;
/// Share of the edges that has to be there: still in its place, found somewhere else, and similar enough to look closer.
const STAYS: f32 = 0.8;
const FOUND: f32 = 0.85;
const SIMILAR: f32 = 0.7;
/// Two places that differ by less than this cannot be told apart.
const CLEAR: f32 = 0.08;
/// A label belongs to the closest mark that points at something, up to this far away.
const REACH: f32 = 240.0;

type At = (i32, i32);

struct Edge {
    x: u16,
    y: u16,
    /// Brightness steps to the right and down.
    g: (i16, i16),
}

/// A piece of a picture, remembered by its edges and its colors.
struct Patch {
    /// Its top left corner on the picture it was taken from.
    at: At,
    w: usize,
    h: usize,
    /// The two strongest first, the others in no order.
    edges: Vec<Edge>,
    bgra: Vec<u8>,
    /// What could be seen of it, the rest was under our own marks.
    bare: Vec<bool>,
    /// How much the most similar other place on its own picture was like it. What is found has to be clearly more like it than that.
    rival: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Search {
    One(At),
    Several,
    Nothing,
}

fn luma(p: &[u8]) -> i32 {
    (p[0] as i32 * 29 + p[1] as i32 * 150 + p[2] as i32 * 77) >> 8
}

fn plane(f: &Frame) -> Vec<u8> {
    f.bgra.as_chunks::<4>().0.iter().map(|p| luma(p) as u8).collect()
}

fn hidden(m: Option<&Mask>, x: usize, y: usize) -> bool {
    m.is_some_and(|m| m.hides(x, y) || m.hides(x + 1, y + 1))
}

impl Patch {
    /// The piece of `f` around `aim` (desktop coordinates), as large as it has to be to be found again. None: there is nothing to go by.
    fn take(f: &Frame, mask: Option<&Mask>, aim: Rf, scale: f32) -> Option<Self> {
        let l = plane(f);
        let mut best = None;
        for room in ROOMS.map(|r| r * scale) {
            let Some(mut p) = Self::cut(f, &l, mask, aim, room) else { continue };
            p.rival = p.hits(f, &l, mask).map_or(1.0, |h| second(&h, p.at));
            let good = p.unique() && p.edges.len() >= PLENTY;
            if p.unique() || !best.as_ref().is_some_and(Patch::unique) {
                best = Some(p);
            }
            if good {
                break;
            }
        }
        best
    }

    fn cut(f: &Frame, l: &[u8], mask: Option<&Mask>, aim: Rf, room: f32) -> Option<Self> {
        let (fw, fh) = (f.w as i32, f.h as i32);
        let clip = |v: f32, o: i32, max: i32| (v as i32 - o).clamp(0, max - 1) as usize;
        let (x0, x1) = (clip(aim[0] - room, f.x, fw), clip(aim[2] + room, f.x, fw));
        let (y0, y1) = (clip(aim[1] - room, f.y, fh), clip(aim[3] + room, f.y, fh));
        let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        if w < 8 || h < 8 {
            return None;
        }
        let fw = fw as usize;
        // corners and letters tell more than straight lines, which look the same all along; both are spread over the piece
        const N: usize = 10;
        let mut cells = vec![[(0, 0, 0); 2]; 2 * N * N];
        for y in 0..h {
            for x in 0..w {
                let i = (y0 + y) * fw + x0 + x;
                let (gx, gy) = (l[i + 1] as i32 - l[i] as i32, l[i + fw] as i32 - l[i] as i32);
                let (a, b) = (gx.abs().max(gy.abs()), gx.abs().min(gy.abs()));
                if a < EDGE || hidden(mask, x0 + x, y0 + y) {
                    continue;
                }
                let c = &mut cells[(b < EDGE / 2) as usize * N * N + y * N / h * N + x * N / w];
                if a + b > c[0].0 {
                    (c[1], c[0]) = (c[0], (a + b, x, y));
                } else if a + b > c[1].0 {
                    c[1] = (a + b, x, y);
                }
            }
        }
        let pick = |c: &[[(i32, usize, usize); 2]]| c.iter().flatten().filter(|e| e.0 > 0).copied().collect::<Vec<_>>();
        let (mut e, lines) = (pick(&cells[..N * N]), pick(&cells[N * N..]));
        // lines only fill up what letters leave open
        let most = (e.len() / 2).max(60);
        let step = lines.len().div_ceil(most).max(1);
        e.extend(lines.iter().step_by(step));
        if e.len() < FEWEST {
            return None;
        }
        // the strongest first, because they rule out most places; then in leaps, so that every part has its say early
        let k = (0..e.len()).max_by_key(|&k| e[k].0)?;
        e.swap(0, k);
        let far = |a: &(i32, usize, usize)| (a.1.abs_diff(e[0].1) > 4 || a.2.abs_diff(e[0].2) > 4) as i32 * a.0;
        let k = (1..e.len()).max_by_key(|&k| far(&e[k]))?;
        e.swap(1, k);
        let n = e.len() - 2;
        let leap = [37, 41, 43].into_iter().find(|s| !n.is_multiple_of(*s)).unwrap_or(1);
        let order = [0, 1].into_iter().chain((0..n).map(|i| 2 + i * leap % n));
        let edge = |&(_, x, y): &(i32, usize, usize)| {
            let i = (y0 + y) * fw + x0 + x;
            Edge { x: x as u16, y: y as u16, g: (l[i + 1] as i16 - l[i] as i16, l[i + fw] as i16 - l[i] as i16) }
        };
        let edges = order.map(|i| edge(&e[i])).collect();
        let rows = |y: usize| &f.bgra[((y0 + y) * fw + x0) * 4..][..w * 4];
        Some(Self {
            at: (x0 as i32, y0 as i32),
            w,
            h,
            edges,
            bgra: (0..h).flat_map(rows).copied().collect(),
            bare: (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| !hidden(mask, x0 + x, y0 + y)).collect(),
            rival: 0.0,
        })
    }

    /// There was nothing on its own picture that could be taken for it.
    fn unique(&self) -> bool {
        self.rival <= 1.0 - 1.5 * CLEAR
    }

    fn enough(&self, least: f32) -> f32 {
        least.max((1.0 + self.rival) / 2.0)
    }

    fn fits(&self, f: &Frame, at: At) -> bool {
        at.0 >= 0 && at.1 >= 0 && at.0 as usize + self.w < f.w as usize && at.1 as usize + self.h < f.h as usize
    }

    /// Whether it is at `at` on this picture. Colors may differ a little, as they do under the mouse. Where our own marks are, a missing edge
    /// says nothing; None: they hide too much to tell.
    fn holds(&self, f: &Frame, mask: Option<&Mask>, at: At) -> Option<bool> {
        if !self.fits(f, at) {
            return Some(false);
        }
        let l = |x: usize, y: usize| luma(&f.bgra[(y * f.w as usize + x) * 4..][..4]);
        let (mut hits, mut missed) = (0, 0);
        for e in &self.edges {
            let (x, y) = (at.0 as usize + e.x as usize, at.1 as usize + e.y as usize);
            let o = l(x, y);
            if e.like(l(x + 1, y) - o, l(x, y + 1) - o) {
                hits += 1;
            } else if !hidden(mask, x, y) {
                missed += 1;
            }
        }
        let (n, seen) = (self.edges.len(), hits + missed);
        let same = hits as f32 >= self.enough(STAYS) * seen as f32;
        (seen * if same { 2 } else { 4 } >= n).then_some(same)
    }

    /// Share of the pixels that have the same color as remembered, of those that can be seen.
    fn same_colors(&self, f: &Frame, mask: Option<&Mask>, at: At) -> f32 {
        let (mut n, mut same) = (0, 0);
        for y in 0..self.h {
            let row = &f.bgra[((at.1 as usize + y) * f.w as usize + at.0 as usize) * 4..][..self.w * 4];
            let old = &self.bgra[y * self.w * 4..][..self.w * 4];
            for (x, (p, q)) in row.as_chunks::<4>().0.iter().zip(old.as_chunks::<4>().0).enumerate() {
                if self.bare[y * self.w + x] && !hidden(mask, at.0 as usize + x, at.1 as usize + y) {
                    n += 1;
                    same += (0..3).all(|c| p[c].abs_diff(q[c]) <= 24) as usize;
                }
            }
        }
        same as f32 / n.max(1) as f32
    }

    /// Look for it everywhere on this picture, whose brightness is `l`.
    fn search(&self, f: &Frame, l: &[u8], mask: Option<&Mask>) -> Search {
        let Some(hits) = self.hits(f, l, mask) else { return Search::Several };
        let Some(&(score, best)) = hits.iter().max_by(|a, b| a.0.total_cmp(&b.0)) else { return Search::Nothing };
        if score < self.enough(FOUND) || self.same_colors(f, mask, best) < FOUND {
            Search::Nothing
        } else if second(&hits, best) > score - CLEAR {
            Search::Several
        } else {
            Search::One(best)
        }
    }

    /// All places on this picture that look like it, and how much. None: far too many.
    fn hits(&self, f: &Frame, l: &[u8], mask: Option<&Mask>) -> Option<Vec<(f32, At)>> {
        let (fw, fh) = (f.w as usize, f.h as usize);
        if self.w + 1 >= fw || self.h + 1 >= fh {
            return Some(vec![]);
        }
        let at: Vec<(usize, &Edge)> = self.edges.iter().map(|e| (e.y as usize * fw + e.x as usize, e)).collect();
        let like = |i: usize, e: &Edge| {
            let o = l[i] as i32;
            e.like(l[i + 1] as i32 - o, l[i + fw] as i32 - o)
        };
        let (n, least) = (self.edges.len(), (self.edges.len() as f32 * (1.0 - SIMILAR)) as usize);
        let mut hits: Vec<(f32, At)> = vec![];
        for y in 0..fh - self.h - 1 {
            for x in 0..fw - self.w - 1 {
                let i = y * fw + x;
                if !like(i + at[0].0, at[0].1) && !like(i + at[1].0, at[1].1) {
                    continue;
                }
                let (mut missed, mut unseen) = (0, 0);
                for (k, (o, e)) in at.iter().enumerate() {
                    if !like(i + o, e) {
                        if hidden(mask, x + e.x as usize, y + e.y as usize) {
                            unseen += 1;
                        } else {
                            missed += 1;
                        }
                        // most places are ruled out by the first few edges
                        if missed > least || missed > 5 + k / 2 {
                            missed = n;
                            break;
                        }
                    }
                }
                if missed == n || unseen * 2 > n {
                    continue;
                }
                let score = 1.0 - missed as f32 / (n - unseen) as f32;
                if score >= SIMILAR && self.same_colors(f, mask, (x as i32, y as i32)) >= SIMILAR {
                    hits.push((score, (x as i32, y as i32)));
                    if hits.len() > 500 {
                        return None;
                    }
                }
            }
        }
        Some(hits)
    }
}

/// How much the best place that is not `best` is like the piece.
fn second(hits: &[(f32, At)], best: At) -> f32 {
    hits.iter().filter(|(_, p)| (p.0 - best.0).abs() > 3 || (p.1 - best.1).abs() > 3).map(|h| h.0).fold(0.0, f32::max)
}

impl Edge {
    fn like(&self, gx: i32, gy: i32) -> bool {
        let (a, b) = (self.g.0 as i32, self.g.1 as i32);
        let room = (a.abs().max(b.abs()) * 2 / 5).max(10);
        (gx - a).abs() <= room && (gy - b).abs() <= room
    }
}

/// A mark that was just put somewhere, on the picture the model saw when it said so.
pub struct Target {
    pub id: String,
    /// Tells this from an earlier place of the same mark.
    pub stamp: u64,
    /// Marks of the same answer belong together.
    pub group: u64,
    /// What it points at, in desktop coordinates; None for labels, which go with the mark they explain.
    pub aim: Option<Rf>,
    pub with: Option<String>,
    /// All it touches.
    pub area: Rf,
    pub scale: f32,
    pub frame: Arc<Frame>,
}

/// Marks by id and stamp.
pub type Ids = Vec<(String, u64)>;

pub enum News {
    /// What these marks point at has moved by so much, as `frame` shows.
    Moved { marks: Ids, by: P, frame: Arc<Frame> },
    /// What these marks point at cannot be found any more, or not for sure.
    Lost { marks: Ids, since: Instant },
    /// It is back in its place.
    Back { marks: Ids },
}

struct Lost {
    since: Instant,
    told: bool,
    /// The last picture that was searched, when that was, and with what result.
    searched: Option<(Arc<Frame>, Instant)>,
    /// Found here, first at this time.
    spot: Option<(At, Instant)>,
}

struct Anchor {
    id: String,
    stamp: u64,
    group: u64,
    with: Option<String>,
    area: Rf,
    scale: f32,
    /// The display it was put on: place and size of its picture.
    screen: (u32, u32, i32, i32, usize),
    patch: Option<Patch>,
    /// How far it has gone since.
    by: At,
    lost: Option<Lost>,
    /// Since when our own marks have been hiding too much of it.
    unsure: Option<Instant>,
}

fn screen(f: &Frame) -> (u32, u32, i32, i32, usize) {
    (f.w, f.h, f.x, f.y, f.display)
}

/// How far apart two areas are.
fn gap(a: &Rf, b: &Rf) -> f32 {
    let d = |a0: f32, a1: f32, b0: f32, b1: f32| (b0 - a1).max(a0 - b1).max(0.0);
    d(a[0], a[2], b[0], b[2]).hypot(d(a[1], a[3], b[1], b[3]))
}

#[derive(Default)]
struct Anchors {
    all: Vec<Anchor>,
    last: Option<Arc<Frame>>,
}

impl Anchors {
    fn put(&mut self, t: Target, store: &FrameStore) {
        self.all.retain(|a| a.id != t.id);
        let patch = t.aim.and_then(|aim| Patch::take(&t.frame, store.ours_on(&t.frame, t.frame.at).as_ref(), aim, t.scale));
        self.last = None;
        self.all.push(Anchor { id: t.id, stamp: t.stamp, group: t.group, with: t.with, area: t.area, scale: t.scale, screen: screen(&t.frame), patch, by: (0, 0), lost: None, unsure: None });
    }

    /// Compare with the newest picture. `mouse`: where the user's mouse is. `calm`: nothing has been moving lately.
    fn step(&mut self, f: &Arc<Frame>, store: &FrameStore, mouse: P, calm: bool, now: Instant) -> Vec<News> {
        let mut news = vec![];
        if self.last.as_ref().is_some_and(|l| Arc::ptr_eq(l, f)) && !self.all.iter().any(|a| a.lost.as_ref().is_some_and(|l| !l.told || l.spot.is_some())) {
            return news;
        }
        self.last = Some(f.clone());
        let mask = store.ours_on(f, now);
        let (mask, mut l) = (mask.as_ref(), None);
        let mut back = vec![];
        for a in &mut self.all {
            let Some(p) = &a.patch else { continue };
            if a.screen != screen(f) {
                a.lost = None; // another display is in view, or this one looks different now
                continue;
            }
            let here = (p.at.0 + a.by.0, p.at.1 + a.by.1);
            let holds = p.holds(f, mask, here);
            if holds.is_none() && a.lost.is_none() && now < *a.unsure.get_or_insert(now) + GONE {
                self.last = None; // look again when our marks are out of the way, but do not wait for that for long
                continue;
            }
            if holds.is_some() {
                a.unsure = None;
            }
            if holds == Some(true) {
                if a.lost.take().is_some_and(|l| l.told) {
                    back.push((a.id.clone(), a.stamp));
                }
                continue;
            }
            let lost = a.lost.get_or_insert(Lost { since: now, told: false, searched: None, spot: None });
            if lost.spot.is_some_and(|(s, _)| p.holds(f, mask, s) != Some(true)) {
                lost.spot = None;
            }
            // the same picture is searched again as long as our own marks may have been in the way
            let done = lost.searched.as_ref().is_some_and(|(o, t)| lost.told && Arc::ptr_eq(o, f) || now < *t + SEARCHES);
            if lost.spot.is_none() && !done && p.unique() {
                let r = p.search(f, l.get_or_insert_with(|| plane(f)), mask);
                lost.searched = Some((f.clone(), now));
                lost.spot = if let Search::One(s) = r { Some((s, now)) } else { None };
            }
        }
        news.extend((!back.is_empty()).then_some(News::Back { marks: back }));
        news.extend(self.moved(f, mask, now));

        let gone = |a: &Anchor| {
            let (Some(l), Some(p)) = (&a.lost, &a.patch) else { return false };
            let r = [p.at.0 + a.by.0 + f.x, p.at.1 + a.by.1 + f.y].map(|v| v as f32);
            // a tooltip or a color that comes with the mouse goes with it as well
            let touched = mouse.0 >= r[0] && mouse.1 >= r[1] && mouse.0 <= r[0] + p.w as f32 && mouse.1 <= r[1] + p.h as f32;
            !l.told && l.spot.is_none() && !touched && now >= l.since + if calm { GONE } else { GONE_ANYWAY }
        };
        let lost: Vec<usize> = (0..self.all.len()).filter(|&i| gone(&self.all[i])).collect();
        if let Some(since) = lost.iter().filter_map(|&i| self.all[i].lost.as_ref()).map(|l| l.since).max() {
            lost.iter().for_each(|&i| self.all[i].lost.as_mut().expect("just looked").told = true);
            news.push(News::Lost { marks: lost.iter().map(|&i| (self.all[i].id.clone(), self.all[i].stamp)).collect(), since });
        }
        news
    }

    /// The marks whose targets have come to rest in a new place, and what goes with them.
    fn moved(&mut self, f: &Arc<Frame>, mask: Option<&Mask>, now: Instant) -> Vec<News> {
        let mut by: Vec<Option<At>> = self
            .all
            .iter()
            .map(|a| {
                let (s, since) = a.lost.as_ref()?.spot?;
                let p = a.patch.as_ref()?;
                (now >= since + RESTS).then(|| (s.0 - p.at.0 - a.by.0, s.1 - p.at.1 - a.by.1))
            })
            .collect();
        if by.iter().all(Option::is_none) {
            return vec![];
        }
        for i in 0..self.all.len() {
            let a = &self.all[i];
            if by[i].is_some() {
                continue;
            }
            match &a.patch {
                // one of several of its kind: where the others of the same answer went, there it is too
                Some(p) if a.lost.is_some() => {
                    let to = |d: At| (p.at.0 + a.by.0 + d.0, p.at.1 + a.by.1 + d.1);
                    by[i] = (0..self.all.len()).filter(|&k| self.all[k].group == a.group && self.all[k].patch.is_some()).filter_map(|k| by[k]).find(|&d| p.holds(f, mask, to(d)) == Some(true));
                }
                Some(_) => {}
                None => by[i] = self.leader(i).and_then(|k| by[k]),
            }
        }
        let mut news: Vec<(At, Ids)> = vec![];
        for (a, d) in self.all.iter_mut().zip(by) {
            let Some(d) = d else { continue };
            a.by = (a.by.0 + d.0, a.by.1 + d.1);
            a.area = [a.area[0] + d.0 as f32, a.area[1] + d.1 as f32, a.area[2] + d.0 as f32, a.area[3] + d.1 as f32];
            (a.lost, a.unsure) = (None, None);
            if d == (0, 0) {
                continue; // it was there all the time, behind our marks
            }
            let id = (a.id.clone(), a.stamp);
            match news.iter_mut().find(|n| n.0 == d) {
                Some(n) => n.1.push(id),
                None => news.push((d, vec![id])),
            }
        }
        news.into_iter().map(|(d, marks)| News::Moved { marks, by: (d.0 as f32, d.1 as f32), frame: f.clone() }).collect()
    }

    /// The mark that something without a target of its own goes with.
    fn leader(&self, i: usize) -> Option<usize> {
        let a = &self.all[i];
        let leads = |k: &usize| self.all[*k].patch.is_some() && self.all[*k].screen == a.screen;
        let with = (0..self.all.len()).filter(leads).find(|&k| a.with.as_ref() == Some(&self.all[k].id));
        let near = |group: bool| {
            let far = |k: &usize| gap(&a.area, &self.all[*k].area);
            let fits = |k: &usize| if group { self.all[*k].group == a.group } else { far(k) <= REACH * a.scale };
            (0..self.all.len()).filter(leads).filter(fits).min_by(|p, q| far(p).total_cmp(&far(q)))
        };
        with.or_else(|| near(true)).or_else(|| near(false))
    }
}

/// The thread that watches over the marks.
pub struct Tracker(Sender<Target>);

impl Tracker {
    /// `tell` hears what has happened and says whether anybody still listens.
    pub fn start(store: Arc<FrameStore>, watch: Watch, tell: impl Fn(News) -> bool + Send + 'static) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || run(rx, store, watch, tell));
        Self(tx)
    }

    pub fn put(&self, t: Target) {
        let _ = self.0.send(t);
    }
}

fn run(rx: Receiver<Target>, store: Arc<FrameStore>, watch: Watch, tell: impl Fn(News) -> bool) {
    let mut anchors = Anchors::default();
    loop {
        // with nothing to watch over there is nothing to do
        let next = if anchors.all.is_empty() { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { rx.recv_timeout(EVERY) };
        match next {
            Ok(t) => {
                anchors.put(t, &store);
                while let Ok(t) = rx.try_recv() {
                    anchors.put(t, &store);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let marks = watch.seen().marks;
        anchors.all.retain(|a| marks.iter().any(|m| m.id == a.id));
        let Some(f) = store.latest().filter(|_| !anchors.all.is_empty()) else { continue };
        let calm = store.moving(Duration::from_millis(300)).is_none();
        if !anchors.step(&f, &store, watch.mouse().0, calm, Instant::now()).into_iter().all(&tell) {
            return;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::Path;

    const MS: fn(u64) -> Duration = Duration::from_millis;
    const FAR: P = (-9999.0, -9999.0);

    pub fn load(name: &str) -> Frame {
        Frame::load(Path::new(&format!("testdata/sim/{name}.png"))).unwrap()
    }

    /// A desktop with the browser page `name` as a window whose top left corner is at `at`.
    pub fn window(name: &str, at: At) -> Frame {
        let (mut f, w) = (load("desktop"), load(name));
        lay(&mut f, &w, [0, 0, 1300, 700], at);
        f
    }

    fn lay(f: &mut Frame, from: &Frame, r: [usize; 4], at: At) {
        for y in r[1]..r[3] {
            for x in r[0]..r[2] {
                let (tx, ty) = (at.0 + (x - r[0]) as i32, at.1 + (y - r[1]) as i32);
                if tx >= 0 && ty >= 0 && tx < f.w as i32 && ty < f.h as i32 {
                    let (s, d) = ((y * from.w as usize + x) * 4, (ty as usize * f.w as usize + tx as usize) * 4);
                    f.bgra[d..d + 4].copy_from_slice(&from.bgra[s..s + 4]);
                }
            }
        }
    }

    struct Rig {
        store: FrameStore,
        a: Anchors,
        now: Instant,
    }

    impl Rig {
        /// Marks as id, target and what they explain, put on `f` in one answer.
        fn new(f: Frame, marks: &[(&str, Option<Rf>, Rf)]) -> Self {
            let mut r = Rig { store: FrameStore::default(), a: Anchors::default(), now: Instant::now() };
            let f = Arc::new(f);
            for (i, (id, aim, area)) in marks.iter().enumerate() {
                r.a.put(Target { id: (*id).into(), stamp: i as u64, group: 1, aim: *aim, with: None, area: *area, scale: 1.0, frame: f.clone() }, &r.store);
            }
            r
        }

        /// Show `f` for `ms`, one look every 50 ms.
        fn show(&mut self, f: Frame, ms: u64) -> Vec<String> {
            self.show_with(f, ms, FAR)
        }

        fn show_with(&mut self, mut f: Frame, ms: u64, mouse: P) -> Vec<String> {
            f.at = Instant::now();
            let f = Arc::new(f);
            let mut out = vec![];
            for _ in 0..ms / 50 {
                self.now += MS(50);
                for n in self.a.step(&f, &self.store, mouse, true, self.now) {
                    let ids = |m: &Ids| m.iter().map(|m| m.0.as_str()).collect::<Vec<_>>().join("+");
                    out.push(match &n {
                        News::Moved { marks, by, .. } => format!("{} by {},{}", ids(marks), by.0, by.1),
                        News::Lost { marks, .. } => format!("{} lost", ids(marks)),
                        News::Back { marks } => format!("{} back", ids(marks)),
                    });
                }
            }
            out
        }
    }

    /// The price of the cheapest model on the lower part of the price list.
    const PRICE: Rf = [648.0, 456.0, 716.0, 488.0];

    fn off(r: Rf, d: P) -> Rf {
        [r[0] + d.0, r[1] + d.1, r[2] + d.0, r[3] + d.1]
    }

    /// Slow; cargo test --release many_targets -- --ignored --nocapture
    #[test]
    #[ignore]
    fn many_targets_and_moves_never_lead_to_a_wrong_place() {
        let names = ["prices", "prices_down", "calendar", "editor", "chat", "calc", "bing", "notepad_text", "event", "picker", "browser"];
        let mut seed = 7u64;
        let mut any = |n: i32| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % n as u64) as i32
        };
        let shifted = |p: &Frame, d: At| {
            let mut f = Frame::new(1920, 1080, vec![200; 1920 * 1080 * 4]);
            lay(&mut f, p, [0, 0, 1920, 1080], d);
            f
        };
        let (mut right, mut asks, mut silent, mut searches, mut longest) = (0, 0, 0, vec![], Duration::ZERO);
        for i in 0..names.len() * 80 {
            let page = load(names[i % names.len()]);
            let (w, h) = (30 + any(200), 20 + any(50));
            let (x, y) = (100 + any(1620 - w), 60 + any(900 - h));
            let aim = [x as f32, y as f32, (x + w) as f32, (y + h) as f32];
            let (store, mut a) = (FrameStore::default(), Anchors::default());
            a.put(Target { id: "c".into(), stamp: 0, group: 0, aim: Some(aim), with: None, area: aim, scale: 1.0, frame: Arc::new(shifted(&page, (0, 0))) }, &store);
            if !a.all[0].patch.as_ref().is_some_and(Patch::unique) {
                continue;
            }
            // a frame drawn around it, which is on the next picture as well and stays where it is
            std::thread::sleep(MS(2));
            let ring = [[x - 24, y - 24, x + w + 24, y - 8], [x - 24, y + h + 8, x + w + 24, y + h + 24], [x - 24, y - 24, x - 8, y + h + 24], [x + w + 8, y - 24, x + w + 24, y + h + 24]];
            store.set_ours(&ring.map(|r| crate::frame::Rect { x0: r[0], y0: r[1], x1: r[2], y1: r[3] }));
            std::thread::sleep(MS(2));
            let d = if any(2) == 0 { (any(161) - 80, any(81) - 40) } else { (any(41) - 20, any(41) - 20) };
            let mut f = shifted(&page, d);
            for r in ring.map(|r| [r[0] + 6, r[1] + 6, r[2] - 6, r[3] - 6]) {
                (r[1]..r[3]).flat_map(|y| (r[0]..r[2]).map(move |x| (x, y))).for_each(|(x, y)| f.bgra[((y * 1920 + x) * 4) as usize..][..4].copy_from_slice(&[255, 92, 124, 255]));
            }
            let f = Arc::new(f);
            let (l, t) = (plane(&f), Instant::now());
            a.all[0].patch.as_ref().unwrap().search(&f, &l, None);
            searches.push(t.elapsed());
            longest = longest.max(t.elapsed());
            let now = Instant::now();
            let news: Vec<News> = (0..40).flat_map(|k| a.step(&f, &store, FAR, true, now + MS(50 * k))).collect();
            match news.first() {
                Some(News::Moved { by, .. }) => {
                    assert!((by.0 as i32 - d.0).abs() <= 1 && (by.1 as i32 - d.1).abs() <= 1, "{} {aim:?} moved by {d:?}, not {by:?}", names[i % names.len()]);
                    right += 1;
                }
                Some(News::Lost { .. }) => asks += 1,
                _ => silent += (d != (0, 0)) as i32,
            }
        }
        searches.sort();
        eprintln!("{right} found, {asks} for the model, {silent} not noticed; one search takes {:?}, at most {longest:?}", searches[searches.len() / 2]);
        assert!(silent * 50 <= right && asks * 5 <= right);
    }

    #[test]
    fn a_dragged_window_takes_its_marks_along_once_it_rests() {
        let at = (200, 100);
        let c = off(PRICE, (200.0, 100.0));
        let mut r = Rig::new(window("prices_down", at), &[("c", Some(c), c), ("t", None, off(c, (300.0, 0.0)))]);
        assert!(r.show(window("prices_down", at), 1000).is_empty(), "nothing moves by itself");
        for i in 1..8 {
            assert!(r.show(window("prices_down", (200 + 37 * i, 100 + 11 * i)), 50).is_empty(), "still on its way");
        }
        assert_eq!(r.show(window("prices_down", (460, 180)), 400), ["c+t by 260,80"]);
        assert!(r.show(window("prices_down", (460, 180)), 1000).is_empty());
        // and back again
        assert_eq!(r.show(window("prices_down", (190, 60)), 400), ["c+t by -270,-120"]);
    }

    #[test]
    fn a_page_that_scrolls_takes_them_along_and_what_is_scrolled_away_is_reported_once() {
        // "流光 3" is in the last row of the upper part and in the first row of the lower one
        let (up, down) = (load("prices"), load("prices_down"));
        let row = Patch::cut(&down, &plane(&down), None, [100.0, 205.0, 400.0, 235.0], 6.0).unwrap();
        let Search::One(p) = row.search(&up, &plane(&up), None) else { panic!("the row is on both") };
        let dy = (p.1 - row.at.1) as f32;
        let aim = [130.0, 205.0, 200.0, 235.0];
        let mut r = Rig::new(load("prices_down"), &[("name", Some(aim), aim), ("price", Some(PRICE), PRICE), ("t", None, off(PRICE, (100.0, 0.0)))]);
        let news = r.show(up, 2000);
        assert_eq!(news, [format!("name by 0,{dy}"), "price lost".into()], "the label stays with the price");
        assert!(r.show(load("prices"), 3000).is_empty(), "said once");
        assert_eq!(r.show(load("prices_down"), 1000), ["price back".to_string(), format!("name by 0,{}", -dy)]);
    }

    #[test]
    fn a_closed_window_and_another_page_are_no_new_place() {
        let c = off(PRICE, (200.0, 100.0));
        let mut r = Rig::new(window("prices_down", (200, 100)), &[("c", Some(c), c)]);
        assert_eq!(r.show(load("desktop"), 450), [""; 0], "it may be a moment only");
        assert_eq!(r.show(load("desktop"), 1000), ["c lost"]);
        for other in ["chat", "calendar", "editor", "notepad_text", "calc", "bing"] {
            assert!(r.show(load(other), 600).is_empty(), "{other}");
        }
        assert_eq!(r.show(window("prices_down", (300, 100)), 600), ["c by 100,0"], "opened again somewhere else");
    }

    #[test]
    fn one_of_two_that_look_the_same_is_never_guessed() {
        let (at, c) = ((20, 20), off(PRICE, (20.0, 20.0)));
        let mut r = Rig::new(window("prices_down", at), &[("c", Some(c), c)]);
        // the window has moved, and now a second one shows the same page
        let page = load("prices_down");
        let mut two = load("desktop");
        lay(&mut two, &page, [500, 380, 900, 560], (100, 700));
        lay(&mut two, &page, [500, 380, 900, 560], (1000, 300));
        assert_eq!(r.show(two, 2000), ["c lost"]);
        let mut one = load("desktop");
        lay(&mut one, &page, [500, 380, 900, 560], (1000, 300));
        assert_eq!(r.show(one, 600), ["c by 480,-100"], "only one is left");
    }

    #[test]
    fn two_of_a_kind_in_one_answer_go_where_the_third_goes() {
        // three buttons, two of them the same with nothing else around them
        let button = |f: &mut Frame, x: i32, y: i32, other: bool| {
            let page = load("editor");
            lay(f, &page, if other { [555, 108, 641, 148] } else { [313, 168, 377, 208] }, (x, y));
        };
        let page = |d: At| {
            let mut f = Frame::new(1920, 1080, vec![255; 1920 * 1080 * 4]);
            for (x, y, o) in [(400, 200, false), (400, 600, false), (900, 400, true)] {
                button(&mut f, x + d.0, y + d.1, o);
            }
            f
        };
        let at = |x: f32, y: f32, w: f32| [x, y, x + w, y + 40.0];
        let (a, b, c) = (at(400.0, 200.0, 64.0), at(400.0, 600.0, 64.0), at(900.0, 400.0, 86.0));
        let mut r = Rig::new(page((0, 0)), &[("a", Some(a), a), ("b", Some(b), b), ("c", Some(c), c)]);
        assert_eq!(r.show(page((70, 90)), 600), ["a+b+c by 70,90"]);
        let mut r = Rig::new(page((0, 0)), &[("a", Some(a), a)]);
        assert_eq!(r.show(page((70, 90)), 1500), ["a lost"], "alone it cannot be told");
    }

    #[test]
    fn a_highlight_or_a_tooltip_under_the_mouse_is_no_loss() {
        let mut r = Rig::new(load("prices_down"), &[("c", Some(PRICE), PRICE)]);
        // the row gets a light blue background
        let mut hot = load("prices_down");
        for y in 442..502 {
            for x in 121..1018 {
                let p = &mut hot.bgra[(y * 1920 + x) * 4..][..4];
                (p[1], p[2]) = ((p[1] as u32 * 244 / 255) as u8, (p[2] as u32 * 232 / 255) as u8);
            }
        }
        assert!(r.show(hot, 2000).is_empty());
        // a tooltip covers it while the mouse is there
        let tip = || {
            let mut f = load("prices_down");
            f.bgra.chunks_mut(4).enumerate().filter(|(i, _)| (640..900).contains(&(i % 1920)) && (450..520).contains(&(i / 1920))).for_each(|(_, p)| p.fill(40));
            f
        };
        assert!(r.show_with(tip(), 2000, (680.0, 470.0)).is_empty());
        assert_eq!(r.show(tip(), 1000), ["c lost"], "but not once the mouse has left");
        assert_eq!(r.show(load("prices_down"), 100), ["c back"]);
    }

    #[test]
    fn another_row_in_the_same_place_is_not_the_same() {
        // the list moves up by exactly one row, so that its lines are where lines were before
        let page = load("prices_down");
        let mut f = load("prices_down");
        lay(&mut f, &page, [110, 253, 1030, 503], (110, 190));
        let whole = [121.0, 380.0, 1018.0, 440.0];
        let mut r = Rig::new(page, &[("row", Some(whole), whole)]);
        assert_eq!(r.show(f, 600), ["row by 0,-63"]);
    }

    #[test]
    fn a_blank_spot_is_not_followed_and_says_nothing() {
        let blank = [1300.0, 700.0, 1400.0, 740.0];
        let mut r = Rig::new(load("prices_down"), &[("c", Some(blank), blank)]);
        assert!(r.a.all[0].patch.is_none());
        assert!(r.show(load("chat"), 3000).is_empty());
    }

    #[test]
    fn another_display_in_view_says_nothing() {
        let mut r = Rig::new(load("prices_down"), &[("c", Some(PRICE), PRICE)]);
        assert!(r.show(Frame { x: 1920, display: 1, ..load("desktop") }, 3000).is_empty());
        assert!(r.show(load("prices_down"), 500).is_empty());
    }
}
