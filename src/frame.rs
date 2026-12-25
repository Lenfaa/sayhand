//! The latest picture of the screen, plus "did it change / has it settled" tests. Nothing here leaves the machine.
use anyhow::Result;
use fast_image_resize::{PixelType, ResizeOptions, Resizer, images::Image, images::ImageRef};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The height of a sharp picture for a model.
pub const FULL: u32 = 1080;
/// Share of sampled pixels that must differ before the whole screen counts as changed (a blinking caret does not).
const SCREEN_CHANGED: f64 = 0.0005;
const REGION_CHANGED: f64 = 0.15;
/// Side of the squares in which motion is tracked.
const TILE: usize = 64;
/// How far back the store remembers what moved.
const MEMORY: Duration = Duration::from_secs(10);
/// How long to look at a display that just came into view before calling the screen settled.
const SWITCHED: Duration = Duration::from_millis(500);

pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
    /// Where the picture lies on the virtual desktop, and on which display.
    pub x: i32,
    pub y: i32,
    pub display: usize,
    /// When it was taken.
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub fn around(x: i32, y: i32, hw: i32, hh: i32) -> Self {
        Self { x0: x - hw, y0: y - hh, x1: x + hw, y1: y + hh }
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x0..self.x1).contains(&x) && (self.y0..self.y1).contains(&y)
    }
}

/// Side of the squares in which our own marks are left out of comparisons, as a power of two.
const CELL: usize = 3;
/// A mark may still be on a picture this long after it was taken off the screen.
const LAG: Duration = Duration::from_millis(500);
/// Older pictures than this are compared with nothing any more.
const FORGET: Duration = Duration::from_secs(60);

/// Where our own marks are and were, in desktop coordinates. A change there says nothing about the programs below.
#[derive(Default)]
struct Ours(Vec<(Rect, Instant, Option<Instant>)>);

pub struct Mask {
    w: usize,
    cells: Vec<bool>,
}

impl Mask {
    fn none(f: &Frame) -> Self {
        let w = (f.w as usize >> CELL) + 1;
        Self { w, cells: vec![false; w * ((f.h as usize >> CELL) + 1)] }
    }

    /// One of the squares of `Frame::tiles`.
    fn hide_tile(&mut self, x: usize, y: usize) {
        const N: usize = TILE >> CELL;
        for (cx, cy) in (y * N..(y + 1) * N).flat_map(|cy| (x * N..(x + 1) * N).map(move |cx| (cx, cy))) {
            if cx < self.w && let Some(c) = self.cells.get_mut(cy * self.w + cx) {
                *c = true;
            }
        }
    }

    pub fn hides(&self, x: usize, y: usize) -> bool {
        self.cells[(y >> CELL) * self.w + (x >> CELL)]
    }
}

impl Ours {
    fn set(&mut self, areas: &[Rect], now: Instant) {
        for o in self.0.iter_mut().filter(|o| o.2.is_none() && !areas.contains(&o.0)) {
            o.2 = Some(now);
        }
        let new: Vec<_> = areas.iter().filter(|r| !self.0.iter().any(|o| o.2.is_none() && o.0 == **r)).map(|r| (*r, now, None)).collect();
        self.0.extend(new);
        self.0.retain(|o| o.2.is_none_or(|t| now - t < FORGET));
    }

    /// What to leave out when comparing these two pictures of the same place; None: nothing.
    fn mask(&self, a: &Frame, b: &Frame) -> Option<Mask> {
        self.between(a, a.at.min(b.at), a.at.max(b.at))
    }

    /// Where something of ours was on the display of `a` at any time between these two.
    fn between(&self, a: &Frame, from: Instant, to: Instant) -> Option<Mask> {
        let (w, h) = ((a.w as usize >> CELL) + 1, (a.h as usize >> CELL) + 1);
        let mut m: Option<Mask> = None;
        for (r, _, _) in self.0.iter().filter(|o| o.1 <= to && o.2.is_none_or(|t| t + LAG >= from)) {
            if r.x1 <= a.x || r.y1 <= a.y || r.x0 >= a.x + a.w as i32 || r.y0 >= a.y + a.h as i32 {
                continue;
            }
            let cell = |v: i32, max: u32| v.clamp(0, max as i32) as usize >> CELL;
            let (x0, x1) = (cell(r.x0 - a.x, a.w), cell(r.x1 - a.x, a.w));
            let (y0, y1) = (cell(r.y0 - a.y, a.h), cell(r.y1 - a.y, a.h));
            let m = m.get_or_insert_with(|| Mask { w, cells: vec![false; w * h] });
            for y in y0..=y1 {
                m.cells[y * w + x0..=y * w + x1].fill(true);
            }
        }
        m
    }
}

fn differs(p: &[u8; 4], q: &[u8; 4]) -> bool {
    p[0].abs_diff(q[0]) > 24 || p[1].abs_diff(q[1]) > 24 || p[2].abs_diff(q[2]) > 24
}

/// Pixels as they come from the screen, as JPEG.
pub fn encode(px: &[u8], (w, h): (u32, u32), quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(400_000);
    jpeg_encoder::Encoder::new(&mut out, quality).encode(px, w as u16, h as u16, jpeg_encoder::ColorType::Bgra)?;
    Ok(out)
}

impl Frame {
    pub fn new(w: u32, h: u32, bgra: Vec<u8>) -> Self {
        Self { w, h, bgra, x: 0, y: 0, display: 0, at: Instant::now() }
    }

    pub fn same_place(&self, o: &Frame) -> bool {
        (self.w, self.h, self.x, self.y, self.display) == (o.w, o.h, o.x, o.y, o.display)
    }

    /// Share of the pixels in `r` (desktop coordinates) that differ clearly, apart from what `mask` hides.
    /// Pictures of different places count as fully different.
    fn diff(&self, o: &Frame, r: Rect, mask: Option<&Mask>) -> f64 {
        if !self.same_place(o) {
            return 1.0;
        }
        let (w, h) = (self.w as i32, self.h as i32);
        let (x0, x1) = ((r.x0 - self.x).clamp(0, w) as usize, (r.x1 - self.x).clamp(0, w) as usize);
        let (y0, y1) = ((r.y0 - self.y).clamp(0, h) as usize, (r.y1 - self.y).clamp(0, h) as usize);
        let (mut n, mut d) = (0u32, 0u32);
        for y in y0..y1 {
            let row = y * self.w as usize * 4;
            let (a, b) = (&self.bgra[row + x0 * 4..row + x1 * 4], &o.bgra[row + x0 * 4..row + x1 * 4]);
            for (x, (p, q)) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).enumerate() {
                if mask.is_none_or(|m| !m.hides(x0 + x, y)) {
                    n += 1;
                    d += differs(p, q) as u32;
                }
            }
        }
        if n == 0 { 0.0 } else { d as f64 / n as f64 }
    }

    /// So many changed samples are still no change of the whole screen.
    fn threshold(&self) -> u32 {
        (((self.w as usize).div_ceil(2) * (self.h as usize).div_ceil(2)) as f64 * SCREEN_CHANGED) as u32
    }

    fn tiles(&self) -> (usize, usize) {
        ((self.w as usize).div_ceil(TILE), (self.h as usize).div_ceil(TILE))
    }

    /// Changed samples (every second pixel of every second row) per square, or None for pictures of different places.
    fn tile_diff(&self, o: &Frame, mask: Option<&Mask>) -> Option<Vec<u16>> {
        if !self.same_place(o) {
            return None;
        }
        let (tw, th) = self.tiles();
        let mut out = vec![0u16; tw * th];
        let row = self.w as usize * 4;
        for y in (0..self.h as usize).step_by(2) {
            let (a, b) = (&self.bgra[y * row..(y + 1) * row], &o.bgra[y * row..(y + 1) * row]);
            let line = &mut out[y / TILE * tw..(y / TILE + 1) * tw];
            for (x, (p, q)) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).enumerate().step_by(2) {
                line[x / TILE] += (differs(p, q) && mask.is_none_or(|m| !m.hides(x, y))) as u16;
            }
        }
        Some(out)
    }

    /// The point on the picture of this frame that is uploaded in size `sent`, for a point on the virtual desktop; it may lie outside.
    pub fn from_desktop(&self, x: f32, y: f32, sent: (u32, u32)) -> (i32, i32) {
        let k = sent.0 as f32 / self.w as f32;
        (((x - self.x as f32) * k).round() as i32, ((y - self.y as f32) * k).round() as i32)
    }

    /// The point on the virtual desktop for a point on the uploaded picture of this frame.
    pub fn to_desktop(&self, x: i32, y: i32, sent: (u32, u32)) -> (i32, i32) {
        let (x, y) = to_native(x, y, sent, (self.w, self.h));
        (x + self.x, y + self.y)
    }

    /// The size in which it has as many pixels as a 16:9 picture of this height, and is never enlarged. Upright and very wide displays
    /// would become too small to read if they had to fit into that picture.
    pub fn size_in(&self, height: u32) -> (u32, u32) {
        let most = height as f64 * height as f64 * 16.0 / 9.0;
        let k = (most / (self.w as f64 * self.h as f64)).sqrt().min(1.0);
        ((self.w as f64 * k).round() as u32, (self.h as f64 * k).round() as u32)
    }

    /// A free place for a text of this size (all in desktop pixels): where the picture is calm, not on top of `avoid`,
    /// and otherwise close to where people look, a little right of and below the middle. Returns its top left corner.
    pub fn calm_place(&self, size: (i32, i32), scale: f32, avoid: &[[f32; 4]]) -> (i32, i32) {
        const S: usize = 16;
        let (cw, ch) = (self.w as usize / S, self.h as usize / S);
        // how many samples differ from their neighbours, summed up from the top left corner
        let mut sum = vec![0u32; (cw + 1) * (ch + 1)];
        let px = |x: usize, y: usize| &self.bgra.as_chunks::<4>().0[y * self.w as usize + x];
        for cy in 0..ch {
            for cx in 0..cw {
                let mut n = 0;
                for (x, y) in (0..S - 4).step_by(4).flat_map(|y| (0..S - 4).step_by(4).map(move |x| (cx * S + x, cy * S + y))) {
                    n += (differs(px(x, y), px(x + 4, y)) || differs(px(x, y), px(x, y + 4))) as u32;
                }
                let i = (cy + 1) * (cw + 1) + cx + 1;
                sum[i] = n + sum[i - 1] + sum[i - cw - 1] - sum[i - cw - 2];
            }
        }
        let cells = |v: i32| (v as usize).div_ceil(S);
        let (tw, th) = (cells(size.0).min(cw), cells(size.1).min(ch));
        // the taskbar is no place for notes
        let (edge, bottom) = ((24.0 * scale) as usize / S, (64.0 * scale) as usize / S);
        let (mut best, mut least) = ((0, 0), f32::MAX);
        for y in (edge..=ch.saturating_sub(th + bottom).max(edge)).step_by(2) {
            for x in (edge..=cw.saturating_sub(tw + edge).max(edge)).step_by(2) {
                let (x0, y0, x1, y1) = (x.min(cw), y.min(ch), (x + tw).min(cw), (y + th).min(ch));
                let at = |x: usize, y: usize| sum[y * (cw + 1) + x] as i64;
                let busy = (at(x1, y1) + at(x0, y0) - at(x0, y1) - at(x1, y0)) as f32 / (9 * tw * th).max(1) as f32;
                let (cx, cy) = ((x + tw / 2) as f32 / cw as f32 - 0.62, (y + th / 2) as f32 / ch as f32 - 0.58);
                let (left, top) = (self.x as f32 + (x * S) as f32, self.y as f32 + (y * S) as f32);
                let (right, low) = (left + size.0 as f32, top + size.1 as f32);
                let taken = avoid.iter().any(|a| a[0] < right && left < a[2] && a[1] < low && top < a[3]);
                let cost = 400.0 * busy + 10.0 * cx.hypot(cy) + if taken { 1000.0 } else { 0.0 };
                if cost < least {
                    (best, least) = ((x, y), cost);
                }
            }
        }
        (self.x + (best.0 * S) as i32, self.y + (best.1 * S) as i32)
    }

    /// The pixels, and the size they are in now.
    pub fn fitted(&self, height: u32) -> Result<(std::borrow::Cow<'_, [u8]>, u32, u32)> {
        let (w, h) = self.size_in(height);
        Ok((self.in_size((w, h))?, w, h))
    }

    fn in_size(&self, (w, h): (u32, u32)) -> Result<std::borrow::Cow<'_, [u8]>> {
        if (w, h) == (self.w, self.h) {
            return Ok(self.bgra[..].into());
        }
        let src = ImageRef::new(self.w, self.h, &self.bgra, PixelType::U8x4)?;
        let mut dst = Image::new(w, h, PixelType::U8x4);
        Resizer::new().resize(&src, &mut dst, &ResizeOptions::new().use_alpha(false))?;
        Ok(dst.into_vec().into())
    }

    /// Fit into this height and encode as JPEG. Returns the bytes and the size.
    pub fn jpeg(&self, quality: u8, height: u32) -> Result<(Vec<u8>, u32, u32)> {
        let (w, h) = self.size_in(height);
        Ok((self.jpeg_in(quality, (w, h))?, w, h))
    }

    /// The same in just this size.
    pub fn jpeg_in(&self, quality: u8, size: (u32, u32)) -> Result<Vec<u8>> {
        encode(&self.in_size(size)?, size, quality)
    }

    /// The pixels of a part of it (left, top, right, bottom), in another size.
    pub fn part(&self, area: [u32; 4], size: (u32, u32)) -> Result<Vec<u8>> {
        let src = ImageRef::new(self.w, self.h, &self.bgra, PixelType::U8x4)?;
        let mut dst = Image::new(size.0, size.1, PixelType::U8x4);
        let [x, y, w, h] = [area[0], area[1], area[2] - area[0], area[3] - area[1]].map(f64::from);
        Resizer::new().resize(&src, &mut dst, &ResizeOptions::new().use_alpha(false).crop(x, y, w, h))?;
        Ok(dst.into_vec())
    }

    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        let rgb: Vec<u8> = self.bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
        path.parent().map(std::fs::create_dir_all).transpose()?;
        Ok(image::save_buffer(path, &rgb, self.w, self.h, image::ColorType::Rgb8)?)
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let im = image::open(path)?.into_rgba8();
        let (w, h) = im.dimensions();
        let mut bgra = im.into_raw();
        bgra.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
        Ok(Self::new(w, h, bgra))
    }
}

/// Map a point on the uploaded picture back to real pixels.
pub fn to_native(x: i32, y: i32, sent: (u32, u32), native: (u32, u32)) -> (i32, i32) {
    let f = |v: i32, s: u32, n: u32| (((v as f64 + 0.5) * n as f64 / s as f64) as i32).clamp(0, n as i32 - 1);
    (f(x, sent.0, native.0), f(y, sent.1, native.1))
}

/// What changed between two frames that followed each other; None: a picture of another place.
type Moved = Option<Vec<u16>>;

struct Inner {
    frame: Option<Arc<Frame>>,
    history: VecDeque<(Instant, Moved)>,
}

pub struct FrameStore {
    inner: Mutex<Inner>,
    ours: Mutex<Ours>,
    cv: Condvar,
}

impl Default for FrameStore {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner { frame: None, history: VecDeque::new() }), ours: Mutex::default(), cv: Condvar::new() }
    }
}

#[derive(Clone, Copy)]
pub struct Settle {
    pub first: Duration,
    pub quiet: Duration,
    pub max: Duration,
}

/// What became of a place since an earlier picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Drift {
    Same,
    /// It looks different, but it was moving all by itself when that picture was taken and still is: a game, a video.
    Always,
    Changed,
}

impl Settle {
    /// For something that is still opening or loading, as the model says: it may take a while until anything can be seen of it.
    pub fn patient(quiet: Duration) -> Self {
        Self { first: Duration::from_millis(1500), quiet, max: Duration::from_millis(2500) }
    }
}

/// Squares that were moving all by themselves just before something was done (a video, an animated wallpaper,
/// a level meter), and how much the rest moved. A change there says nothing about our click.
pub struct Calm {
    restless: Vec<bool>,
    /// Changed samples outside the restless squares above which the screen counts as changed.
    threshold: u32,
    /// So much is moving that no change can be seen at all.
    pub blind: bool,
}

impl Calm {
    fn moved(&self, m: &Moved) -> bool {
        self.moved_besides(m, &[])
    }

    /// Like `moved`, also leaving out the squares in `also`.
    fn moved_besides(&self, m: &Moved, also: &[bool]) -> bool {
        match m {
            None => true,
            Some(t) => {
                let skip = |k: usize| self.restless[k] || also.get(k).copied().unwrap_or(false);
                t.iter().enumerate().filter(|&(k, _)| !skip(k)).map(|(_, &n)| n as u32).sum::<u32>() > self.threshold
            }
        }
    }
}

/// Squares that kept changing since `since`, over a while and up to now: motion the step started, or uncovered,
/// that does not stop (a live wallpaper behind the windows just minimised, a video that began to play).
fn restless_since(history: &VecDeque<(Instant, Moved)>, since: Instant, now: Instant, tiles: usize) -> Vec<bool> {
    let mut times: Vec<Vec<Instant>> = vec![vec![]; tiles];
    for (t, m) in history.iter().filter(|(t, _)| *t >= since) {
        let Some(m) = m else {
            // another display: nothing before this is comparable
            times.iter_mut().for_each(Vec::clear);
            continue;
        };
        for (k, &n) in m.iter().enumerate().take(tiles) {
            if n > 0 {
                times[k].push(*t);
            }
        }
    }
    times
        .iter()
        .map(|t| t.len() >= 4 && t[t.len() - 1] - t[0] >= Duration::from_millis(400) && now - t[t.len() - 1] <= Duration::from_millis(250))
        .collect()
}

impl Inner {
    fn calm(&self, at: Instant) -> Calm {
        let Some(f) = &self.frame else { return Calm { restless: vec![], threshold: 0, blind: false } };
        let (tw, th) = f.tiles();
        let threshold = f.threshold();
        // seen moving several times over a while, and still moving when the step began
        let recent: Vec<_> = self.history.iter().filter(|(t, _)| *t <= at && at - *t <= Duration::from_millis(800)).collect();
        let mut restless = vec![false; tw * th];
        if !recent.iter().any(|(_, m)| m.is_none()) {
            for (i, r) in restless.iter_mut().enumerate() {
                let times: Vec<Instant> = recent.iter().filter(|(_, m)| m.as_ref().is_some_and(|m| m.get(i).is_some_and(|&n| n > 0))).map(|(t, _)| *t).collect();
                *r = times.len() >= 3
                    && times[times.len() - 1] - times[0] >= Duration::from_millis(400)
                    && at - times[times.len() - 1] <= Duration::from_millis(250);
            }
        }
        // small things wandering all over the screen (snow on a wallpaper) are the floor, if they kept going;
        // a single burst, such as the start menu that just opened, is not
        let mut c = Calm { restless, threshold, blind: false };
        let mut sums: Vec<u32> = recent.iter().filter_map(|(_, m)| m.as_ref()).map(|m| m.iter().zip(&c.restless).filter(|&(_, r)| !r).map(|(&n, _)| n as u32).sum()).collect();
        let going = recent.len() >= 5 && recent.first().zip(recent.last()).is_some_and(|(a, b)| b.0 - a.0 >= Duration::from_millis(400) && at - b.0 <= Duration::from_millis(250));
        if going && !sums.is_empty() {
            sums.sort_unstable();
            c.threshold = threshold.max(sums[sums.len() / 2] * 3);
        }
        c.blind = c.restless.iter().filter(|&&r| r).count() * 2 > c.restless.len().max(1);
        c
    }
}

impl FrameStore {
    /// Our own marks are drawn here now (desktop coordinates). Has to be told before they appear on any picture.
    pub fn set_ours(&self, areas: &[Rect]) {
        self.ours.lock().unwrap().set(areas, Instant::now());
    }

    /// Where our own marks were on this picture at `at`, with a little room; None: nowhere. No newer picture means that this one
    /// still shows what is on the screen, so for the latest one `at` is now.
    pub fn ours_on(&self, f: &Frame, at: Instant) -> Option<Mask> {
        self.ours.lock().unwrap().between(f, at, at)
    }

    /// What changed from `before` to `after` apart from our own marks.
    fn tile_diff(&self, before: &Frame, after: &Frame) -> Moved {
        let mask = self.ours.lock().unwrap().mask(before, after);
        after.tile_diff(before, mask.as_ref())
    }

    /// Whether the picture changed clearly in `r` (desktop coordinates), apart from our own marks.
    pub fn region_changed(&self, before: &Frame, after: &Frame, r: Rect) -> bool {
        let mask = self.ours.lock().unwrap().mask(before, after);
        after.diff(before, r, mask.as_ref()) > REGION_CHANGED
    }

    /// The same for a place that is about to be pressed, the picture `before` being the one it was chosen on. Another picture would be
    /// no better if something there never stops moving.
    pub fn drift(&self, before: &Frame, after: &Frame, r: Rect) -> Drift {
        if !self.region_changed(before, after, r) {
            return Drift::Same;
        }
        if !before.same_place(after) {
            return Drift::Changed;
        }
        let mut mask = self.ours.lock().unwrap().mask(before, after).unwrap_or_else(|| Mask::none(after));
        let (then, now) = {
            let i = self.inner.lock().unwrap();
            (i.calm(before.at), i.calm(Instant::now()))
        };
        let tw = after.tiles().0;
        for k in (0..then.restless.len().min(now.restless.len())).filter(|&k| then.restless[k] && now.restless[k]) {
            mask.hide_tile(k % tw, k / tw);
        }
        if after.diff(before, r, Some(&mask)) > REGION_CHANGED { Drift::Changed } else { Drift::Always }
    }

    /// Whether anything appeared or went closely around `r` (desktop coordinates), apart from our own marks: a window that opened,
    /// a page that scrolled. False for pictures of different places.
    pub fn changed_around(&self, before: &Frame, after: &Frame, r: Rect) -> bool {
        if !before.same_place(after) {
            return false;
        }
        const BAND: i32 = 20;
        let r = Rect { x0: r.x0 - BAND, y0: r.y0 - BAND, x1: r.x1 + BAND, y1: r.y1 + BAND };
        let mask = self.ours.lock().unwrap().mask(before, after);
        after.diff(before, r, mask.as_ref()) > 0.02
    }

    pub fn push(&self, f: Frame) {
        let old = self.latest();
        let moved = old.as_ref().map(|o| self.tile_diff(o, &f));
        let changed = match &moved {
            Some(Some(t)) => t.iter().map(|&n| n as u32).sum::<u32>() > f.threshold(),
            _ => true,
        };
        let now = Instant::now();
        let mut i = self.inner.lock().unwrap();
        i.frame = Some(Arc::new(f));
        match moved {
            Some(Some(t)) if t.iter().all(|&n| n == 0) => {}
            Some(m) => i.history.push_back((now, m)),
            None => {}
        }
        while i.history.front().is_some_and(|(t, _)| now - *t > MEMORY) {
            i.history.pop_front();
        }
        if changed {
            self.cv.notify_all();
        }
    }

    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.inner.lock().unwrap().frame.clone()
    }

    /// Where the screen kept changing lately, in desktop coordinates, and in how many squares: for the log when a step waited long.
    pub fn moving(&self, within: Duration) -> Option<(Rect, usize)> {
        let i = self.inner.lock().unwrap();
        let f = i.frame.as_ref()?;
        let tw = f.tiles().0;
        let now = Instant::now();
        let mut hit = vec![false; f.tiles().0 * f.tiles().1];
        for (_, m) in i.history.iter().filter(|(t, _)| now - *t <= within) {
            for (h, &n) in hit.iter_mut().zip(m.as_ref()?) {
                *h |= n > 0;
            }
        }
        let tiles: Vec<usize> = hit.iter().enumerate().filter(|(_, h)| **h).map(|(k, _)| k).collect();
        let (x0, x1) = (tiles.iter().map(|k| k % tw).min()?, tiles.iter().map(|k| k % tw).max()?);
        let (y0, y1) = (tiles.iter().map(|k| k / tw).min()?, tiles.iter().map(|k| k / tw).max()?);
        let px = |v: usize| (v * TILE) as i32;
        Some((Rect { x0: f.x + px(x0), y0: f.y + px(y0), x1: f.x + px(x1 + 1).min(f.w as i32), y1: f.y + px(y1 + 1).min(f.h as i32) }, tiles.len()))
    }

    pub fn calm(&self, at: Instant) -> Calm {
        self.inner.lock().unwrap().calm(at)
    }

    /// Changed samples from `before` to `after` outside what was moving anyway at `at`, only in squares that touch `near` if given.
    pub fn changed_samples(&self, before: &Frame, after: &Frame, at: Instant, near: Option<Rect>) -> u32 {
        let Some(t) = self.tile_diff(before, after) else { return u32::MAX };
        let c = self.calm(at);
        let tw = after.tiles().0;
        let touches = |k: usize| {
            near.is_none_or(|r| {
                let (x, y) = (after.x + ((k % tw) * TILE) as i32, after.y + ((k / tw) * TILE) as i32);
                x < r.x1 && r.x0 < x + TILE as i32 && y < r.y1 && r.y0 < y + TILE as i32
            })
        };
        t.iter().enumerate().filter(|&(k, _)| !c.restless.get(k).copied().unwrap_or(false) && touches(k)).map(|(_, &n)| n as u32).sum()
    }

    /// Whether `after` differs from `before` in more than what was moving anyway at `at`.
    pub fn differs(&self, before: &Frame, after: &Frame, at: Instant) -> bool {
        let c = self.calm(at);
        c.blind || c.moved(&self.tile_diff(before, after))
    }

    /// Block until the screen reacts to something done at `since` and is quiet again. Motion that was going on
    /// before `since` is ignored. Gives up after `first` if nothing moves, and after `max` in any case. Returns whether anything moved.
    pub fn settle(&self, since: Instant, s: Settle, stop: impl Fn() -> bool) -> bool {
        let mut i = self.inner.lock().unwrap();
        let calm = i.calm(since);
        if calm.blind {
            // nothing to learn from the pictures: give the screen a moment and hope for the best
            drop(i);
            let until = since + s.first.min(Duration::from_millis(400));
            while Instant::now() < until && !stop() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return true;
        }
        loop {
            let now = Instant::now();
            let tiles = i.frame.as_ref().map_or(0, |f| f.tiles().0 * f.tiles().1);
            let first = i.history.iter().find(|(t, m)| *t >= since && calm.moved(m)).map(|(t, _)| *t);
            // once the screen has reacted, motion that keeps going does not hold us up
            let going = restless_since(&i.history, since, now, tiles);
            let last = first.map(|f| {
                i.history.iter().rev().take_while(|(t, _)| *t >= since).find(|(_, m)| calm.moved_besides(m, &going)).map_or(f, |(t, _)| *t)
            });
            // after a switch to another display, whatever moves there is new to us: a short look is enough
            let switched = i.history.iter().rev().take_while(|(t, _)| *t >= since).find(|(_, m)| m.is_none()).map(|(t, _)| *t);
            let until = match (last, switched) {
                (Some(l), Some(w)) => (l + s.quiet).min(w + SWITCHED).min(since + s.max),
                (Some(l), None) => (l + s.quiet).min(since + s.max),
                (None, _) => since + s.first,
            };
            if now >= until || stop() {
                return last.is_some();
            }
            let nap = (until - now).min(Duration::from_millis(20));
            i = self.cv.wait_timeout(i, nap).unwrap().0;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn flat(w: u32, h: u32, v: u8) -> Frame {
        Frame::new(w, h, vec![v; (w * h * 4) as usize])
    }

    pub fn paint(f: &mut Frame, r: Rect, v: u8) {
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                let i = (y as usize * f.w as usize + x as usize) * 4;
                f.bgra[i..i + 4].fill(v);
            }
        }
    }

    fn changed(a: &Frame, b: &Frame) -> bool {
        b.tile_diff(a, None).is_none_or(|t| t.iter().map(|&n| n as u32).sum::<u32>() > b.threshold())
    }

    fn region(a: &Frame, b: &Frame, r: Rect) -> bool {
        b.diff(a, r, None) > REGION_CHANGED
    }

    #[test]
    fn what_we_draw_ourselves_is_no_change() {
        let st = FrameStore::default();
        let (mark, near) = (Rect { x0: 400, y0: 300, x1: 600, y1: 340 }, Rect::around(500, 320, 60, 40));
        st.push(flat(800, 600, 200));
        let before = st.latest().unwrap();
        st.set_ours(&[mark]);
        let mut f = flat(800, 600, 200);
        paint(&mut f, mark, 30);
        st.push(f);
        let with = st.latest().unwrap();
        assert!(!st.differs(&before, &with, Instant::now()) && !st.region_changed(&before, &with, near));
        assert_eq!(st.changed_samples(&before, &with, Instant::now(), None), 0);
        assert!(st.moving(Duration::from_secs(1)).is_none(), "nothing to wait for either");
        // a program changes something next to it
        let mut f = flat(800, 600, 200);
        paint(&mut f, mark, 30);
        paint(&mut f, Rect { x0: 100, y0: 300, x1: 300, y1: 340 }, 90);
        st.push(f);
        let menu = st.latest().unwrap();
        assert!(st.differs(&before, &menu, Instant::now()) && st.region_changed(&before, &menu, Rect::around(200, 320, 60, 40)));
        // the mark goes, and what comes up from under it is no change either
        st.set_ours(&[]);
        st.push(flat(800, 600, 200));
        let after = st.latest().unwrap();
        assert!(!st.differs(&with, &after, Instant::now()) && !st.region_changed(&with, &after, near));
        // pictures from long after count in full again
        let later = |v: u8| Frame { at: Instant::now() + LAG * 2, ..flat(800, 600, v) };
        assert!(st.region_changed(&later(200), &later(90), near));
        // marks on another display have nothing to do with this one
        st.set_ours(&[Rect { x0: 900, y0: 0, x1: 1000, y1: 50 }, Rect { x0: -500, y0: -90, x1: -1, y1: 5000 }]);
        assert!(st.ours.lock().unwrap().mask(&later(1), &later(1)).is_none());
    }

    #[test]
    fn a_window_that_opened_under_a_text_is_noticed_at_its_edge() {
        let st = FrameStore::default();
        let text = Rect { x0: 400, y0: 300, x1: 600, y1: 340 };
        let before = flat(800, 600, 200);
        st.set_ours(&[text]);
        let mut same = flat(800, 600, 200);
        paint(&mut same, text, 30);
        assert!(!st.changed_around(&before, &same, text), "only the text itself");
        let mut far = flat(800, 600, 200);
        paint(&mut far, Rect { x0: 0, y0: 0, x1: 300, y1: 200 }, 90);
        assert!(!st.changed_around(&before, &far, text));
        let mut window = flat(800, 600, 200);
        paint(&mut window, Rect { x0: 380, y0: 200, x1: 790, y1: 500 }, 250);
        paint(&mut window, text, 30);
        assert!(st.changed_around(&before, &window, text));
        assert!(!st.changed_around(&before, &Frame { display: 1, ..window }, text), "another screen says nothing");
    }

    #[test]
    fn notes_go_where_the_picture_is_calm() {
        // a page full of text on the left, a blank right half with a picture in it
        let mut f = Frame { x: 1000, y: 200, ..flat(1920, 1080, 240) };
        for y in (40..1000).step_by(24) {
            for x in (40..900).step_by(12) {
                paint(&mut f, Rect { x0: x, y0: y, x1: x + 6, y1: y + 12 }, 20);
            }
        }
        for i in 0..40 {
            paint(&mut f, Rect { x0: 1000 + i * 10, y0: 500, x1: 1005 + i * 10, y1: 800 }, 20);
        }
        let hits = |p: (i32, i32), r: Rect| p.0 - 1000 < r.x1 && r.x0 < p.0 - 1000 + 400 && p.1 - 200 < r.y1 && r.y0 < p.1 - 200 + 100;
        let p = f.calm_place((400, 100), 1.0, &[]);
        assert!(!hits(p, Rect { x0: 40, y0: 40, x1: 900, y1: 1000 }) && !hits(p, Rect { x0: 1000, y0: 500, x1: 1400, y1: 800 }), "{p:?}");
        assert!(p.0 >= 1000 && p.0 + 400 <= 2920 && p.1 >= 200 && p.1 + 100 <= 200 + 1080 - 48, "on that display, above the taskbar: {p:?}");
        // what is written there already is not written over
        let there = [p.0 as f32, p.1 as f32, p.0 as f32 + 400.0, p.1 as f32 + 100.0];
        let q = f.calm_place((400, 100), 1.0, &[there]);
        assert!((q.1 - p.1).abs() >= 100 || (q.0 - p.0).abs() >= 400, "{p:?} {q:?}");
        // a screen without a calm place still gives one
        assert!(flat(300, 200, 0).calm_place((400, 100), 1.0, &[]).0 >= 0);
    }

    #[test]
    fn caret_is_not_a_change_but_a_menu_is() {
        let a = flat(1920, 1080, 200);
        let mut caret = flat(1920, 1080, 200);
        paint(&mut caret, Rect { x0: 500, y0: 500, x1: 502, y1: 520 }, 0);
        assert!(!changed(&a, &caret));
        let mut menu = flat(1920, 1080, 200);
        paint(&mut menu, Rect { x0: 500, y0: 500, x1: 700, y1: 560 }, 0);
        assert!(changed(&a, &menu));
    }

    #[test]
    fn region_check_looks_only_near_the_target() {
        let a = flat(800, 600, 200);
        let mut b = flat(800, 600, 200);
        paint(&mut b, Rect { x0: 0, y0: 0, x1: 300, y1: 300 }, 10);
        assert!(!region(&a, &b, Rect::around(600, 500, 60, 40)));
        assert!(region(&a, &b, Rect::around(200, 200, 60, 40)));
        assert!(!region(&a, &b, Rect::around(799, 599, 60, 40)), "edges are clamped");
        assert!(changed(&a, &flat(801, 600, 200)));
        let elsewhere = Frame { x: 800, display: 1, ..flat(800, 600, 200) };
        assert!(changed(&a, &elsewhere) && region(&a, &elsewhere, Rect::around(200, 200, 60, 40)), "another display");
        // regions are given in desktop coordinates
        let (mut c, mut e) = (Frame { x: -800, y: -50, ..flat(800, 600, 200) }, Frame { x: -800, y: -50, ..flat(800, 600, 200) });
        paint(&mut e, Rect { x0: 0, y0: 0, x1: 100, y1: 100 }, 10);
        assert!(region(&c, &e, Rect::around(-750, 0, 40, 40)));
        assert!(!region(&c, &e, Rect::around(-50, 400, 40, 40)));
        c.bgra.fill(10);
        assert!(!region(&c, &e, Rect::around(-750, 0, 40, 40)));
    }

    #[test]
    fn points_on_the_picture_land_on_the_right_display() {
        // a 4K display at 150 % to the left of the primary one, sent as 1920x1080
        let f = Frame { x: -3840, y: -200, display: 1, ..flat(3840, 2160, 0) };
        // the middle of each uploaded pixel
        assert_eq!(f.to_desktop(0, 0, (1920, 1080)), (-3839, -199));
        assert_eq!(f.to_desktop(960, 540, (1920, 1080)), (-1919, 881));
        assert_eq!(f.to_desktop(1919, 1079, (1920, 1080)), (-1, 1959));
        // a small display above, sent at its own size
        let g = Frame { x: 300, y: -1024, display: 2, ..flat(1280, 1024, 0) };
        assert_eq!(g.to_desktop(10, 1023, (1280, 1024)), (310, -1));
        // and back, for telling the model where a mark is
        assert_eq!((f.from_desktop(-1919.0, 881.0, f.size_in(FULL)), g.from_desktop(310.0, -1.0, g.size_in(FULL))), ((961, 541), (10, 1023)));
        assert_eq!((f.size_in(FULL), g.size_in(FULL)), ((1920, 1080), (1280, 1024)));
        let small = f.size_in(600);
        assert_eq!((small, f.from_desktop(-1919.0, 881.0, small), f.to_desktop(534, 300, small)), ((1067, 600), (534, 300), (-1917, 881)));
    }

    #[test]
    fn every_shape_of_display_gets_as_many_pixels_and_points_map_back() {
        for (w, h, sent) in [(1920, 1080, (1920, 1080)), (2560, 1440, (1920, 1080)), (3840, 2160, (1920, 1080)), (1366, 768, (1366, 768)), (1080, 1920, (1080, 1920)),
            (1440, 2560, (1080, 1920)), (2160, 3840, (1080, 1920)), (3440, 1440, (2226, 932)), (5120, 1440, (2715, 764)), (2880, 1800, (1821, 1138))] {
            // left of and above the primary one, where coordinates are negative
            let f = Frame { x: -(w as i32), y: -300, ..Frame::new(w, h, vec![]) };
            for height in [FULL, 600] {
                let s = f.size_in(height);
                assert!(height != FULL || s == sent, "{w}x{h}: {s:?}");
                assert!(s.0 as f64 * s.1 as f64 <= height as f64 * height as f64 * 16.0 / 9.0 * 1.002, "{w}x{h}: {s:?}");
                let step = (w as f64 / s.0 as f64).ceil() as i32;
                for (x, y) in [(0, 0), (w as i32 / 3, h as i32 / 4), (w as i32 / 2, h as i32 / 2), (w as i32 - 1, h as i32 - 1)] {
                    let (x, y) = (x + f.x, y + f.y);
                    let on = f.from_desktop(x as f32, y as f32, s);
                    let back = f.to_desktop(on.0, on.1, s);
                    assert!((back.0 - x).abs() <= step && (back.1 - y).abs() <= step, "{w}x{h} at {height}: {x},{y} came back as {back:?}");
                }
            }
        }
    }

    #[test]
    fn jpeg_is_fitted_and_points_map_back() {
        let (bytes, w, h) = flat(2560, 1440, 90).jpeg(85, FULL).unwrap();
        assert_eq!((w, h), (1920, 1080));
        let im = image::load_from_memory(&bytes).unwrap();
        assert_eq!((im.width(), im.height()), (1920, 1080));
        assert_eq!(to_native(0, 0, (1920, 1080), (2560, 1440)), (0, 0));
        assert_eq!(to_native(960, 540, (1920, 1080), (2560, 1440)), (1280, 720));
        assert_eq!(to_native(1919, 1079, (1920, 1080), (3840, 2160)), (3839, 2159));
        assert_eq!(to_native(5000, -3, (1920, 1080), (1920, 1080)), (1919, 0));
        assert_eq!(flat(1280, 720, 1).jpeg(85, FULL).unwrap().1, 1280, "never enlarged");
    }

    #[test]
    fn steady_motion_does_not_count_as_a_reaction() {
        let ms = Duration::from_millis;
        let s = Settle { first: ms(150), quiet: ms(80), max: ms(1000) };
        let st = Arc::new(FrameStore::default());
        st.push(flat(640, 480, 200));
        // a level meter in a corner, redrawn every 40 ms
        let meter = |on: bool, menu: bool| {
            let mut f = flat(640, 480, 200);
            paint(&mut f, Rect { x0: 0, y0: 0, x1: 60, y1: 20 }, if on { 0 } else { 100 });
            if menu {
                paint(&mut f, Rect { x0: 300, y0: 200, x1: 500, y1: 400 }, 30);
            }
            f
        };
        let (st2, stop) = (st.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (stop2, menu) = (stop.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let menu2 = menu.clone();
        let h = std::thread::spawn(move || {
            for i in 0.. {
                if stop2.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                st2.push(meter(i % 2 == 0, menu2.load(std::sync::atomic::Ordering::Relaxed)));
                std::thread::sleep(ms(40));
            }
        });
        std::thread::sleep(ms(700));
        let t = Instant::now();
        assert!(!st.settle(t, s, || false), "the meter alone is no reaction");
        assert!(t.elapsed() < ms(220), "and no reason to wait for the cap: {:?}", t.elapsed());
        let (t, before) = (Instant::now(), st.latest().unwrap());
        menu.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(st.settle(t, s, || false), "a menu is");
        assert!(t.elapsed() < ms(300), "{:?}", t.elapsed());
        assert!(st.differs(&before, &st.latest().unwrap(), t));
        let quiet = st.latest().unwrap();
        std::thread::sleep(ms(200));
        assert!(!st.differs(&quiet, &st.latest().unwrap(), Instant::now()));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        h.join().unwrap();
    }

    #[test]
    fn snow_on_the_wallpaper_is_ignored_but_a_window_is_not() {
        let ms = Duration::from_millis;
        let st = FrameStore::default();
        // flakes that never stay in one square long enough to count as restless there
        let snow = |i: i32, window: bool| {
            let mut f = flat(1280, 720, 200);
            for k in 0..12 {
                let (x, y) = ((k * 97 + i * 71) % 1260, (k * 53 + i * 37) % 700);
                paint(&mut f, Rect { x0: x, y0: y, x1: x + 12, y1: y + 12 }, 255);
            }
            if window {
                paint(&mut f, Rect { x0: 200, y0: 100, x1: 700, y1: 500 }, 20);
            }
            f
        };
        for i in 0..20 {
            st.push(snow(i, false));
            std::thread::sleep(ms(40));
        }
        let (t, s) = (Instant::now(), Settle { first: ms(150), quiet: ms(80), max: ms(1000) });
        let before = st.latest().unwrap();
        for i in 20..24 {
            st.push(snow(i, false));
            std::thread::sleep(ms(40));
        }
        assert!(!st.differs(&before, &st.latest().unwrap(), t), "only snow");
        assert!(!st.settle(t, s, || false));
        let t = Instant::now();
        st.push(snow(30, true));
        assert!(st.differs(&before, &st.latest().unwrap(), t), "a window opened");
    }

    #[test]
    fn motion_the_step_uncovered_does_not_hold_us_up() {
        let ms = Duration::from_millis;
        let st = Arc::new(FrameStore::default());
        st.push(flat(320, 240, 200));
        let (t, st2) = (Instant::now(), st.clone());
        let h = std::thread::spawn(move || {
            std::thread::sleep(ms(30));
            // the windows go away and a live wallpaper behind them never stops
            for i in 0..80 {
                let mut f = flat(320, 240, 90);
                paint(&mut f, Rect { x0: 0, y0: 0, x1: 320, y1: 240 }, 60 + (i % 2) as u8 * 100);
                st2.push(f);
                std::thread::sleep(ms(25));
            }
        });
        assert!(st.settle(t, Settle { first: ms(200), quiet: ms(150), max: ms(1500) }, || false), "the screen did react");
        assert!((ms(400)..ms(800)).contains(&t.elapsed()), "{:?}", t.elapsed());
        h.join().unwrap();
    }

    #[test]
    fn a_new_display_needs_only_a_short_look() {
        let ms = Duration::from_millis;
        let st = Arc::new(FrameStore::default());
        st.push(flat(320, 240, 200));
        let (t, st2) = (Instant::now(), st.clone());
        let h = std::thread::spawn(move || {
            std::thread::sleep(ms(30));
            // the window in front is on the second display now, where a clock ticks all the time
            for i in 0..40 {
                let mut f = Frame { x: 320, display: 1, ..flat(320, 240, 90) };
                paint(&mut f, Rect { x0: 0, y0: 0, x1: 300, y1: 200 }, if i % 2 == 0 { 0 } else { 255 });
                st2.push(f);
                std::thread::sleep(ms(25));
            }
        });
        assert!(st.settle(t, Settle { first: ms(200), quiet: ms(80), max: ms(1500) }, || false));
        assert!((ms(400)..ms(700)).contains(&t.elapsed()), "{:?}", t.elapsed());
        let (r, n) = st.moving(ms(200)).unwrap();
        assert_eq!((r.x0, r.y0, r.x1, r.y1), (320, 0, 640, 240));
        assert!(n > 10);
        h.join().unwrap();
    }

    #[test]
    fn a_full_screen_video_leaves_us_blind_but_not_stuck() {
        let ms = Duration::from_millis;
        let st = FrameStore::default();
        for i in 0..25 {
            st.push(flat(320, 240, if i % 2 == 0 { 0 } else { 200 }));
            std::thread::sleep(ms(40));
        }
        let t = Instant::now();
        assert!(st.calm(t).blind);
        assert!(st.settle(t, Settle { first: ms(900), quiet: ms(80), max: ms(2000) }, || false));
        assert!(t.elapsed() < ms(500));
    }

    #[test]
    fn settle_waits_for_reaction_and_quiet() {
        let ms = Duration::from_millis;
        let s = Settle { first: ms(120), quiet: ms(80), max: ms(400) };
        let st = Arc::new(FrameStore::default());
        st.push(flat(64, 64, 0));
        std::thread::sleep(ms(5));
        let t = Instant::now();
        assert!(!st.settle(t, s, || false));
        assert!(t.elapsed() >= ms(120) && t.elapsed() < ms(200));

        let (t, st2) = (Instant::now(), st.clone());
        let h = std::thread::spawn(move || {
            for v in [100, 200] {
                std::thread::sleep(ms(50));
                st2.push(flat(64, 64, v));
            }
        });
        assert!(st.settle(t, s, || false));
        assert!(t.elapsed() >= ms(180) && t.elapsed() < ms(300), "{:?}", t.elapsed());
        h.join().unwrap();

        let (t, st2) = (Instant::now(), st.clone());
        let h = std::thread::spawn(move || {
            for i in 0..14u8 {
                st2.push(flat(64, 64, if i % 2 == 0 { 0 } else { 200 }));
                std::thread::sleep(ms(40));
            }
        });
        assert!(st.settle(t, s, || false));
        assert!(t.elapsed() >= ms(400) && t.elapsed() < ms(480), "never-ending motion hits the cap");
        h.join().unwrap();
    }
}
