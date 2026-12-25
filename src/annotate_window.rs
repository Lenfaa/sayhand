//! Puts the marks of `annotate` on the screen: Direct2D and DirectWrite paint into a picture that a layered window shows.
//! The window lets clicks through and never takes the focus, but unlike the second pointer it is captured,
//! so the model sees what it drew.
use crate::annotate::{Draw, Layer, Measure, P, Painter, Rf, Rgb, brightness};
use crate::overlay::Bar;
use anyhow::Result;
use std::cell::RefCell;
use std::collections::HashMap;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};
use windows_numerics::Vector2;

const FONT: &str = "Microsoft YaHei UI";

fn v(p: P) -> Vector2 {
    Vector2 { x: p.0, y: p.1 }
}

fn rgba(c: Rgb, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.0 as f32 / 255.0, g: c.1 as f32 / 255.0, b: c.2 as f32 / 255.0, a }
}

/// A 32-bit top-down picture with a device context, which Direct2D draws into and the window shows.
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Dib {
    fn new(w: i32, h: i32) -> Result<Self> {
        let head = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() };
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &BITMAPINFO { bmiHeader: head, ..Default::default() }, DIB_RGB_COLORS, &mut bits, None, 0)?;
            SelectObject(dc, bitmap.into());
            Ok(Self { dc, bitmap, bits: bits.cast(), w, h })
        }
    }

    /// Premultiplied BGRA rows of the top left `w` x `h`.
    fn pixels(&self, w: i32, h: i32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h.min(self.h) {
            let row = unsafe { std::slice::from_raw_parts(self.bits.add((y * self.w * 4) as usize), (w.min(self.w) * 4) as usize) };
            out.extend_from_slice(row);
        }
        out
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

/// Direct2D and DirectWrite, drawing into a picture.
pub struct D2 {
    factory: ID2D1Factory,
    dw: IDWriteFactory,
    target: ID2D1DCRenderTarget,
    stroke: ID2D1StrokeStyle,
    formats: RefCell<HashMap<u32, IDWriteTextFormat>>,
    dib: Option<Dib>,
}

impl D2 {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                // one unit is one pixel; marks bring their own display scaling
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = factory.CreateDCRenderTarget(&props)?;
            let round = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            let stroke = factory.CreateStrokeStyle(&round, None)?;
            Ok(Self { factory, dw, target, stroke, formats: RefCell::new(HashMap::new()), dib: None })
        }
    }

    fn format(&self, font: f32) -> Result<IDWriteTextFormat> {
        let key = (font * 10.0).round() as u32;
        if let Some(f) = self.formats.borrow().get(&key) {
            return Ok(f.clone());
        }
        let f = unsafe {
            self.dw.CreateTextFormat(&HSTRING::from(FONT), None, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, font, w!("zh-cn"))?
        };
        self.formats.borrow_mut().insert(key, f.clone());
        Ok(f)
    }

    fn layout(&self, text: &str, font: f32, max_w: f32) -> Result<IDWriteTextLayout> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        Ok(unsafe { self.dw.CreateTextLayout(&wide, &self.format(font)?, max_w.max(1.0), 1e5)? })
    }

    /// Paint `draws` over `area` (whole desktop pixels) into the picture; returns its size in pixels.
    fn render(&mut self, draws: &[Draw], area: Rf) -> Result<(i32, i32)> {
        let (w, h) = (((area[2] - area[0]) as i32).max(1), ((area[3] - area[1]) as i32).max(1));
        if self.dib.as_ref().is_none_or(|d| d.w < w || d.h < h) {
            // room to grow, so a mark that is being drawn does not need a new picture every frame
            let round = |n: i32| (n + 255) / 256 * 256;
            let (cw, ch) = self.dib.as_ref().map_or((0, 0), |d| (d.w, d.h));
            self.dib = Some(Dib::new(round(w).max(cw), round(h).max(ch))?);
        }
        let dib = self.dib.as_ref().expect("made above");
        let t = &self.target;
        unsafe {
            t.BindDC(dib.dc, &RECT { left: 0, top: 0, right: dib.w, bottom: dib.h })?;
            t.BeginDraw();
            t.Clear(Some(&D2D1_COLOR_F::default()));
            t.SetTransform(&windows_numerics::Matrix3x2::translation(-area[0], -area[1]));
            t.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = t.CreateSolidColorBrush(&rgba(Rgb(0, 0, 0), 1.0), None)?;
            for d in draws {
                match d {
                    Draw::Stroke { points, width, color, alpha } if points.len() > 1 => {
                        let path = self.factory.CreatePathGeometry()?;
                        let sink = path.Open()?;
                        sink.BeginFigure(v(points[0]), D2D1_FIGURE_BEGIN_HOLLOW);
                        let rest: Vec<Vector2> = points[1..].iter().map(|&p| v(p)).collect();
                        sink.AddLines(&rest);
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        sink.Close()?;
                        // a soft dark edge keeps the line visible on any background
                        brush.SetColor(&rgba(Rgb(0, 0, 0), 0.22 * alpha));
                        t.DrawGeometry(&path, &brush, width + 2.5, &self.stroke);
                        brush.SetColor(&rgba(*color, *alpha));
                        t.DrawGeometry(&path, &brush, *width, &self.stroke);
                    }
                    Draw::Fill { rect: [x0, y0, x1, y1], ellipse, color, alpha } => {
                        brush.SetColor(&rgba(*color, 0.94 * alpha));
                        if *ellipse {
                            let (rx, ry) = ((x1 - x0) / 2.0, (y1 - y0) / 2.0);
                            t.FillEllipse(&D2D1_ELLIPSE { point: v((x0 + rx, y0 + ry)), radiusX: rx, radiusY: ry }, &brush);
                        } else {
                            t.FillRectangle(&D2D_RECT_F { left: *x0, top: *y0, right: *x1, bottom: *y1 }, &brush);
                        }
                    }
                    Draw::Text { area: [x0, y0, x1, y1], text, font, pad, center, color, plate, alpha } => {
                        if let Some(p) = plate {
                            let radius = (pad.1 * 1.25).min((y1 - y0) / 2.0);
                            brush.SetColor(&rgba(*p, 0.92 * alpha));
                            let rect = D2D_RECT_F { left: *x0, top: *y0, right: *x1, bottom: *y1 };
                            t.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, &brush);
                        }
                        if text.is_empty() {
                            continue;
                        }
                        // the same width it was measured with, so lines break where they will in the end
                        let layout = self.layout(text, *font, x1 - x0 - 2.0 * pad.0 + 1.0)?;
                        if *center {
                            layout.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                        }
                        let at = (x0 + pad.0, y0 + pad.1);
                        if plate.is_none() && !center {
                            // letters right on the screen get an edge, so that they can be read on anything
                            let edge = if brightness(*color) > 110.0 { Rgb(0, 0, 0) } else { Rgb(255, 255, 255) };
                            brush.SetColor(&rgba(edge, 0.5 * alpha));
                            let d = (font / 14.0).max(1.0);
                            for (dx, dy) in [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d), (-d, -d), (d, d), (-d, d), (d, -d)] {
                                t.DrawTextLayout(v((at.0 + dx, at.1 + dy)), &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
                            }
                        }
                        brush.SetColor(&rgba(*color, *alpha));
                        t.DrawTextLayout(v(at), &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
                    }
                    Draw::Stroke { .. } => {}
                }
            }
            t.EndDraw(None, None)?;
        }
        Ok((w, h))
    }

    /// The marks as a picture of their own, for pretend desktops and for looking at them without a screen.
    pub fn layer(&mut self, draws: &[Draw], area: Rf) -> Result<Layer> {
        let area = whole(area);
        let (w, h) = self.render(draws, area)?;
        Ok(Layer { x: area[0] as i32, y: area[1] as i32, w, h, px: self.dib.as_ref().expect("rendered").pixels(w, h) })
    }
}

fn whole(a: Rf) -> Rf {
    [a[0].floor(), a[1].floor(), a[2].ceil(), a[3].ceil()]
}

impl Measure for D2 {
    fn text(&self, text: &str, font: f32, max_w: f32) -> (f32, f32) {
        let mut m = DWRITE_TEXT_METRICS::default();
        match self.layout(text, font, max_w).and_then(|l| unsafe { l.GetMetrics(&mut m) }.map_err(Into::into)) {
            Ok(()) => (m.widthIncludingTrailingWhitespace.min(max_w).ceil(), m.height.ceil()),
            Err(_) => (text.chars().count() as f32 * font, font * 1.4),
        }
    }
}

extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// A layered window, as large as what it shows.
struct Sheet {
    hwnd: HWND,
    shown: bool,
}

impl Sheet {
    fn new() -> Result<Self> {
        unsafe {
            let module = GetModuleHandleW(None)?;
            let class = w!("sayhand ink");
            // registering twice is harmless
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module.into(), lpszClassName: class, ..Default::default() });
            let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            let hwnd = CreateWindowExW(ex, class, w!("sayhand ink"), WS_POPUP, 0, 0, 0, 0, None, None, Some(module.into()), None)?;
            Ok(Self { hwnd, shown: false })
        }
    }

    fn hide(&mut self) {
        if std::mem::take(&mut self.shown) {
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    fn show(&mut self, d2: &mut D2, draws: &[Draw], area: Option<Rf>) -> Result<()> {
        let Some(area) = area.filter(|_| !draws.is_empty()).map(whole) else {
            self.hide();
            return Ok(());
        };
        let (w, h) = d2.render(draws, area)?;
        let dib = d2.dib.as_ref().expect("rendered");
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        let at = POINT { x: area[0] as i32, y: area[1] as i32 };
        unsafe {
            UpdateLayeredWindow(self.hwnd, None, Some(&at), Some(&SIZE { cx: w, cy: h }), Some(dib.dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA)?;
            if !self.shown {
                // just under the second pointer, which stays on top
                let pointer = FindWindowW(w!("sayhand pointer"), None).ok().filter(|h| !h.is_invalid());
                let after = pointer.unwrap_or(HWND_TOPMOST);
                let _ = SetWindowPos(self.hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                self.shown = true;
            }
        }
        Ok(())
    }
}

impl Drop for Sheet {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

/// The marks, and in a window of its own the button that closes a text. The button also lets clicks through as far as Windows
/// is concerned: the mouse hook takes the click before it gets anywhere. It is left out of captures, since the model has no use for it.
pub struct Canvas {
    d2: D2,
    marks: Sheet,
    button: Sheet,
}

impl Canvas {
    pub fn new() -> Result<Self> {
        let (marks, button) = (Sheet::new()?, Sheet::new()?);
        // if this is refused, the model sees a small cross now and then
        let _ = unsafe { SetWindowDisplayAffinity(button.hwnd, WDA_EXCLUDEFROMCAPTURE) };
        Ok(Self { d2: D2::new()?, marks, button })
    }
}

impl Measure for Canvas {
    fn text(&self, text: &str, font: f32, max_w: f32) -> (f32, f32) {
        self.d2.text(text, font, max_w)
    }
}

impl Painter for Canvas {
    fn show(&mut self, draws: &[Draw], area: Option<Rf>) -> Result<()> {
        self.marks.show(&mut self.d2, draws, area)
    }

    fn button(&mut self, draws: &[Draw], area: Option<Rf>) {
        let _ = self.button.show(&mut self.d2, draws, area);
    }

    fn pump(&mut self) {
        let mut m = MSG::default();
        while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&m) };
        }
    }
}

/// How the bar looks with its top left corner at 0, 0: the pieces, its size, and which part of it is the stop button.
fn pill(bar: &Bar, m: &impl Measure) -> (Vec<Draw>, P, Option<Rf>) {
    const STOP: &str = "停止";
    let k = bar.scale;
    let (font, side, s) = (13.0 * k, 14.0 * k, 4.5 * k);
    let ((tw, th), (sw, _)) = (m.text(&bar.text, font, 400.0 * k), m.text(STOP, font, 100.0 * k));
    let h = (th + 12.0 * k).ceil();
    // the text, a thin line, a small square and the word
    let line = side + tw + 12.0 * k;
    let word = line + 12.0 * k + 2.0 * s + 6.0 * k;
    let w = if bar.stop { word + sw + side } else { side + tw + side }.ceil();
    let plate = |r: Rf, color, alpha| Draw::Text { area: r, text: String::new(), font, pad: (0.0, h), center: false, color, plate: Some(color), alpha };
    let text = |x: f32, w: f32, t: &str, color| Draw::Text { area: [x, (h - th) / 2.0, x + w, (h + th) / 2.0], text: t.into(), font, pad: (0.0, 0.0), center: true, color, plate: None, alpha: 1.0 };
    let mut out = vec![
        // a light edge keeps it visible on something dark
        plate([0.0, 0.0, w, h], Rgb(150, 150, 156), 0.5),
        plate([k, k, w - k, h - k], Rgb(40, 42, 48), 1.0),
        text(side, tw, &bar.text, if bar.stop { Rgb(190, 192, 198) } else { Rgb(255, 255, 255) }),
    ];
    if bar.stop {
        let (x, y) = (line + 12.0 * k + s, h / 2.0);
        out.push(Draw::Fill { rect: [line, h * 0.28, line + k.max(1.0), h * 0.72], ellipse: false, color: Rgb(110, 112, 118), alpha: 1.0 });
        out.push(Draw::Fill { rect: [x - s, y - s, x + s, y + s], ellipse: false, color: Rgb(255, 255, 255), alpha: 1.0 });
        out.push(text(word, sw, STOP, Rgb(255, 255, 255)));
    }
    (out, (w, h), bar.stop.then_some([line, 0.0, w, h]))
}

/// The window with the bar at the top of the screen. It is only for the user, so without being left out of captures there is none.
pub struct Pill {
    d2: D2,
    sheet: Sheet,
}

impl Pill {
    pub fn new() -> Result<Self> {
        let sheet = Sheet::new()?;
        unsafe { SetWindowDisplayAffinity(sheet.hwnd, WDA_EXCLUDEFROMCAPTURE)? };
        Ok(Self { d2: D2::new()?, sheet })
    }

    /// Show the bar, or nothing. Returns where its stop button is.
    pub fn put(&mut self, bar: Option<&Bar>) -> Option<[i32; 4]> {
        let Some(bar) = bar else {
            self.sheet.hide();
            return None;
        };
        let (draws, (w, h), stop) = pill(bar, &self.d2);
        let [sx, sy, sw, _] = bar.screen;
        let (x, y) = (sx as f32 + ((sw as f32 - w) / 2.0).round(), sy as f32 + (6.0 * bar.scale).round());
        let shift = |r: Rf| [r[0] + x, r[1] + y, r[2] + x, r[3] + y];
        let draws: Vec<Draw> = draws.into_iter().map(|d| match d {
            Draw::Fill { rect, ellipse, color, alpha } => Draw::Fill { rect: shift(rect), ellipse, color, alpha },
            Draw::Text { area, text, font, pad, center, color, plate, alpha } => Draw::Text { area: shift(area), text, font, pad, center, color, plate, alpha },
            d => d,
        }).collect();
        if self.sheet.show(&mut self.d2, &draws, Some([x, y, x + w, y + h])).is_err() {
            self.sheet.hide();
            return None;
        }
        stop.map(shift).map(|r| [r[0] as i32, r[1] as i32, r[2].ceil() as i32, r[3].ceil() as i32])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotate::{Look, Mark, Scene, Shape, cross, tests::SCREEN, union};
    use std::time::{Duration, Instant};
    use windows::Win32::System::StationsAndDesktops::*;

    #[test]
    fn text_is_measured_and_wraps() {
        let d = D2::new().unwrap();
        let (w1, h1) = d.text("点这里", 18.0, 500.0);
        assert!((40.0..70.0).contains(&w1) && (18.0..34.0).contains(&h1), "{w1} {h1}");
        let (w2, h2) = d.text(&"很长的一句话".repeat(20), 18.0, 300.0);
        assert!(w2 <= 300.0 && h2 > 4.0 * h1, "{w2} {h2}");
    }

    #[test]
    fn marks_are_painted_where_they_are() {
        let now = Instant::now();
        let mut d = D2::new().unwrap();
        let mut sc = Scene::default();
        let t = now + Duration::from_secs(3);
        let put = |sc: &mut Scene, id: &str, s: Shape, text: &str, plate: &str| {
            sc.put(Mark::new(id, s, text, Look::named("auto", plate, "auto"), SCREEN, now), now)
        };
        put(&mut sc, "ring", Shape::Circle([100.0, 100.0, 200.0, 140.0]), "", "auto");
        put(&mut sc, "tip", Shape::Text((40.0, 220.0)), "这里", "auto");
        put(&mut sc, "bare", Shape::Text((240.0, 220.0)), "这里", "none");
        put(&mut sc, "box", Shape::Box([260.0, 20.0, 380.0, 80.0]), "模型", "blue");
        let draws = sc.draws(t, &d);
        let mut under = vec![255u8; 400 * 300 * 4];
        d.layer(&draws, union(&sc.areas(t, &d)).unwrap()).unwrap().onto(&mut under, 400, (0, 0));
        let px = |x: usize, y: usize| &under[(y * 400 + x) * 4..][..4];
        assert_eq!(px(150, 120), &[255, 255, 255, 255], "the inside of the circle is left alone");
        assert_eq!(px(5, 5), &[255, 255, 255, 255]);
        // somewhere left of the box the circle passes in violet
        let row: Vec<&[u8]> = (40..100).map(|x| px(x, 120)).collect();
        assert!(row.iter().any(|p| p[0] > 200 && p[1] < 150), "violet line crosses y=120");
        let p = px(43, 232);
        assert!(p[0] < 90 && p[1] < 90, "dark plate {p:?}");
        assert_eq!(px(243, 232), &[255; 4], "no plate");
        let row: Vec<u8> = (250..290).map(|x| px(x, 240)[0]).collect();
        assert!(row.iter().any(|&v| v < 150) && row.contains(&255), "white letters with a dark edge can be read on white: {row:?}");
        let p = px(265, 70);
        assert!(p[0] > 220 && p[2] < 50, "a blue box: {p:?}");
        // the same spot on a desktop whose corner is elsewhere
        let mut under = vec![255u8; 100 * 50 * 4];
        d.layer(&draws, [0.0, 0.0, 400.0, 300.0]).unwrap().onto(&mut under, 100, (30, 210));
        assert!(under[(22 * 100 + 13) * 4] < 90);
    }

    #[test]
    fn the_closing_button_is_a_cross() {
        let mut d = D2::new().unwrap();
        let r = [10.0, 10.0, 32.0, 32.0];
        for (hot, red) in [(false, false), (true, true)] {
            let mut under = vec![0u8; 42 * 42 * 4];
            d.layer(&cross(r, hot), r).unwrap().onto(&mut under, 42, (0, 0));
            let px = |x: usize, y: usize| &under[(y * 42 + x) * 4..][..4];
            assert!(px(21, 21)[..3].iter().all(|&v| v > 200), "{:?}", px(21, 21));
            assert_eq!(px(21, 15)[2] > 200, red, "red while the mouse is on it: {:?}", px(21, 15));
            assert_eq!(&px(11, 11)[..3], [0; 3], "round");
        }
    }

    fn bar(text: &str, stop: bool, scale: f32) -> Bar {
        Bar { text: text.into(), stop, screen: [0, 0, 1920, 1080], scale }
    }

    #[test]
    fn the_bar_is_small_and_has_a_button_when_there_is_something_to_stop() {
        let mut d = D2::new().unwrap();
        for (text, stop) in [("聆听中", false), ("执行中", true), ("比较三款显卡的价格", true)] {
            let (draws, size, button) = pill(&bar(text, stop, 1.0), &d);
            assert_eq!((button.is_some(), draws.len()), (stop, if stop { 6 } else { 3 }));
            assert!(size.1 < 36.0 && size.0 < 280.0 && button.is_none_or(|b| b[2] <= size.0 && b[3] <= size.1 && b[2] - b[0] > 50.0), "{size:?} {button:?}");
            if let Ok(dir) = std::env::var("SAYHAND_PICTURES") {
                let (draws, size, _) = pill(&bar(text, stop, 2.0), &d);
                let (w, h) = (size.0 as usize + 40, size.1 as usize + 40);
                let mut under = vec![200u8; w * h * 4];
                d.layer(&draws, [0.0, 0.0, size.0, size.1]).unwrap().onto(&mut under, w as i32, (-20, -20));
                under.as_chunks_mut::<4>().0.iter_mut().for_each(|p| *p = [p[2], p[1], p[0], 255]);
                image::save_buffer(format!("{dir}/bar-{}.png", text.chars().count() + stop as usize), &under, w as u32, h as u32, image::ColorType::Rgba8).unwrap();
            }
        }
    }

    /// Runs on a desktop of its own, which is never shown, so nothing appears on the user's screen.
    #[test]
    fn the_bar_stands_at_the_top_lets_clicks_through_and_is_left_out_of_captures() {
        std::thread::spawn(|| unsafe {
            let desk = CreateDesktopW(w!("sayhand-bar-test"), None, None, DESKTOP_CONTROL_FLAGS(0), GENERIC_ALL.0, None).unwrap();
            SetThreadDesktop(desk).unwrap();
            let mut p = Pill::new().unwrap();
            assert_eq!(p.put(Some(&bar("聆听中", false, 1.0))), None);
            assert!(IsWindowVisible(p.sheet.hwnd).as_bool());
            let ex = GetWindowLongW(p.sheet.hwnd, GWL_EXSTYLE) as u32;
            assert!(ex & WS_EX_TRANSPARENT.0 != 0 && ex & WS_EX_NOACTIVATE.0 != 0);
            let mut a = 0;
            GetWindowDisplayAffinity(p.sheet.hwnd, &mut a).unwrap();
            assert_eq!(a, WDA_EXCLUDEFROMCAPTURE.0);
            let b = p.put(Some(&bar("比较三款显卡", true, 1.5))).expect("a stop button");
            let mut r = RECT::default();
            GetWindowRect(p.sheet.hwnd, &mut r).unwrap();
            assert!((r.left + r.right - 1920).abs() <= 2 && r.top == 9 && r.bottom < 60, "in the middle of the upper edge: {r:?}");
            assert!(b[0] > r.left && b[2] <= r.right && b[1] >= r.top && b[3] <= r.bottom, "{r:?} {b:?}");
            // on another screen
            let second = p.put(Some(&Bar { screen: [-1280, 100, 1280, 720], ..bar("执行中", true, 1.0) })).unwrap();
            assert!(second[2] < -500 && second[0] > -700 && second[1] == 106, "{second:?}");
            assert_eq!(p.put(None), None);
            assert!(!IsWindowVisible(p.sheet.hwnd).as_bool());
        })
        .join()
        .unwrap();
    }

    /// Runs on a desktop of its own, which is never shown, so nothing appears on the user's screen.
    #[test]
    fn the_window_lets_clicks_through_and_is_captured() {
        std::thread::spawn(|| unsafe {
            let desk = CreateDesktopW(w!("sayhand-ink-test"), None, None, DESKTOP_CONTROL_FLAGS(0), GENERIC_ALL.0, None).unwrap();
            SetThreadDesktop(desk).unwrap();
            let mut c = Canvas::new().unwrap();
            let now = Instant::now();
            let mut sc = Scene::default();
            sc.put(Mark::new("box", Shape::Box([300.0, 200.0, 500.0, 260.0]), "", Look::default(), SCREEN, now), now);
            let t = now + Duration::from_secs(2);
            let draws = sc.draws(t, &c);
            c.show(&draws, union(&sc.areas(t, &c))).unwrap();
            c.button(&cross([490.0, 190.0, 512.0, 212.0], false), Some([490.0, 190.0, 512.0, 212.0]));
            let affinity = |h: HWND| {
                let mut a = 99;
                GetWindowDisplayAffinity(h, &mut a).unwrap();
                a
            };
            for h in [c.marks.hwnd, c.button.hwnd] {
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                for s in [WS_EX_LAYERED, WS_EX_TRANSPARENT, WS_EX_TOPMOST, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW] {
                    assert_ne!(ex & s.0, 0, "{s:?}");
                }
                assert!(IsWindowVisible(h).as_bool());
            }
            assert_eq!(affinity(c.marks.hwnd), WDA_NONE.0, "the model sees what it drew");
            assert_eq!(affinity(c.button.hwnd), WDA_EXCLUDEFROMCAPTURE.0, "but not the button, which is for the user");
            let mut r = RECT::default();
            GetWindowRect(c.marks.hwnd, &mut r).unwrap();
            assert!(r.left < 300 && r.left > 270 && r.right > 500 && r.right < 530, "{r:?}");
            assert_ne!(WindowFromPoint(POINT { x: 296, y: 230 }), c.marks.hwnd, "clicks go through");
            c.show(&[], None).unwrap();
            assert!(!IsWindowVisible(c.marks.hwnd).as_bool() && IsWindowVisible(c.button.hwnd).as_bool());
            c.button(&[], None);
            assert!(!IsWindowVisible(c.button.hwnd).as_bool());
        })
        .join()
        .unwrap();
    }
}
