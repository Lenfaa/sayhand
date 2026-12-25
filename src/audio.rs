//! Microphone or wav file -> 40 ms chunks of 24 kHz mono PCM16.
//! The audio callback only copies samples into a channel; resampling and everything else happens on our own thread,
//! which also opens the microphone again whenever it fails or goes dead.
use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

pub const RATE: u32 = 24000;
pub const CHUNK: usize = RATE as usize * 40 / 1000;

#[derive(Clone)]
pub enum Source {
    /// Part of the device name; empty for the Windows default.
    Mic(String),
    Wav(PathBuf),
}

/// Streaming windowed-sinc resampler for one channel.
struct Resampler {
    step: f64,
    cut: f64,
    pos: f64,
    hist: Vec<f32>,
}

const HALF: usize = 24;

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        let step = from as f64 / to as f64;
        Self { step, cut: (1.0 / step).min(1.0) * 0.95, pos: HALF as f64, hist: vec![0.0; HALF] }
    }

    fn feed(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.hist.extend_from_slice(input);
        while (self.pos as usize) + HALF < self.hist.len() {
            let c = self.pos as usize;
            let mut acc = 0.0;
            for i in c + 1 - HALF..=c + HALF {
                let d = i as f64 - self.pos;
                let x = std::f64::consts::PI * d * self.cut;
                let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                let win = 0.5 + 0.5 * (std::f64::consts::PI * d / (HALF as f64 + 1.0)).cos();
                acc += self.hist[i] as f64 * sinc * win * self.cut;
            }
            out.push(acc as f32);
            self.pos += self.step;
        }
        let drop = (self.pos as usize + 1).saturating_sub(HALF).min(self.hist.len());
        self.hist.drain(..drop);
        self.pos -= drop as f64;
    }
}

/// Turns interleaved samples into finished chunks.
struct Chunker {
    rs: Option<Resampler>,
    channels: usize,
    mono: Vec<f32>,
    ready: Vec<f32>,
}

impl Chunker {
    fn new(rate: u32, channels: usize) -> Self {
        Self { rs: (rate != RATE).then(|| Resampler::new(rate, RATE)), channels, mono: vec![], ready: vec![] }
    }

    fn feed(&mut self, data: impl Iterator<Item = f32>, mut out: impl FnMut(Vec<i16>)) {
        let (mut acc, mut n) = (0.0, 0);
        self.mono.clear();
        for v in data {
            acc += v;
            n += 1;
            if n == self.channels {
                self.mono.push(acc / n as f32);
                (acc, n) = (0.0, 0);
            }
        }
        match &mut self.rs {
            Some(r) => r.feed(&self.mono, &mut self.ready),
            None => self.ready.extend_from_slice(&self.mono),
        }
        while self.ready.len() >= CHUNK {
            out(self.ready.drain(..CHUNK).map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16).collect());
        }
    }
}

/// Minimal RIFF reader: PCM16 only, any rate and channel count.
pub fn read_wav(path: &Path) -> Result<Vec<Vec<i16>>> {
    let b = std::fs::read(path).with_context(|| format!("无法读取 {}", path.display()))?;
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        bail!("{} 不是 wav", path.display());
    }
    let (mut i, mut fmt, mut out) = (12, None, vec![]);
    while i + 8 <= b.len() {
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into()?) as usize;
        let body = &b[i + 8..(i + 8 + len).min(b.len())];
        match &b[i..i + 4] {
            b"fmt " if body.len() >= 16 => {
                let u16_at = |k: usize| u16::from_le_bytes([body[k], body[k + 1]]);
                if (u16_at(0), u16_at(14)) != (1, 16) {
                    bail!("只支持 PCM16 的 wav");
                }
                fmt = Some((u32::from_le_bytes(body[4..8].try_into()?), u16_at(2) as usize));
            }
            b"data" => {
                let (rate, ch) = fmt.context("wav 缺少 fmt 段")?;
                let mut c = Chunker::new(rate, ch);
                let pad = std::iter::repeat_n(0.0, (rate as usize / 10) * ch);
                c.feed(body.as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s) as f32 / 32768.0).chain(pad), |v| out.push(v));
            }
            _ => {}
        }
        i += 8 + len + (len & 1);
    }
    Ok(out)
}

/// The microphone (or file playback) runs only while this exists.
pub struct Capture {
    stop: Arc<AtomicBool>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub enum AudioEv {
    Opened(MicInfo),
    /// Loudest sample of the chunk just delivered, 0 to 1.
    Level(f32),
    /// Windows dropped a few samples; the stream goes on.
    Glitch,
    /// The microphone stopped; it is being opened again.
    Lost(String),
    /// The wav file has been played to its end; silence follows.
    Ended,
}

#[derive(Clone)]
pub struct MicInfo {
    pub name: String,
    pub default: bool,
    pub rate: u32,
    pub channels: usize,
    pub format: String,
}

impl std::fmt::Display for MicInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let d = if self.default { "，Windows 默认" } else { "" };
        write!(f, "{}（{} Hz，{} 声道，{}{d}）", self.name, self.rate, self.channels, self.format)
    }
}

enum Raw {
    Data(Vec<f32>),
    Err(cpal::Error),
}

fn mic_info(dev: &cpal::Device) -> Result<(MicInfo, cpal::SupportedStreamConfig)> {
    let cfg = dev.default_input_config().context("麦克风不可用，请检查 Windows 麦克风权限")?;
    let default = cpal::default_host().default_input_device().is_some_and(|d| matches!((d.id(), dev.id()), (Ok(a), Ok(b)) if a == b));
    let name = dev.description().map_or_else(|_| dev.to_string(), |d| d.name().to_string());
    Ok((MicInfo { name, default, rate: cfg.sample_rate(), channels: cfg.channels() as usize, format: cfg.sample_format().to_string() }, cfg))
}

/// Every usable microphone, without opening any.
pub fn mics() -> Vec<(cpal::Device, MicInfo)> {
    let devs = cpal::default_host().input_devices().map(|d| d.collect::<Vec<_>>()).unwrap_or_default();
    devs.into_iter().filter_map(|d| mic_info(&d).ok().map(|(i, _)| (d, i))).collect()
}

/// An empty name means the Windows default, which also follows later changes of that default.
pub fn find_mic(want: &str) -> Result<(cpal::Device, MicInfo)> {
    if want.is_empty() {
        let dev = cpal::default_host().default_input_device().context("未找到麦克风")?;
        let info = mic_info(&dev)?.0;
        return Ok((dev, MicInfo { default: true, ..info }));
    }
    let all = mics();
    let names = all.iter().map(|m| m.1.name.clone()).collect::<Vec<_>>().join("、");
    all.into_iter().find(|m| m.1.name.to_lowercase().contains(&want.to_lowercase())).with_context(|| format!("未找到名称包含“{want}”的麦克风，可用：{names}"))
}

fn build<T: cpal::SizedSample>(dev: &cpal::Device, cfg: cpal::StreamConfig, tx: Sender<Raw>) -> Result<cpal::Stream>
where
    f32: cpal::FromSample<T>,
{
    let tx2 = tx.clone();
    let data = move |d: &[T], _: &cpal::InputCallbackInfo| drop(tx.send(Raw::Data(d.iter().map(|&v| cpal::Sample::to_sample(v)).collect())));
    Ok(dev.build_input_stream(cfg, data, move |e| drop(tx2.send(Raw::Err(e))), None)?)
}

fn open(dev: &cpal::Device, tx: Sender<Raw>) -> Result<cpal::Stream> {
    use cpal::SampleFormat as F;
    let cfg = mic_info(dev)?.1;
    let c = cfg.config();
    let st = match cfg.sample_format() {
        F::F32 => build::<f32>(dev, c, tx),
        F::F64 => build::<f64>(dev, c, tx),
        F::I32 => build::<i32>(dev, c, tx),
        F::I24 => build::<cpal::I24>(dev, c, tx),
        F::I16 => build::<i16>(dev, c, tx),
        F::U8 => build::<u8>(dev, c, tx),
        f => bail!("不支持的麦克风格式 {f}"),
    }?;
    st.play()?;
    Ok(st)
}

/// A microphone that delivers nothing for this long is opened again.
const DEAD: Duration = Duration::from_secs(2);

fn peak(v: &[i16]) -> f32 {
    v.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0
}

/// Runs until `stop`. Only a failure of the very first opening ends it; later ones are retried.
fn mic_loop<S>(
    mut open: impl FnMut(Sender<Raw>) -> Result<(S, MicInfo)>,
    tx: &UnboundedSender<Vec<i16>>,
    on: &impl Fn(AudioEv),
    stop: &AtomicBool,
    first: Sender<Result<()>>,
) {
    let (mut first, mut pause) = (Some(first), Duration::from_millis(100));
    while !stop.load(Ordering::Relaxed) {
        let (raw_tx, raw) = channel();
        let why = match open(raw_tx) {
            Ok((_stream, info)) => {
                let mut chunker = Chunker::new(info.rate, info.channels);
                on(AudioEv::Opened(info));
                if let Some(f) = first.take() {
                    let _ = f.send(Ok(()));
                }
                let mut last = Instant::now();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match raw.recv_timeout(Duration::from_millis(50)) {
                        Ok(Raw::Data(d)) => {
                            (last, pause) = (Instant::now(), Duration::from_millis(100));
                            chunker.feed(d.into_iter(), |v| {
                                on(AudioEv::Level(peak(&v)));
                                let _ = tx.send(v);
                            });
                        }
                        Ok(Raw::Err(e)) => match e.kind() {
                            cpal::ErrorKind::Xrun => on(AudioEv::Glitch),
                            // the stream is still running after these
                            cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => {}
                            _ => break e.to_string(),
                        },
                        Err(RecvTimeoutError::Timeout) if last.elapsed() < DEAD => {}
                        Err(RecvTimeoutError::Timeout) => break "没有数据".into(),
                        Err(RecvTimeoutError::Disconnected) => break "采集线程退出".into(),
                    }
                }
            }
            Err(e) => match first.take() {
                Some(f) => return drop(f.send(Err(e))),
                None => format!("{e:#}"),
            },
        };
        on(AudioEv::Lost(why));
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(2));
    }
}

/// What one microphone delivered during the test.
pub struct Heard {
    pub info: MicInfo,
    pub samples: usize,
    pub loudest: f32,
    /// Loudest sample of the last tenth of a second.
    pub now: f32,
    pub error: Option<String>,
    /// Tenths of a second loud enough for speech.
    voiced: u32,
}

/// Listens to all microphones at once until one of them has clearly heard speech, at least `min` and at most `max`.
/// Nothing is stored or sent anywhere.
fn listen<S>(mics: Vec<(MicInfo, Result<S>, std::sync::mpsc::Receiver<Raw>)>, min: Duration, max: Duration, mut show: impl FnMut(&[Heard])) -> Vec<Heard> {
    let (mut all, mut open) = (vec![], vec![]);
    for (info, stream, rx) in mics {
        let (stream, error) = stream.map_or_else(|e| (None, Some(format!("{e:#}"))), |s| (Some(s), None));
        all.push(Heard { info, samples: 0, loudest: 0.0, now: 0.0, error, voiced: 0 });
        open.push((stream, rx));
    }
    let t0 = Instant::now();
    while t0.elapsed() < max && !(t0.elapsed() >= min && all.iter().any(|h| h.voiced >= 8)) {
        std::thread::sleep(Duration::from_millis(100));
        for (h, (_, rx)) in all.iter_mut().zip(&open) {
            h.now = 0.0;
            for r in rx.try_iter() {
                match r {
                    Raw::Data(d) => {
                        h.samples += d.len();
                        h.now = d.iter().fold(h.now, |a, v| a.max(v.abs()));
                    }
                    Raw::Err(e) if e.kind() == cpal::ErrorKind::Xrun => {}
                    Raw::Err(e) => h.error = Some(e.to_string()),
                }
            }
            h.loudest = h.loudest.max(h.now);
            h.voiced += (h.now >= crate::level_meter::VOICE) as u32;
        }
        show(&all);
    }
    all
}

pub fn measure(min: Duration, max: Duration, show: impl FnMut(&[Heard])) -> Vec<Heard> {
    let running = mics().into_iter().map(|(dev, info)| {
        let (tx, rx) = channel();
        (info, open(&dev, tx), rx)
    });
    listen(running.collect(), min, max, show)
}

pub fn start(src: &Source, tx: UnboundedSender<Vec<i16>>, on: impl Fn(AudioEv) + Send + 'static) -> Result<Capture> {
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    match src {
        Source::Wav(p) => {
            let chunks = read_wav(p)?;
            std::thread::spawn(move || {
                let t0 = Instant::now();
                let n = chunks.len();
                for (i, c) in chunks.into_iter().chain(std::iter::repeat(vec![0i16; CHUNK])).enumerate() {
                    std::thread::sleep((t0 + Duration::from_millis(40 * (i as u64 + 1))).saturating_duration_since(Instant::now()));
                    on(AudioEv::Level(peak(&c)));
                    if s2.load(Ordering::Relaxed) || tx.send(c).is_err() {
                        return;
                    }
                    if i + 1 == n {
                        on(AudioEv::Ended);
                    }
                }
            });
        }
        Source::Mic(want) => {
            let (first_tx, first) = channel();
            let want = want.clone();
            // the stream is opened, kept and closed on its own thread
            std::thread::spawn(move || {
                let open = |raw| {
                    let (dev, info) = find_mic(&want)?;
                    Ok((open(&dev, raw)?, info))
                };
                mic_loop(open, &tx, &on, &s2, first_tx)
            });
            first.recv().context("麦克风线程退出")??;
        }
    }
    Ok(Capture { stop })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f64, ch: usize) -> Vec<f32> {
        (0..rate as usize).flat_map(|i| std::iter::repeat_n((i as f64 * hz * std::f64::consts::TAU / rate as f64).sin() as f32 * 0.5, ch)).collect()
    }

    fn rms(v: &[i16]) -> f64 {
        (v.iter().map(|&x| (x as f64 / 32767.0).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
    }

    #[test]
    fn resampling_keeps_speech_and_removes_aliases() {
        for (rate, ch) in [(48000, 2), (44100, 1), (16000, 1), (24000, 1)] {
            let run = |hz| {
                let (mut c, mut out) = (Chunker::new(rate, ch), vec![]);
                // uneven callback sizes, as real drivers deliver
                for part in tone(rate, hz, ch).chunks(ch * 441) {
                    c.feed(part.iter().copied(), |v| {
                        assert_eq!(v.len(), CHUNK);
                        out.extend(v)
                    });
                }
                out
            };
            let v = run(1000.0);
            assert!((v.len() as i64 - RATE as i64).abs() < 2 * CHUNK as i64, "{rate}: {}", v.len());
            let mid = &v[4800..19200];
            assert!((rms(mid) - 0.3535).abs() < 0.01, "{rate}: rms {}", rms(mid));
            let crossings = mid.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
            assert!((crossings as i64 - 1200).abs() <= 2, "{rate}: {crossings}");
            if rate == 48000 {
                assert!(rms(&run(15000.0)[4800..19200]) < 0.01, "15 kHz must not fold back");
            }
        }
    }

    /// Fake microphone: every opening plays the next script.
    fn play(scripts: Vec<fn(&Sender<Raw>)>, ms: u64) -> (Vec<String>, usize) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let seen = std::sync::Mutex::new(vec![]);
        let (stop, (first, up)) = (AtomicBool::new(false), channel());
        let mut scripts = scripts.into_iter();
        let open = |raw: Sender<Raw>| {
            let s = scripts.next().context("gone")?;
            s(&raw);
            // the returned value is the stream: it keeps the callbacks alive
            Ok((raw, MicInfo { name: "fake".into(), default: true, rate: 48000, channels: 2, format: "f32".into() }))
        };
        let on = |e| {
            let s = match e {
                AudioEv::Opened(_) => "opened",
                AudioEv::Glitch => "glitch",
                AudioEv::Lost(_) => "lost",
                _ => return,
            };
            seen.lock().unwrap().push(s.to_string());
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(ms));
                stop.store(true, Ordering::Relaxed);
            });
            mic_loop(open, &tx, &on, &stop, first);
        });
        up.recv().unwrap().unwrap();
        (seen.into_inner().unwrap(), std::iter::from_fn(|| rx.try_recv().ok()).count())
    }

    fn sound(tx: &Sender<Raw>) {
        // one second of stereo
        (0..100).for_each(|_| tx.send(Raw::Data(vec![0.1; 960])).unwrap());
    }

    fn fail(tx: &Sender<Raw>, k: cpal::ErrorKind) {
        tx.send(Raw::Err(k.into())).unwrap();
    }

    #[test]
    fn an_overrun_does_not_stop_the_microphone() {
        let (seen, chunks) = play(vec![|tx| {
            sound(tx);
            fail(tx, cpal::ErrorKind::Xrun);
            sound(tx);
        }], 300);
        assert_eq!(seen, ["opened", "glitch"]);
        assert!((48..=50).contains(&chunks), "{chunks}");
    }

    #[test]
    fn a_failed_microphone_is_opened_again() {
        let (seen, chunks) = play(vec![
            |tx| {
                sound(tx);
                fail(tx, cpal::ErrorKind::DeviceNotAvailable);
            },
            sound,
        ], 600);
        assert_eq!(seen, ["opened", "lost", "opened"]);
        assert!((47..=50).contains(&chunks), "{chunks}");
        // the second one goes dead without any error
        let (seen, _) = play(vec![sound, sound], 2600);
        assert_eq!(seen, ["opened", "lost", "opened"]);
    }

    #[test]
    fn the_test_shows_every_microphone_as_it_is() {
        let info = |n: &str| MicInfo { name: n.into(), default: false, rate: 48000, channels: 1, format: "f32".into() };
        let ms = Duration::from_millis;
        let mic = |n: &str, f: fn(&Sender<Raw>)| {
            let (tx, rx) = channel();
            let t2 = tx.clone();
            std::thread::spawn(move || {
                for _ in 0..40 {
                    f(&t2);
                    std::thread::sleep(ms(50));
                }
            });
            (info(n), Ok(tx), rx)
        };
        let mut all = vec![
            mic("talk", |tx| drop(tx.send(Raw::Data(vec![-0.2; 2400])))),
            mic("muted", |tx| drop(tx.send(Raw::Data(vec![0.0; 2400])))),
            mic("room", |tx| drop(tx.send(Raw::Data(vec![0.002; 2400])))),
            mic("dead", |_| ()),
            mic("broken", |tx| fail(tx, cpal::ErrorKind::DeviceNotAvailable)),
        ];
        all.push((info("closed"), Err(anyhow::anyhow!("no")), channel().1));
        let (t, mut bars) = (Instant::now(), vec![]);
        let h = listen(all, ms(300), ms(5000), |h| bars.push(h.iter().map(|h| h.now).collect::<Vec<_>>()));
        assert!((ms(700)..ms(2000)).contains(&t.elapsed()), "ends soon after speech was heard");
        assert!(bars.iter().filter(|b| b[0] > 0.1).count() >= 8, "the bar moves while talking");
        assert_eq!(h.iter().map(|h| h.loudest).collect::<Vec<_>>(), [0.2, 0.0, 0.002, 0.0, 0.0, 0.0]);
        assert_eq!(h.iter().map(|h| h.samples > 0).collect::<Vec<_>>(), [true, true, true, false, false, false]);
        assert_eq!(h.iter().map(|h| h.error.is_some()).collect::<Vec<_>>(), [false, false, false, false, true, true]);
    }

    #[test]
    fn microphones_can_be_listed_and_named() {
        for (_, m) in mics() {
            assert_eq!(find_mic(&m.name.to_uppercase()).unwrap().1.name, m.name);
        }
        assert!(find_mic("no such microphone").is_err());
    }
}
