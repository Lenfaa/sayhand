//! Continuous capture of the display being looked at, through DXGI desktop duplication. Frames only go to the local FrameStore.
use crate::frame::{Frame, FrameStore};
use crate::displays::{Display, View};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::Interface;

struct Duplicator {
    at: Display,
    index: usize,
    turn: DXGI_MODE_ROTATION,
    /// Nothing delivered yet: the first picture is taken even if Windows reports no new content.
    fresh: bool,
    ctx: ID3D11DeviceContext,
    dev: ID3D11Device,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

/// The output that covers exactly this display.
fn output(d: &Display) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            for o in 0.. {
                let Ok(out) = adapter.EnumOutputs(o) else { break };
                let r = out.GetDesc()?.DesktopCoordinates;
                if (r.left, r.top, r.right - r.left, r.bottom - r.top) == (d.x, d.y, d.w as i32, d.h as i32) {
                    return Ok((adapter, out.cast()?));
                }
            }
        }
    }
    bail!("未找到显示器 {}x{}（{}, {}）", d.w, d.h, d.x, d.y)
}

/// One picture through GDI, for a display that has not delivered anything through duplication yet.
fn gdi(d: &Display, index: usize) -> Option<Frame> {
    let (w, h) = (d.w as i32, d.h as i32);
    unsafe {
        let src = GetDC(None);
        let mem = CreateCompatibleDC(Some(src));
        let head = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &BITMAPINFO { bmiHeader: head, ..Default::default() }, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        let mut out = None;
        if let Some(bmp) = bmp {
            let old = SelectObject(mem, bmp.into());
            if BitBlt(mem, 0, 0, w, h, Some(src), d.x, d.y, SRCCOPY | CAPTUREBLT).is_ok() {
                let bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
                out = Some(Frame { x: d.x, y: d.y, display: index, ..Frame::new(d.w, d.h, bgra) });
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(mem);
        ReleaseDC(None, src);
        out
    }
}

/// Duplication delivers the picture of a turned display the way the panel is built, which is on its side or upside down.
/// Returns it as the user sees it, and its size.
fn upright(px: Vec<u8>, w: u32, h: u32, turn: DXGI_MODE_ROTATION) -> (Vec<u8>, u32, u32) {
    let (a, b) = (w as usize, h as usize);
    // which of the delivered pixels belongs at (x, y)
    let from: &dyn Fn(usize, usize) -> usize = match turn {
        DXGI_MODE_ROTATION_ROTATE90 => &|x, y| (b - 1 - x) * a + y,
        DXGI_MODE_ROTATION_ROTATE180 => &|x, y| (b - 1 - y) * a + a - 1 - x,
        DXGI_MODE_ROTATION_ROTATE270 => &|x, y| x * a + a - 1 - y,
        _ => return (px, w, h),
    };
    let (w, h) = if turn == DXGI_MODE_ROTATION_ROTATE180 { (w, h) } else { (h, w) };
    let src = px.as_chunks::<4>().0;
    let mut out = vec![0u8; px.len()];
    let dst = out.as_chunks_mut::<4>().0;
    // in small squares: a whole row would go through all of the memory
    const SIDE: usize = 32;
    let (cols, rows) = (w as usize, h as usize);
    for (y0, x0) in (0..rows).step_by(SIDE).flat_map(|y| (0..cols).step_by(SIDE).map(move |x| (y, x))) {
        for y in y0..(y0 + SIDE).min(rows) {
            for x in x0..(x0 + SIDE).min(cols) {
                dst[y * cols + x] = src[from(x, y)];
            }
        }
    }
    (out, w, h)
}

impl Duplicator {
    fn new(at: Display, index: usize) -> Result<Self> {
        let (adapter, output) = output(&at)?;
        let (mut dev, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev: ID3D11Device = dev.context("D3D11 设备创建失败")?;
            let dup = output.DuplicateOutput(&dev).context("桌面复制不可用")?;
            Ok(Self { at, index, turn: dup.GetDesc().Rotation, fresh: true, ctx: ctx.context("D3D11 上下文创建失败")?, dev, dup, staging: None })
        }
    }

    /// Ok(None) means the picture did not change.
    fn next(&mut self, wait: Duration) -> windows::core::Result<Option<Frame>> {
        unsafe {
            let (mut info, mut res) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
            match self.dup.AcquireNextFrame(wait.as_millis() as u32, &mut info, &mut res) {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                r => r?,
            }
            // LastPresentTime == 0: only the pointer moved
            let frame = if info.LastPresentTime != 0 || self.fresh { res.map(|r| self.read(&r.cast()?)).transpose() } else { Ok(None) };
            self.fresh &= !matches!(frame, Ok(Some(_)));
            self.dup.ReleaseFrame()?;
            frame
        }
    }

    unsafe fn read(&mut self, tex: &ID3D11Texture2D) -> windows::core::Result<Frame> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            if self.staging.as_ref().is_none_or(|s| (s.1, s.2) != (d.Width, d.Height)) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..d
                };
                let mut t = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut t))?;
                self.staging = t.map(|t| (t, d.Width, d.Height));
            }
            let Some((st, w, h)) = &self.staging else { unreachable!() };
            self.ctx.CopyResource(st, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let row = *w as usize * 4;
            let mut bgra = vec![0u8; row * *h as usize];
            for (y, line) in bgra.chunks_exact_mut(row).enumerate() {
                let src = (m.pData as *const u8).add(y * m.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, line.as_mut_ptr(), row);
            }
            self.ctx.Unmap(st, 0);
            let (bgra, w, h) = upright(bgra, *w, *h, self.turn);
            Ok(Frame { x: self.at.x, y: self.at.y, display: self.index, ..Frame::new(w, h, bgra) })
        }
    }
}

/// Capture runs only while this exists.
pub struct Capture(Arc<AtomicBool>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// How often Windows is asked which displays there are.
const LIST_AGAIN: Duration = Duration::from_secs(1);

/// Captures the display the view wants, and moves the view along with the window in front.
pub fn start(store: Arc<FrameStore>, fps: u32, view: Arc<View>) -> Capture {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    std::thread::spawn(move || {
        let gap = Duration::from_millis(1000 / fps.clamp(5, 60) as u64);
        let mut told = false;
        let renew = || {
            let new = view.renew(crate::displays::list());
            if new {
                crate::say!("显示器已变化：{}", view.displays().iter().map(|d| format!("{}x{} {}%", d.w, d.h, d.scale)).collect::<Vec<_>>().join("、"));
            }
            new
        };
        'open: while !s.load(Ordering::Relaxed) {
            renew();
            let (fg, on) = crate::displays::front(&view.displays());
            view.follow(fg, on);
            let want = view.want();
            let mut d = match Duplicator::new(view.displays()[want], want) {
                Ok(d) => d,
                Err(e) => {
                    // the secure desktop (UAC, lock screen) refuses capture for a while
                    if !std::mem::replace(&mut told, true) {
                        crate::say!("截屏不可用：{e:#}");
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };
            told = false;
            let opened = Instant::now();
            let mut listed = opened;
            while !s.load(Ordering::Relaxed) {
                if listed.elapsed() > LIST_AGAIN {
                    listed = Instant::now();
                    if renew() {
                        continue 'open;
                    }
                }
                let (fg, on) = crate::displays::front(&view.displays());
                if view.follow(fg, on).is_some() || view.want() != want {
                    continue 'open;
                }
                let t = Instant::now();
                match d.next(Duration::from_millis(50)) {
                    Ok(Some(f)) => {
                        store.push(f);
                        std::thread::sleep(gap.saturating_sub(t.elapsed()));
                    }
                    Ok(None) if d.fresh && opened.elapsed() > Duration::from_millis(150) => {
                        // a display that shows nothing new may never deliver a first picture
                        if let Some(f) = gdi(&d.at, want) {
                            store.push(f);
                        }
                        d.fresh = false;
                    }
                    Ok(None) => {}
                    Err(_) => continue 'open, // resolution change, full-screen switch, driver reset
                }
            }
        }
    });
    Capture(stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    /// The picture as the user sees it is turned into the one Windows delivers, by the rule in Microsoft's own sample, and has to come back.
    #[test]
    fn pictures_of_turned_displays_are_put_upright() {
        // an odd shape, larger than one square, and every pixel different
        let (w, h) = (45usize, 70usize);
        let seen: Vec<u8> = (0..w * h).flat_map(|i| (i as u32).to_le_bytes()).collect();
        for turn in [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270] {
            let sideways = turn == DXGI_MODE_ROTATION_ROTATE90 || turn == DXGI_MODE_ROTATION_ROTATE270;
            let (tw, th) = if sideways { (h, w) } else { (w, h) };
            let mut delivered = vec![0u8; seen.len()];
            for (tx, ty) in (0..th).flat_map(|y| (0..tw).map(move |x| (x, y))) {
                let (x, y) = match turn {
                    DXGI_MODE_ROTATION_ROTATE90 => (th - 1 - ty, tx),
                    DXGI_MODE_ROTATION_ROTATE180 => (tw - 1 - tx, th - 1 - ty),
                    DXGI_MODE_ROTATION_ROTATE270 => (ty, tw - 1 - tx),
                    _ => (tx, ty),
                };
                delivered[(ty * tw + tx) * 4..][..4].copy_from_slice(&seen[(y * w + x) * 4..][..4]);
            }
            let (px, a, b) = upright(delivered, tw as u32, th as u32, turn);
            assert_eq!((a as usize, b as usize), (w, h), "{turn:?}");
            assert!(px == seen, "{turn:?}");
        }
    }
}
