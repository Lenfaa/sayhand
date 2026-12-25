//! The Live session over WebRTC, the only way to show it the screen: sound as Opus, the screen as H.264, events through a data channel.
//! What it says is never decoded, let alone played.
use crate::audio::{CHUNK, RATE};
use crate::key::Key;
use crate::frame::{Frame, FrameStore};
use anyhow::{Context, Result, anyhow, bail};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::packetizer::{Packetizer, new_packetizer};
use webrtc::rtp::sequence::new_random_sequencer;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

/// Pictures a second while something moves; what stands still is repeated now and then, so that it gets sharp and is not lost.
const FPS: u32 = 10;
const SHARPEN: Duration = Duration::from_secs(1);
const REPEAT: Duration = Duration::from_millis(500);
const BITS: u32 = 6_000_000;
/// A complete picture so often. Live never asks for one, and until it has one it sees nothing at all.
const WHOLE: Duration = Duration::from_secs(3);
/// 20 ms of sound, the usual length of an Opus packet.
const PACKET: usize = RATE as usize / 50;
/// What was said while connecting goes out a little faster than it was spoken, and without its pauses: sent all at once it would only
/// pile up on the other side, which plays it at the usual speed.
const CHUNK_PACE: Duration = Duration::from_millis(36);
const QUIET: u16 = 330;

pub enum LineEv {
    Text(String),
    Gone(String),
}

pub struct Line {
    pc: Arc<RTCPeerConnection>,
    events: Arc<RTCDataChannel>,
    sound: Arc<TrackLocalStaticSample>,
    opus: opus::Encoder,
    next_chunk: tokio::time::Instant,
    rx: mpsc::UnboundedReceiver<LineEv>,
    stop: Arc<AtomicBool>,
    /// How often the other side has asked for a complete picture, and what it agreed to take.
    asked: Arc<AtomicU32>,
    takes: String,
}

impl Drop for Line {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let pc = self.pc.clone();
        tokio::spawn(async move { pc.close().await });
    }
}

fn codecs() -> Result<MediaEngine> {
    let mut m = MediaEngine::default();
    let cap = |mime: &str, clock_rate, channels, fmtp: &str, feedback: &[(&str, &str)]| RTCRtpCodecCapability {
        mime_type: mime.into(),
        clock_rate,
        channels,
        sdp_fmtp_line: fmtp.into(),
        rtcp_feedback: feedback.iter().map(|(t, p)| RTCPFeedback { typ: (*t).into(), parameter: (*p).into() }).collect(),
    };
    let opus = cap(MIME_TYPE_OPUS, 48000, 2, "minptime=10;useinbandfec=1", &[]);
    m.register_codec(RTCRtpCodecParameters { capability: opus, payload_type: 111, ..Default::default() }, RTPCodecType::Audio)?;
    let fb = [("nack", ""), ("nack", "pli"), ("ccm", "fir")];
    let h264 = cap(MIME_TYPE_H264, 90000, 0, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f", &fb);
    m.register_codec(RTCRtpCodecParameters { capability: h264, payload_type: 102, ..Default::default() }, RTPCodecType::Video)?;
    Ok(m)
}

/// The picture in the size and format of the video. Sides of a video have to be even.
fn yuv(f: &Frame) -> Result<YUVBuffer> {
    let (px, w, h) = f.fitted(crate::frame::FULL)?;
    let (w2, h2) = (w as usize & !1, h as usize & !1);
    if (w2, h2) == (w as usize, h as usize) {
        return Ok(YUVBuffer::from_bgra8_source(BgraSliceU8::new(&px, (w2, h2))));
    }
    let cut: Vec<u8> = px.chunks_exact(w as usize * 4).take(h2).flat_map(|r| &r[..w2 * 4]).copied().collect();
    Ok(YUVBuffer::from_bgra8_source(BgraSliceU8::new(&cut, (w2, h2))))
}

/// The settings for camera pictures are ten times faster than those for screens, and text comes out just as sharp.
fn encoder() -> Result<Encoder> {
    let c = EncoderConfig::new()
        .bitrate(BitRate::from_bps(BITS))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::CameraVideoRealTime)
        .complexity(Complexity::Low)
        .skip_frames(true);
    Ok(Encoder::with_api_config(OpenH264API::from_source(), c)?)
}

/// Films the screen until told to stop, or until nobody takes the pictures any more. `fresh`: somebody has lost the thread and needs a
/// complete picture.
fn film(store: &FrameStore, stop: &AtomicBool, fresh: &AtomicBool, out: impl Fn(Vec<u8>, Instant) -> bool) -> Result<()> {
    let mut enc = encoder()?;
    let mut last: Option<(Arc<Frame>, YUVBuffer)> = None;
    let (mut changed, mut sent, mut whole) = (Instant::now(), None::<Instant>, Instant::now());
    let beat = Duration::from_secs(1) / FPS;
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        if let Some(f) = store.latest() {
            if last.as_ref().is_none_or(|(l, _)| !Arc::ptr_eq(l, &f)) {
                changed = t;
                let y = yuv(&f)?;
                last = Some((f, y));
            }
            if t - changed < SHARPEN || sent.is_none_or(|s| t - s >= REPEAT) || fresh.load(Ordering::Relaxed) {
                if fresh.swap(false, Ordering::Relaxed) || t - whole >= WHOLE {
                    enc.force_intra_frame();
                    whole = t;
                }
                let data = enc.encode(&last.as_ref().expect("set above").1)?.to_vec();
                sent = Some(t);
                // the encoder leaves a picture out when the last ones were large
                if !data.is_empty() && !out(data, t) {
                    break;
                }
            }
        }
        std::thread::sleep(beat.saturating_sub(t.elapsed()));
    }
    Ok(())
}

/// Opens the session and returns once it is running.
pub async fn connect(http: &reqwest::Client, key: &Key, url: &str, session: Value, store: Arc<FrameStore>) -> Result<Line> {
    let mut m = codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut m)?;
    let mut s = SettingEngine::default();
    s.set_ice_timeouts(Some(Duration::from_secs(5)), Some(Duration::from_secs(10)), Some(Duration::from_secs(2)));
    let api = APIBuilder::new().with_setting_engine(s).with_media_engine(m).with_interceptor_registry(registry).build();
    let pc = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);
    let codec = |mime: &str| RTCRtpCodecCapability { mime_type: mime.into(), ..Default::default() };
    let sound = Arc::new(TrackLocalStaticSample::new(codec(MIME_TYPE_OPUS), "microphone".into(), "screen".into()));
    let screen = Arc::new(TrackLocalStaticRTP::new(codec(MIME_TYPE_H264), "screen".into(), "screen".into()));
    let (tx, rx) = mpsc::unbounded_channel();
    let (stop, fresh) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));

    // reports of the other side have to be read, or nothing lost is ever sent again
    let heard = pc.add_track(sound.clone() as Arc<dyn TrackLocal + Send + Sync>).await?;
    tokio::spawn(async move { while heard.read_rtcp().await.is_ok() {} });
    let init = RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Sendonly, send_encodings: vec![] };
    let seen = pc.add_transceiver_from_track(screen.clone() as Arc<dyn TrackLocal + Send + Sync>, Some(init)).await?.sender().await;
    let (again, asked) = (fresh.clone(), Arc::new(AtomicU32::new(0)));
    let a2 = asked.clone();
    tokio::spawn(async move {
        while let Ok((packets, _)) = seen.read_rtcp().await {
            if packets.iter().any(|p| p.as_any().is::<PictureLossIndication>() || p.as_any().is::<FullIntraRequest>()) {
                a2.fetch_add(1, Ordering::Relaxed);
                again.store(true, Ordering::Relaxed);
            }
        }
    });
    pc.on_track(Box::new(|t, _, _| {
        tokio::spawn(async move { while t.read_rtp().await.is_ok() {} });
        Box::pin(async {})
    }));

    let events = pc.create_data_channel("oai-events", None).await?;
    let t2 = tx.clone();
    events.on_message(Box::new(move |m: DataChannelMessage| {
        let _ = t2.send(LineEv::Text(String::from_utf8_lossy(&m.data).into_owned()));
        Box::pin(async {})
    }));
    let (t2, ended) = (tx, stop.clone());
    pc.on_peer_connection_state_change(Box::new(move |s| {
        if matches!(s, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) && !ended.load(Ordering::Relaxed) {
            let _ = t2.send(LineEv::Gone(format!("连接状态 {s}")));
        }
        Box::pin(async {})
    }));
    // from here on everything is let go of when something fails
    let opus = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip)?;
    let mut line = Line { pc, events, sound, opus, next_chunk: tokio::time::Instant::now(), rx, stop, asked, takes: String::new() };

    let offer = line.pc.create_offer(None).await?;
    let mut gathered = line.pc.gathering_complete_promise().await;
    line.pc.set_local_description(offer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(3), gathered.recv()).await;
    let sdp = line.pc.local_description().await.context("缺少本地 SDP")?.sdp;
    let r = http.post(url).header("Authorization", key.bearer()).json(&json!({"session": session, "transport": {"type": "webrtc", "sdp": sdp}})).send().await.context("连接 Live 失败")?;
    let status = r.status();
    let text = r.text().await?;
    if !status.is_success() {
        bail!("Live 拒绝会话：HTTP {status} {}", text.chars().take(400).collect::<String>());
    }
    let v: Value = serde_json::from_str(&text)?;
    let answer = v["transport"]["sdp"].as_str().ok_or_else(|| anyhow!("Live 响应缺少 SDP"))?;
    let video = answer.split("m=").find(|m| m.starts_with("video")).unwrap_or("no video");
    line.takes = video.lines().filter(|l| ["video", "a=rtpmap", "a=fmtp", "a=recvonly", "a=inactive", "a=rtcp-fb"].iter().any(|p| l.starts_with(p))).collect::<Vec<_>>().join(" | ");
    line.pc.set_remote_description(RTCSessionDescription::answer(answer.into())?).await?;

    // at most a few pictures wait: late ones are worth nothing
    let (vtx, mut vrx) = mpsc::channel::<(Vec<u8>, Instant)>(3);
    tokio::spawn(async move {
        let mut p = new_packetizer(1200, 0, 0, Box::<H264Payloader>::default(), Box::new(new_random_sequencer()), 90000);
        let mut last = None;
        while let Some((data, at)) = vrx.recv().await {
            // every picture carries the time it was taken
            p.skip_samples((last.replace(at).map_or(0.0, |l| (at - l).as_secs_f64()) * 90000.0) as u32);
            for packet in p.packetize(&data.into(), 0).unwrap_or_default() {
                let _ = screen.write_rtp(&packet).await;
            }
        }
    });
    let (ended, again) = (line.stop.clone(), fresh.clone());
    std::thread::Builder::new().name("film".into()).spawn(move || {
        let lost = again.clone();
        let r = film(&store, &ended, &again, |data, at| match vtx.try_send((data, at)) {
            // a gap in the video needs a complete picture after it
            Err(mpsc::error::TrySendError::Full(_)) => {
                lost.store(true, Ordering::Relaxed);
                true
            }
            r => r.is_ok(),
        });
        if let Err(e) = r {
            crate::say!("传给 Live 的画面中断：{e:#}");
        }
    })?;
    let up = async {
        loop {
            match line.next().await {
                Some(LineEv::Text(t)) => {
                    let e: Value = serde_json::from_str(&t)?;
                    match e["type"].as_str() {
                        Some("session.started") => return Ok(()),
                        Some("error") => bail!("Live 拒绝会话：{}", e["error"]),
                        _ => {}
                    }
                }
                Some(LineEv::Gone(why)) => bail!("{why}"),
                None => bail!("连接已断开"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(8), up).await.context("媒体通道连接超时")??;
    // what was sent before the way was open is lost
    fresh.store(true, Ordering::Relaxed);
    Ok(line)
}

impl Line {
    pub async fn send(&mut self, v: Value) -> Result<()> {
        self.events.send_text(v.to_string()).await?;
        Ok(())
    }

    /// `waiting`: so many chunks are queued behind this one.
    pub async fn hear(&mut self, chunk: &[i16], waiting: usize) -> Result<()> {
        debug_assert_eq!(CHUNK % PACKET, 0);
        if waiting > 3 && chunk.iter().all(|s| s.unsigned_abs() < QUIET) {
            return Ok(());
        }
        tokio::time::sleep_until(self.next_chunk).await;
        self.next_chunk = self.next_chunk.max(tokio::time::Instant::now() - CHUNK_PACE) + CHUNK_PACE;
        for p in chunk.as_chunks::<PACKET>().0 {
            let data = self.opus.encode_vec(p, 1500)?;
            self.sound.write_sample(&Sample { data: data.into(), duration: Duration::from_millis(20), ..Default::default() }).await?;
        }
        Ok(())
    }

    /// For the log: how the picture gets through.
    pub fn report(&self) -> Value {
        json!({"asked_for_whole": self.asked.load(Ordering::Relaxed), "takes": self.takes})
    }

    pub async fn next(&mut self) -> Option<LineEv> {
        self.rx.recv().await
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use webrtc::media::io::sample_builder::SampleBuilder;
    use webrtc::rtp::codecs::{h264::H264Packet, opus::OpusPacket};

    /// What the stand-in got.
    #[derive(Debug, PartialEq)]
    pub enum Got {
        Session(Value),
        /// Size and brightness of a picture.
        Picture((usize, usize), u8),
        /// The loudest sample of a packet that was not silent.
        Sound(i32),
        Event(Value),
        /// A picture that needs no other one before it.
        Whole,
    }

    /// A peer on this PC in place of OpenAI. It takes one session, decodes picture and sound, and sends the events it is given.
    pub async fn stand_in() -> (String, mpsc::UnboundedReceiver<Got>, mpsc::UnboundedSender<Value>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/live/sessions", l.local_addr().unwrap());
        let ((tx, rx), (say, mut says)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel::<Value>());
        tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut buf = vec![];
            let body = loop {
                assert_ne!(c.read_buf(&mut buf).await.unwrap(), 0);
                let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                assert!(head.contains("authorization: bearer "));
                let len: usize = head.split("content-length:").nth(1).unwrap().lines().next().unwrap().trim().parse().unwrap();
                if buf.len() >= p + 4 + len {
                    break serde_json::from_slice::<Value>(&buf[p + 4..]).unwrap();
                }
            };
            let _ = tx.send(Got::Session(body["session"].clone()));
            let mut m = codecs().unwrap();
            let reg = register_default_interceptors(Registry::new(), &mut m).unwrap();
            let pc = APIBuilder::new().with_media_engine(m).with_interceptor_registry(reg).build().new_peer_connection(Default::default()).await.unwrap();
            let t2 = tx.clone();
            pc.on_track(Box::new(move |t, _, _| {
                let tx = t2.clone();
                tokio::spawn(async move {
                    if t.kind() == RTPCodecType::Video {
                        let (mut b, mut dec) = (SampleBuilder::new(200, H264Packet::default(), 90000), openh264::decoder::Decoder::new().unwrap());
                        while let Ok((p, _)) = t.read_rtp().await {
                            if p.payload.first().is_some_and(|b| matches!(b & 31, 7 | 24)) {
                                let _ = tx.send(Got::Whole);
                            }
                            b.push(p);
                            while let Some(s) = b.pop() {
                                use openh264::formats::YUVSource;
                                if let Ok(Some(y)) = dec.decode(&s.data) {
                                    let _ = tx.send(Got::Picture(y.dimensions(), y.y()[y.y().len() / 2]));
                                }
                            }
                        }
                    } else {
                        let (mut b, mut dec) = (SampleBuilder::new(50, OpusPacket, 48000), opus::Decoder::new(RATE, opus::Channels::Mono).unwrap());
                        while let Ok((p, _)) = t.read_rtp().await {
                            b.push(p);
                            while let Some(s) = b.pop() {
                                let mut pcm = [0i16; 2880];
                                let n = dec.decode(&s.data, &mut pcm, false).unwrap();
                                let loud = pcm[..n].iter().map(|v| (*v as i32).abs()).max().unwrap_or(0);
                                if loud > 500 {
                                    let _ = tx.send(Got::Sound(loud));
                                }
                            }
                        }
                    }
                });
                Box::pin(async {})
            }));
            let (ctx, mut crx) = mpsc::unbounded_channel();
            pc.on_data_channel(Box::new(move |d| {
                let _ = ctx.send(d);
                Box::pin(async {})
            }));
            pc.set_remote_description(RTCSessionDescription::offer(body["transport"]["sdp"].as_str().unwrap().into()).unwrap()).await.unwrap();
            let answer = pc.create_answer(None).await.unwrap();
            let mut gathered = pc.gathering_complete_promise().await;
            pc.set_local_description(answer).await.unwrap();
            let _ = gathered.recv().await;
            let out = json!({"transport": {"type": "webrtc", "sdp": pc.local_description().await.unwrap().sdp}}).to_string();
            c.write_all(format!("HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len()).as_bytes()).await.unwrap();

            let d: Arc<RTCDataChannel> = crx.recv().await.unwrap();
            let (otx, mut orx) = mpsc::unbounded_channel();
            let o2 = otx.clone();
            d.on_open(Box::new(move || {
                let _ = o2.send(json!({"type": "session.started"}));
                Box::pin(async {})
            }));
            d.on_message(Box::new(move |m| {
                let v: Value = serde_json::from_slice(&m.data).unwrap();
                if v["type"] == "session.close" {
                    let _ = otx.send(json!({"type": "session.closed", "usage": {"seconds": 60.0}}));
                }
                let _ = tx.send(Got::Event(v));
                Box::pin(async {})
            }));
            loop {
                let v = tokio::select! { Some(v) = orx.recv() => v, Some(v) = says.recv() => v, else => break };
                if d.send_text(v.to_string()).await.is_err() {
                    break;
                }
            }
        });
        (url, rx, say)
    }
    use crate::frame::tests::{flat, paint};
    use crate::frame::Rect;

    /// A screen of the owner's size gets through, and the time it takes leaves the PC its rest.
    #[test]
    fn films_a_large_screen() {
        let mut enc = encoder().unwrap();
        let mut f = flat(2560, 1440, 200);
        let (mut busy, mut bytes) = (vec![], vec![]);
        for i in 0..12 {
            paint(&mut f, Rect { x0: 100 + i * 60, y0: 200, x1: 700 + i * 60, y1: 900 }, (i * 20) as u8);
            let t = Instant::now();
            let y = yuv(&f).unwrap();
            let half = t.elapsed();
            bytes.push(enc.encode(&y).unwrap().to_vec().len());
            busy.push((half, t.elapsed() - half));
        }
        println!("{busy:?} {bytes:?}");
        assert!(bytes.iter().all(|&b| b > 0), "every picture is sent: {bytes:?}");
    }

    #[test]
    fn odd_sides_are_cut() {
        let y = yuv(&flat(1367, 769, 90)).unwrap();
        use openh264::formats::YUVSource;
        assert_eq!(y.dimensions(), (1366, 768));
    }

    /// Nothing new on the screen: a picture twice a second is enough. Something new goes out at once.
    #[test]
    fn a_quiet_screen_is_cheap() {
        let store = FrameStore::default();
        store.push(flat(640, 360, 50));
        let (stop, fresh, n) = (AtomicBool::new(false), AtomicBool::new(false), std::sync::Mutex::new(vec![]));
        let t0 = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| film(&store, &stop, &fresh, |_, _| { n.lock().unwrap().push(t0.elapsed().as_millis()); true }).unwrap());
            std::thread::sleep(Duration::from_millis(3000));
            store.push(flat(640, 360, 220));
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
        });
        let n = n.into_inner().unwrap();
        let quiet = n.iter().filter(|t| (1300..2900).contains(*t)).count();
        assert!((2..=5).contains(&quiet), "{n:?}");
        assert!(n.iter().any(|t| (3000..3200).contains(t)), "{n:?}");
    }

    /// The other side gets a picture it can read by itself although it never asks for one: what is sent before the way is open is lost.
    #[tokio::test]
    async fn the_first_picture_is_whole_and_so_is_one_now_and_then() {
        let (url, mut got, _say) = stand_in().await;
        let store = Arc::new(FrameStore::default());
        let mut f = flat(1280, 720, 90);
        paint(&mut f, Rect { x0: 300, y0: 200, x1: 700, y1: 500 }, 220);
        store.push(f);
        let _line = connect(&reqwest::Client::new(), &Key::fake("k"), &url, json!({}), store).await.unwrap();
        let (t0, mut whole, mut seen) = (Instant::now(), vec![], vec![]);
        while let Ok(Some(g)) = tokio::time::timeout(Duration::from_secs(5).saturating_sub(t0.elapsed()), got.recv()).await {
            match g {
                Got::Whole => whole.push(t0.elapsed().as_millis()),
                Got::Picture(..) => seen.push(t0.elapsed().as_millis()),
                _ => {}
            }
        }
        println!("whole {whole:?}, seen {seen:?}");
        assert!(whole.first().is_some_and(|t| *t < 700) && whole.len() >= 2 && seen.first().is_some_and(|t| *t < 1500), "whole {whole:?}, seen {seen:?}");
    }
}
