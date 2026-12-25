//! `annotate-demo`: the marks drawn on a made-up page, on the screen or into pictures. No model, no network.
use crate::input_hook::{self, GuardEv};
use crate::annotate::{self, Cmd, Draw, Effect, Ink, Look, P, Place, Scene, Shape, Stay};
use crate::annotate_window::{Canvas, D2};
use crate::keys::Combo;
use crate::overlay::{Overlay, Tip};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

/// The script is written for a 1920 x 1080 picture of a price list (testdata/sim/prices_down.png).
const STAGE: (f32, f32) = (1920.0, 1080.0);
const LENGTH: f32 = 22.0;

/// Where the stage is on the screen, and how large.
struct Stage {
    origin: P,
    /// Screen pixels per stage pixel.
    k: f32,
    place: Place,
}

enum Cue {
    Do(Cmd),
    /// The user's mouse goes here. On a real screen that is up to the user.
    Mouse(P),
}

fn script(st: &Stage) -> Vec<(f32, Cue)> {
    let p = |x: f32, y: f32| (st.origin.0 + x * st.k, st.origin.1 + y * st.k);
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
        let (a, b) = (p(x0, y0), p(x1, y1));
        [a.0, a.1, b.0, b.1]
    };
    let put = |id: &str, shape: Shape, text: &str, look: (&str, &str, &str)| {
        let look = Look::named(look.0, look.1, look.2);
        Cue::Do(Cmd::Put { id: id.into(), shape, text: text.into(), look, stay: Stay::Keep, answer: false, with: None, place: st.place })
    };
    let restyle = |id: &str, c: &str, p: &str, s: &str| Cue::Do(Cmd::Restyle { which: id.into(), look: Look::named(c, p, s) });
    let auto = ("auto", "auto", "auto");
    // a line that arrives in pieces, as the model writes it
    let wave: Vec<P> = [(132.0, 494.0), (152.0, 497.0), (172.0, 493.0), (192.0, 497.0), (214.0, 493.0)].map(|(x, y)| p(x, y)).into();
    let tip = Cmd::Put {
        id: "tip".into(),
        shape: Shape::Text(p(1180.0, 640.0)),
        text: "最便宜：每张图 0.004 元".into(),
        look: Look::default(),
        stay: Stay::Keep,
        answer: false,
        with: Some("price".into()),
        place: st.place,
    };
    let answer = "飞白 Lite 最便宜，每张图 0.004 元。\n画质一般；想要好一点可以选星砂，0.06 元。";
    vec![
        (0.0, put("price", Shape::Circle(r(648.0, 456.0, 716.0, 488.0)), "", auto)),
        (0.7, put("name", Shape::Line(wave[..2].to_vec()), "", auto)),
        (0.75, put("name", Shape::Line(wave[..4].to_vec()), "", auto)),
        (0.8, put("name", Shape::Line(wave), "", auto)),
        (1.1, put("arrow", Shape::Arrow(p(1170.0, 640.0), p(745.0, 490.0)), "", auto)),
        (1.5, Cue::Do(tip)),
        (2.6, put("cheap2", Shape::Box(r(124.0, 382.0, 1016.0, 436.0)), "", ("orange", "auto", "auto"))),
        (3.3, put("r1", Shape::Text(p(1300.0, 96.0)), answer, auto)),
        // a line of the answer is rewritten while the other one stays
        (5.6, Cue::Do(Cmd::Line { id: "r1".into(), n: 2, text: "要更好的画质：山海 1.5，每张 0.09 元。".into() })),
        (7.2, restyle("price", "red", "auto", "auto")),
        (7.4, restyle("r1", "auto", "blue", "large")),
        // the second pointer carries the text to a better place
        (8.4, Cue::Do(Cmd::Move { id: "tip".into(), corner: p(1180.0, 800.0) })),
        (9.8, Cue::Do(Cmd::Erase { which: "cheap2".into() })),
        (10.0, put("bare", Shape::Text(p(1180.0, 420.0)), "没有底板的字", ("orange", "none", "huge"))),
        // the mouse on a text shows the cross; pressing it closes that text and what belongs to it
        (11.2, Cue::Mouse(p(1220.0, 815.0))),
        (12.2, Cue::Do(Cmd::Close { id: "tip".into() })),
        (12.3, Cue::Mouse(p(20.0, 1000.0))),
        (13.4, Cue::Do(Cmd::Erase { which: "all".into() })),
        // "帮我把模型和 harness 的关系画出来"
        (13.8, put("bg", Shape::Box(r(1060.0, 180.0, 1840.0, 760.0)), "", ("gray", "white", "auto"))),
        (14.5, put("b1", Shape::Box(r(1120.0, 260.0, 1360.0, 350.0)), "模型\n只会想和说", auto)),
        (15.1, put("b2", Shape::Box(r(1546.0, 266.0, 1782.0, 352.0)), "Harness\n替它看、替它做", ("auto", "blue", "auto"))),
        (15.7, put("b3", Shape::Box(r(1540.0, 560.0, 1780.0, 650.0)), "屏幕、鼠标、文件", ("auto", "green", "auto"))),
        (16.3, put("a1", Shape::Arrow(p(1240.0, 300.0), p(1660.0, 312.0)), "下一步", auto)),
        (16.8, put("a2", Shape::Arrow(p(1664.0, 300.0), p(1660.0, 600.0)), "动手", auto)),
        (17.3, put("a3", Shape::Arrow(p(1540.0, 610.0), p(1240.0, 350.0)), "新的截图", auto)),
        (18.4, Cue::Do(Cmd::Move { id: "b3".into(), corner: p(1540.0, 630.0) })),
        (20.0, Cue::Do(Cmd::Fade { after: Duration::from_millis(1200) })),
    ]
}

/// Frames of the script over the price list, as PNG files in `dir`.
pub fn pictures(dir: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let page = image::open("testdata/sim/prices_down.png").context("缺少 testdata/sim/prices_down.png，请在仓库根目录运行")?.to_rgba8();
    let (w, h) = page.dimensions();
    let place = Place { bounds: [0.0, 0.0, w as f32, h as f32], scale: 1.0 };
    let st = Stage { origin: (0.0, 0.0), k: w as f32 / STAGE.0, place };
    let mut d2 = D2::new()?;
    let (mut sc, t0) = (Scene::default(), Instant::now());
    let mut cues = script(&st).into_iter().peekable();
    let (mut mouse, mut moved, mut tip) = ((0.0, 0.0), false, (960.0, 540.0));
    let times = [
        0.15, 0.3, 0.9, 1.4, 1.9, 2.5, 3.0, 3.6, 4.6, 5.72, 5.9, 6.8, 8.0, 8.8, 9.1, 9.7, 10.9, 11.6, 12.3, 13.0, 14.3, 15.0, 16.5, 18.2, 18.8, 19.8, 21.6,
    ];
    for (n, t) in times.iter().enumerate() {
        let now = t0 + Duration::from_secs_f32(*t);
        while let Some((at, c)) = cues.next_if(|(at, _)| at <= t) {
            match c {
                Cue::Do(c) => drop(annotate::apply(&mut sc, c, Some(tip), t0 + Duration::from_secs_f32(at), &d2)),
                Cue::Mouse(p) => (mouse, moved) = (p, true),
            }
        }
        sc.hover(mouse, std::mem::take(&mut moved), now, &d2);
        let mut draws = sc.draws(now, &d2);
        // on a real screen the next two are windows of their own
        if let Some((_, r)) = sc.button(now, &d2) {
            draws.extend(annotate::cross(r, false));
        }
        if let Some(p) = sc.tip(now) {
            tip = p;
            let r = [p.0 - 7.0, p.1 - 7.0, p.0 + 7.0, p.1 + 7.0];
            draws.push(Draw::Fill { rect: r, ellipse: true, color: annotate::Rgb(255, 0, 200), alpha: 1.0 });
        }
        // RGBA to BGRA and back around the drawing
        let mut px: Vec<u8> = page.as_raw().chunks(4).flat_map(|c| [c[2], c[1], c[0], 255]).collect();
        d2.layer(&draws, place.bounds)?.onto(&mut px, w as i32, (0, 0));
        let rgba: Vec<u8> = px.chunks(4).flat_map(|c| [c[2], c[1], c[0], 255]).collect();
        let path = format!("{dir}/{n:02}-{t:.2}s.png");
        image::save_buffer(&path, &rgba, w, h, image::ColorType::Rgba8)?;
        println!("{path}");
    }
    Ok(())
}

/// The script on the primary display. The mouse works as usual, except on the small cross of a text.
pub fn on_screen() -> Result<()> {
    let all = crate::displays::list();
    let d = all.iter().find(|d| d.primary).or(all.first()).context("未找到显示器")?;
    let k = d.w as f32 / STAGE.0;
    let bounds = [d.x as f32, d.y as f32, (d.x + d.w as i32) as f32, (d.y + d.h as i32) as f32];
    let place = Place { bounds, scale: d.scale as f32 / 100.0 };
    let st = Stage { origin: (d.x as f32, d.y as f32 + (d.h as f32 - STAGE.1 * k) / 2.0), k, place };
    let ink = Ink::start(|| Ok(Box::new(Canvas::new()?) as Box<dyn annotate::Painter>), |_| (), Tip::new(Overlay::start(Default::default(), 20, Duration::from_secs(4))?, Duration::from_secs(4)))?;
    let keys = crate::config::Hotkeys::default();
    let core = input_hook::Core::new(Combo::parse(&keys.toggle)?, Combo::parse(&keys.confirm)?, Default::default(), ink.watch.clone(), Default::default());
    let (tx, rx) = std::sync::mpsc::channel();
    input_hook::start(core, Default::default(), move |g| drop(tx.send(g)))?;
    println!("标注演示，约 21 秒，连按两次 Esc 结束。标注位置对应一张示例图片，与屏幕内容无关。");
    let t0 = Instant::now();
    let mut cues = script(&st).into_iter().peekable();
    while t0.elapsed().as_secs_f32() < LENGTH {
        let t = t0.elapsed().as_secs_f32();
        while let Some((_, c)) = cues.next_if(|(at, _)| *at <= t) {
            if let Cue::Do(c) = c {
                ink.run(c);
            }
        }
        while let Ok(g) = rx.try_recv() {
            match g {
                GuardEv::Close(id) => {
                    if ink.run(Cmd::Close { id }) == Effect::Changed {
                        println!("已关闭一条标注");
                    }
                }
                GuardEv::Stop => {
                    ink.run(Cmd::Erase { which: annotate::Which::All });
                    println!("已清除");
                    std::thread::sleep(Duration::from_millis(400));
                    return Ok(());
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotate::{Unseen, tests::SCREEN};

    #[test]
    fn every_command_of_the_script_finds_its_mark() {
        let st = Stage { origin: (0.0, 0.0), k: 1.0, place: SCREEN };
        let (mut sc, t0) = (Scene::default(), Instant::now());
        for (at, c) in script(&st) {
            let now = t0 + Duration::from_secs_f32(at);
            match c {
                Cue::Do(Cmd::Fade { after }) => sc.fade_at(now + after, now),
                Cue::Do(c) => assert_eq!(annotate::apply(&mut sc, c, None, now, &Unseen), Effect::Changed, "at {at}"),
                Cue::Mouse(p) => {
                    sc.hover(p, true, now, &Unseen);
                    assert!(at > 12.0 || sc.button(now, &Unseen).is_some(), "the mouse is on the text");
                }
            }
        }
        assert!(sc.draws(t0 + Duration::from_secs_f32(LENGTH), &Unseen).is_empty(), "gone at the end");
    }
}
