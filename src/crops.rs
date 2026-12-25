//! What DeepSeek gets to see. Its servers make every picture smaller until it fits in, so a bigger one shows no more: to show small things
//! clearly, a part of the screen has to be sent as a picture of its own. Where to press is always said in pixels of the whole screen.
use crate::frame::{Frame, encode};
use anyhow::Result;

/// From the calculator in DeepSeek's documentation (docs "Token Usage"): a picture is laid out in cells of 42x42 pixels and is made
/// smaller until `rows * (columns + 1) + 2` is at most 1024. Sides that are no multiple of 14 are stretched to one.
const CELL: f64 = 42.0;
const GRAIN: f64 = 14.0;
const MOST: u32 = 1024;
/// Nothing gets clearer by enlarging it more than this.
const ZOOM: f64 = 3.0;
/// The least there is to see of the screen around something that is enlarged, in pixels at 100 % scaling: without it one cannot tell what it is.
const AROUND: (f64, f64) = (400.0, 300.0);
const LEAST: (f64, f64) = (240.0, 180.0);
/// So much of the screen is on both halves, so that nothing in the middle is cut in two.
const OVERLAP: f64 = 0.06;
/// The halves have to show things so much larger than the whole picture does, or they are not worth sending.
const WORTH: f64 = 1.25;

/// The largest size in which a picture of this shape arrives as it was sent, at most `zoom` times as large as it is.
pub fn kept(w: u32, h: u32, zoom: f64) -> (u32, u32) {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    let fits = |columns: u32| (columns as f64 * CELL / w).min(((MOST - 2) / (columns + 1)) as f64 * CELL / h);
    let k = (1..MOST / 2).map(fits).fold(0.0, f64::max).min(zoom);
    let side = |n: f64| ((n * k / GRAIN + 1e-6).floor().max(1.0) * GRAIN) as u32;
    (side(w), side(h))
}

/// One more picture that goes along with the whole screen, for this one question.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// The part of the screen: left, top, right, bottom in its own pixels.
    pub area: [u32; 4],
    /// The size of the picture that shows it.
    pub size: (u32, u32),
    /// Where to draw the ring, in pixels of the screen.
    pub ring: Option<(i32, i32)>,
    pub text: String,
    /// Nobody asked for it: it goes along with this question only, and is left out when the conversation is told again.
    pub once: bool,
}

/// The screen and the picture that shows all of it.
#[derive(Clone, Copy)]
pub struct Whole {
    pub screen: (u32, u32),
    pub sent: (u32, u32),
    /// Display scaling, 1.0 at 100 %.
    pub scale: f64,
}

impl Whole {
    /// Pixels of the picture for one of the screen.
    fn k(&self) -> (f64, f64) {
        (self.sent.0 as f64 / self.screen.0 as f64, self.sent.1 as f64 / self.screen.1 as f64)
    }

    fn view(&self, area: [u32; 4], ring: Option<(i32, i32)>, what: &str) -> View {
        let (w, h) = (area[2] - area[0], area[3] - area[1]);
        let (size, k) = (kept(w, h, ZOOM), self.k());
        let on = |v: u32, k: f64| (v as f64 * k).round() as i32;
        let (x, y) = (on(area[0], k.0), on(area[1], k.1));
        // for one pixel of this picture, so many of the whole one
        let (a, b) = (w as f64 * k.0 / size.0 as f64, h as f64 * k.1 / size.1 as f64);
        let text = format!(
            "{what} It shows ({x}, {y}) to ({}, {}) of the whole screen below: the point (u, v) on it is ({x} + {a:.3} u, {y} + {b:.3} v) there. x and y in your answer always count on the whole screen. {}x{} pixels:",
            on(area[2], k.0), on(area[3], k.1), size.0, size.1
        );
        View { area, size, ring, text, once: true }
    }

    /// This much around a point, or as much as there is; at the edge it is moved so that it stays on the screen.
    fn around(&self, at: (f64, f64), size: (f64, f64)) -> [u32; 4] {
        let side = |at: f64, size: f64, all: u32| {
            let size = size.min(all as f64).round();
            let from = (at - size / 2.0).round().clamp(0.0, all as f64 - size);
            (from as u32, (from + size) as u32)
        };
        let (x, y) = (side(at.0, size.0, self.screen.0), side(at.1, size.1, self.screen.1));
        [x.0, y.0, x.1, y.1]
    }

    /// What the model wants to see enlarged: two corners on the whole picture.
    pub fn closer(&self, c: [i32; 4]) -> View {
        let k = self.k();
        let on = |v: i32, k: f64, all: u32| (v as f64 / k).clamp(0.0, all as f64);
        let (x0, x1) = (on(c[0].min(c[2]), k.0, self.screen.0), on(c[0].max(c[2]), k.0, self.screen.0));
        let (y0, y1) = (on(c[1].min(c[3]), k.1, self.screen.1), on(c[1].max(c[3]), k.1, self.screen.1));
        let size = ((x1 - x0).max(LEAST.0 * self.scale), (y1 - y0).max(LEAST.1 * self.scale));
        let view = self.view(self.around(((x0 + x1) / 2.0, (y0 + y1) / 2.0), size), None, "The part of the screen you wanted to see, enlarged.");
        View { once: false, ..view }
    }

    /// Where the last press was. Whether it did anything is not for us to say.
    pub fn pressed(&self, at: (i32, i32)) -> View {
        let (k, size) = (self.k(), (AROUND.0 * self.scale, AROUND.1 * self.scale));
        let there = ((at.0 as f64 * k.0).round(), (at.1 as f64 * k.1).round());
        let what = format!("The place of your last press, enlarged, as it looks now. The middle of the red ring is the very point you pressed, ({}, {}). Whether it did what you wanted is for you to see.", there.0, there.1);
        self.view(self.around((at.0 as f64, at.1 as f64), size), Some(at), &what)
    }

    /// The screen in two halves that overlap: side by side, or one above the other if it stands upright. None if they would show hardly
    /// more, as on a small screen, which arrives with all its pixels anyway.
    pub fn halves(&self) -> Vec<View> {
        let (w, h) = self.screen;
        let cut = |n: u32| ((n as f64 * (0.5 - OVERLAP / 2.0)) as u32, (n as f64 * (0.5 + OVERLAP / 2.0)).ceil() as u32);
        let parts = if w >= h {
            let (a, b) = cut(w);
            [([0, 0, b, h], "left"), ([a, 0, w, h], "right")]
        } else {
            let (a, b) = cut(h);
            [([0, 0, w, b], "upper"), ([0, a, w, h], "lower")]
        };
        let views = parts.map(|(area, name)| self.view(area, None, &format!("The {name} part of the same screen, larger, for reading.")));
        let gain = (views[0].size.0 as f64 / (views[0].area[2] - views[0].area[0]) as f64).min(1.0) / self.k().0;
        if gain < WORTH { vec![] } else { views.into() }
    }
}

impl View {
    pub fn jpeg(&self, f: &Frame, quality: u8) -> Result<Vec<u8>> {
        let mut px = f.part(self.area, self.size)?;
        if let Some(at) = self.ring {
            let k = |i: usize, size: u32| size as f64 / (self.area[i + 2] - self.area[i]) as f64;
            let middle = ((at.0 as f64 + 0.5 - self.area[0] as f64) * k(0, self.size.0), (at.1 as f64 + 0.5 - self.area[1] as f64) * k(1, self.size.1));
            ring(&mut px, self.size, middle);
        }
        encode(&px, self.size, quality)
    }
}

/// A red ring with a white edge and four short lines that point at its middle, which stays free: what was pressed has to be seen.
fn ring(px: &mut [u8], (w, h): (u32, u32), (cx, cy): (f64, f64)) {
    const R: f64 = 20.0;
    let reach = (R + 16.0) as i32;
    for y in (cy as i32 - reach).max(0)..(cy as i32 + reach + 1).min(h as i32) {
        for x in (cx as i32 - reach).max(0)..(cx as i32 + reach + 1).min(w as i32) {
            let (dx, dy) = ((x as f64 + 0.5 - cx).abs(), (y as f64 + 0.5 - cy).abs());
            let line = |along: f64, across: f64| if (R..R + 12.0).contains(&along) { across } else { f64::MAX };
            let off = ((dx.hypot(dy) - R).abs()).min(line(dx, dy)).min(line(dy, dx));
            let color = if off <= 2.0 { [0, 0, 230] } else if off <= 4.0 { [255, 255, 255] } else { continue };
            let i = (y as usize * w as usize + x as usize) * 4;
            px[i..i + 3].copy_from_slice(&color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The calculator of the documentation, for comparison: the size a picture has for the model, and its tokens.
    fn arrives(w: u32, h: u32) -> (u32, u32, u32) {
        let (mut w, mut h) = (w as f64, h as f64);
        if w * h < 295_936.0 {
            let k = (295_936.0 / (w * h)).sqrt();
            (w, h) = ((w * k).trunc(), (h * k).trunc());
        }
        let tokens = |w: f64, h: f64| {
            let cells = |n: f64| ((n / GRAIN).floor() / 3.0).ceil();
            cells(h) * (cells(w) + 1.0) + 2.0
        };
        let (a, b) = ((w / GRAIN).ceil() * GRAIN, (h / GRAIN).ceil() * GRAIN);
        if tokens(a, b) <= 1024.0 {
            return (a as u32, b as u32, tokens(a, b) as u32);
        }
        let n = h / w;
        let columns = (1022.0 / n + 0.25).sqrt() - 0.5;
        let k = (columns.floor() * CELL / w).min((columns * n).floor() * CELL / h);
        let (a, b) = ((w * k / GRAIN).floor() * GRAIN, (h * k / GRAIN).floor() * GRAIN);
        (a as u32, b as u32, tokens(a, b) as u32)
    }

    #[test]
    fn what_we_send_is_what_it_sees() {
        // what the calculator on their page says about a picture of 1920x1080, and about a screen of 2560x1440 as it is
        assert_eq!((arrives(1920, 1080), arrives(2560, 1440).2), ((1708, 966, 968), 968));
        assert_eq!(kept(2560, 1440, 1.0), (1722, 966));
        for (w, h) in [(2560, 1440), (1920, 1080), (3840, 2160), (1440, 2560), (1920, 1200), (3440, 1440), (1366, 768), (1357, 1440), (400, 300), (2560, 180), (300, 1400)] {
            for zoom in [1.0, ZOOM] {
                let (a, b) = kept(w, h, zoom);
                assert!(a as f64 <= w as f64 * zoom && b as f64 <= h as f64 * zoom, "{w}x{h}: {a}x{b}");
                let there = arrives(a, b);
                if a * b >= 295_936 {
                    assert_eq!((there.0, there.1), (a, b), "{w}x{h} at most {zoom} times");
                }
                assert!(there.2 <= 1024);
                assert!((a as f64 / b as f64 / (w as f64 / h as f64) - 1.0).abs() < 0.08, "{w}x{h}: {a}x{b} is another shape");
            }
        }
    }

    const DESK: Whole = Whole { screen: (2560, 1440), sent: (1722, 966), scale: 1.0 };

    /// Work out the point on the whole picture the way the text tells the model to.
    fn told(v: &View, (u, n): (f64, f64)) -> (f64, f64) {
        let sum = v.text.split(" on it is (").nth(1).unwrap().split(") there").next().unwrap();
        let axis = |s: &str| {
            let (from, k) = s.split_once(" + ").unwrap();
            (from.parse::<f64>().unwrap(), k.split(' ').next().unwrap().parse::<f64>().unwrap())
        };
        let (x, y) = sum.split_once(", ").unwrap();
        (axis(x).0 + axis(x).1 * u, axis(y).0 + axis(y).1 * n)
    }

    #[test]
    fn a_point_on_a_part_is_found_on_the_whole_screen() {
        let mut views = DESK.halves();
        assert_eq!(views.len(), 2);
        views.extend([DESK.closer([700, 340, 900, 700]), DESK.closer([0, 0, 1722, 30]), DESK.closer([1700, 960, 1722, 966]), DESK.pressed((951, 871)), DESK.pressed((2, 1438))]);
        for v in &views {
            let [x0, y0, x1, y1] = v.area;
            assert!(x0 < x1 && y0 < y1 && x1 <= 2560 && y1 <= 1440, "{v:?}");
            // corners and middle: from the part by the words of the text to the whole picture, and from there to the screen as a click goes
            for (a, b) in [(0.02, 0.02), (0.5, 0.5), (0.98, 0.97)] {
                let real = (x0 as f64 + (x1 - x0) as f64 * a, y0 as f64 + (y1 - y0) as f64 * b);
                let on = told(v, (v.size.0 as f64 * a, v.size.1 as f64 * b));
                let click = crate::frame::to_native(on.0.round() as i32, on.1.round() as i32, DESK.sent, DESK.screen);
                assert!((click.0 as f64 - real.0).abs() <= 2.5 && (click.1 as f64 - real.1).abs() <= 2.5, "{real:?} became {click:?}: {}", v.text);
            }
        }
    }

    #[test]
    fn nothing_in_the_middle_is_cut_in_two() {
        let v = DESK.halves();
        assert!(v[0].area[2] - v[1].area[0] >= 150, "{:?} {:?}", v[0].area, v[1].area);
        assert_eq!((v[0].area[0], v[1].area[2], v[0].area[1], v[1].area[3]), (0, 2560, 0, 1440));
        assert!(v[0].text.contains("left part") && v[1].text.contains("right part") && v[0].text.contains("(0, 0) to"), "{}", v[0].text);
        // they show things much larger than the whole picture does, or they are not sent
        assert!(v[0].size.0 as f64 / v[0].area[2] as f64 > 0.9);
        let small = Whole { screen: (1366, 768), sent: kept(1366, 768, 1.0), scale: 1.0 };
        assert!(small.halves().is_empty());
        let upright = Whole { screen: (1440, 2560), sent: kept(1440, 2560, 1.0), scale: 1.0 };
        assert!(upright.halves()[0].text.contains("upper part"));
    }

    #[test]
    fn the_ring_is_around_the_very_point() {
        let mut f = Frame::new(2560, 1440, vec![128; 2560 * 1440 * 4]);
        // one dark dot where it was pressed
        for (x, y) in [(951, 871), (952, 871), (951, 872), (952, 872)] {
            let i = (y * 2560 + x) * 4;
            f.bgra[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        let v = DESK.pressed((951, 871));
        assert!(v.text.contains("(640, 584)") && !v.text.contains("miss"), "{}", v.text);
        let im = image::load_from_memory(&v.jpeg(&f, 95).unwrap()).unwrap().into_rgb8();
        assert_eq!((im.width(), im.height()), v.size);
        let mean = |hit: &dyn Fn(&image::Rgb<u8>) -> bool| {
            let p: Vec<_> = im.enumerate_pixels().filter(|(_, _, c)| hit(c)).map(|(x, y, _)| (x as f64, y as f64)).collect();
            assert!(!p.is_empty());
            (p.iter().map(|p| p.0).sum::<f64>() / p.len() as f64, p.iter().map(|p| p.1).sum::<f64>() / p.len() as f64)
        };
        let (dot, red) = (mean(&|c| c.0.iter().all(|&v| v < 40)), mean(&|c| c.0[0] > 180 && c.0[1] < 90));
        assert!((dot.0 - red.0).abs() < 3.0 && (dot.1 - red.1).abs() < 3.0, "{dot:?} {red:?}");
    }
}
