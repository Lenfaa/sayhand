//! gpt-live-1.2: microphone and screen in (see live_rtc.rs); out come the live transcript, a few decisions on it, and the moments at which
//! Live itself wants something done. If the screen cannot be sent, it only listens, over a WebSocket. Its voice is never played.
use crate::audio::{CHUNK, RATE};
use crate::config::{Live, at};
use crate::frame::FrameStore;
use crate::key::Key;
use crate::ledger::{LIVE_PER_MIN, Ledger, WATCH_LEAST_S, WATCH_PER_MIN};
use crate::live_rtc::{self, Line, LineEv};
use crate::log::Log;
use crate::prompts::Prompts;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// The server answers pings; without any sign of life for this long the connection is dead.
const NO_LIFE: Duration = Duration::from_secs(20);
/// Money is booked every this many chunks (10 s), so a crash or a long session never hides cost.
const BOOK_EVERY: usize = 250;
/// Whether to think first is known about 0.15 s after Live has handed over; without that answer it goes on after this long.
const HOW_LATE: Duration = Duration::from_millis(500);

pub enum ListenEv {
    /// `sees`: Live also gets the screen and calls when something has to be done.
    Up { ms: u64, sees: bool },
    Heard { text: String, end_ms: u64 },
    /// `think`: what is asked takes finding out or planning before the first step.
    Decision { addressed: f64, actionable: f64, think: bool },
    /// Live wants the executor to do something now, because of what was said or of what it sees.
    Handed { think: bool },
    /// What Live says to itself. Often a short order; names and numbers in it may be wrong.
    Said(String),
    /// The server complained, but the session goes on.
    Warn(String),
    Down { error: Option<String> },
}

fn how(p: &Prompts) -> Value {
    let choices = ["direct", "think", "none"].map(|v| json!({"value": v, "description": p.question(&format!("live_{v}"))}));
    json!({"type": "choice", "name": "how", "instructions": p.question("live_how"), "choices": choices})
}

/// Asked about the words after every new piece of them.
fn triggers(p: &Prompts) -> Value {
    let ask = |name: &str| json!({"type": "predicate", "name": name, "instructions": p.question(&format!("live_{name}"))});
    json!([{"type": "decisions", "event_type": "session.input_transcript.delta", "decisions": {"questions": [ask("addressed"), ask("actionable"), how(p)]}}])
}

fn session(m: &Live, p: &Prompts) -> Value {
    json!({
        "model": m.model, "instructions": p.live(false), "speech_eagerness": "low", "store": false,
        "audio": {"format": {"type": "audio/pcm", "rate": RATE}, "output": {"voice": "marin"}},
        "delegation": {"type": "client", "acknowledgement_delay_ms": 800},
        "triggers": triggers(p),
    })
}

fn watching(m: &Live, p: &Prompts) -> Value {
    json!({
        "model": m.model, "instructions": p.live(true), "speech_eagerness": "high", "store": false,
        "delegation": {"type": "decisions", "decisions": {"model": m.decide, "questions": [how(p)]}},
        "triggers": triggers(p),
    })
}

/// The way to Live and back.
enum Wire {
    Socket(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Line(Box<Line>),
}

impl Wire {
    fn sees(&self) -> bool {
        matches!(self, Self::Line(_))
    }

    async fn send(&mut self, v: Value) -> Result<()> {
        match self {
            Self::Socket(ws) => Ok(ws.send(Message::text(v.to_string())).await?),
            Self::Line(l) => l.send(v).await,
        }
    }

    async fn hear(&mut self, chunk: &[i16], waiting: usize) -> Result<()> {
        if let Self::Line(l) = self {
            return l.hear(chunk, waiting).await;
        }
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.send(json!({"type": "session.input_audio.append", "audio": b64})).await
    }

    /// The next event; None: only a sign of life. An error means that the connection is gone.
    async fn next(&mut self) -> Result<Option<String>> {
        match self {
            Self::Socket(ws) => match ws.next().await {
                Some(Ok(Message::Text(t))) => Ok(Some(t.to_string())),
                Some(Ok(Message::Close(c))) => bail!("Live 断开：{}", c.map(|c| c.reason.to_string()).unwrap_or_default()),
                Some(Ok(_)) => Ok(None),
                Some(Err(e)) => Err(e.into()),
                None => bail!("Live 连接断开"),
            },
            Self::Line(l) => match l.next().await {
                Some(LineEv::Text(t)) => Ok(Some(t)),
                Some(LineEv::Gone(why)) => bail!("Live 断开：{why}"),
                None => bail!("Live 连接断开"),
            },
        }
    }
}

/// What the session costs.
struct Meter {
    sent: usize,
    per_min: f64,
    least_s: f64,
}

pub struct Listener {
    pub key: Key,
    pub model: Live,
    pub ledger: Ledger,
    pub log: Log,
    /// The screen to show; None: only listen.
    pub screen: Option<Arc<FrameStore>>,
    pub http: reqwest::Client,
    pub prompts: Arc<Prompts>,
    pub line_url: String,
}

impl Listener {
    /// Runs one session until `stop` fires or the connection ends, then reports `Down` exactly once.
    /// `notes`: what Live should know about the work of the executor.
    pub async fn run(self, audio: mpsc::UnboundedReceiver<Vec<i16>>, notes: mpsc::UnboundedReceiver<String>, stop: oneshot::Receiver<()>, on: impl Fn(ListenEv)) {
        let mut m = Meter { sent: 0, per_min: LIVE_PER_MIN, least_s: 0.0 };
        let r = self.serve(audio, notes, stop, &on, &mut m).await;
        // seconds reported by the server win over our own count
        let secs = match &r {
            Ok(Some(s)) => *s,
            _ => (m.sent * CHUNK) as f64 / RATE as f64,
        }
        .max(m.least_s);
        let booked = (m.sent / BOOK_EVERY * 10) as f64;
        let usd = ((secs - booked) / 60.0 * m.per_min).max(0.0);
        self.ledger.charge("listener", usd, json!({"model": self.model.model, "session_seconds": secs, "watching": m.least_s > 0.0}));
        on(ListenEv::Down { error: r.err().map(|e| self.key.redact(&format!("{e:#}"))) });
    }

    async fn open(&self, on: &impl Fn(ListenEv), m: &mut Meter) -> Result<Wire> {
        if let Some(store) = &self.screen {
            (m.per_min, m.least_s) = (WATCH_PER_MIN, WATCH_LEAST_S);
            let line = live_rtc::connect(&self.http, &self.key, &self.line_url, watching(&self.model, &self.prompts), store.clone());
            match tokio::time::timeout(Duration::from_secs(15), line).await.context("连接超时").flatten() {
                Ok(l) => return Ok(Wire::Line(Box::new(l))),
                Err(e) => {
                    let e = self.key.redact(&format!("{e:#}"));
                    self.log.ev("blind", json!({"error": e}));
                    on(ListenEv::Warn(format!("无法传输画面，仅使用音频（{e}）")));
                    // what the attempt may have cost
                    self.ledger.charge("listener", WATCH_LEAST_S / 60.0 * WATCH_PER_MIN, json!({"model": self.model.model, "session_seconds": WATCH_LEAST_S, "failed": true}));
                    (m.per_min, m.least_s) = (LIVE_PER_MIN, 0.0);
                }
            }
        }
        let mut req = at(&self.model.url, "live/sessions").replacen("http", "ws", 1).into_client_request()?;
        req.headers_mut().insert("Authorization", self.key.bearer());
        let connect = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(req));
        let (ws, _) = connect.await.context("连接 Live 超时")?.context("连接 Live 失败")?;
        let mut w = Wire::Socket(Box::new(ws));
        w.send(json!({"type": "session.start", "session": session(&self.model, &self.prompts)})).await?;
        Ok(w)
    }

    async fn serve(
        &self,
        mut audio: mpsc::UnboundedReceiver<Vec<i16>>,
        mut notes: mpsc::UnboundedReceiver<String>,
        mut stop: oneshot::Receiver<()>,
        on: &impl Fn(ListenEv),
        m: &mut Meter,
    ) -> Result<Option<f64>> {
        let t0 = Instant::now();
        let mut wire = tokio::select! {
            w = self.open(on, m) => w?,
            _ = &mut stop => return Ok(None),
        };
        let (sees, mut started, mut closing) = (wire.sees(), wire.sees(), false);
        if started {
            on(ListenEv::Up { ms: t0.elapsed().as_millis() as u64, sees });
        }
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        let (mut ping, mut alive) = (tokio::time::interval(Duration::from_secs(5)), Instant::now());
        let mut kinds = std::collections::HashSet::new();
        // handed over, but not yet known how to go about it
        let mut handed: Option<(String, tokio::time::Instant)> = None;
        loop {
            tokio::select! {
                // chunks queue up in the channel until the session has started, so the first words are not lost
                c = audio.recv(), if started && !closing => {
                    let Some(c) = c else { bail!("音频结束") };
                    if m.sent == 0 {
                        self.log.audio_started();
                    }
                    wire.hear(&c, audio.len()).await?;
                    m.sent += 1;
                    if m.sent.is_multiple_of(BOOK_EVERY) {
                        self.ledger.charge("listener", m.per_min / 6.0, json!({"model": self.model.model, "seconds": 10}));
                    }
                }
                Some(n) = notes.recv(), if started && sees && !closing => {
                    wire.send(json!({"type": "session.thinking.append", "delegation_id": null, "content": n})).await?;
                }
                _ = tokio::time::sleep_until(handed.as_ref().map_or_else(tokio::time::Instant::now, |h| h.1)), if handed.is_some() => {
                    handed = None;
                    on(ListenEv::Handed { think: false });
                }
                _ = &mut stop, if !closing => {
                    closing = true;
                    wire.send(json!({"type": "session.close"})).await?;
                    deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(5));
                }
                // the other way of connecting notices by itself when the line is dead
                _ = ping.tick(), if started && !sees && !closing => {
                    if alive.elapsed() > NO_LIFE {
                        bail!("Live {} 秒无响应", NO_LIFE.as_secs());
                    }
                    if alive.elapsed() > Duration::from_secs(4) && let Wire::Socket(ws) = &mut wire {
                        ws.send(Message::Ping(Default::default())).await?;
                    }
                }
                _ = &mut deadline, if closing || !started => {
                    if closing { return Ok(None) }
                    bail!("Live 会话 10 秒内没有就绪");
                }
                got = wire.next() => {
                    alive = Instant::now();
                    let raw = match got {
                        Ok(Some(t)) => t,
                        Ok(None) => continue,
                        Err(_) if closing => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    let e: Value = serde_json::from_str(&raw)?;
                    let kind = e["type"].as_str().unwrap_or("");
                    if kinds.insert(kind.to_string()) {
                        self.log.ev("live_first", json!({"type": kind}));
                    }
                    match kind {
                        "session.started" => {
                            started = true;
                            on(ListenEv::Up { ms: t0.elapsed().as_millis() as u64, sees });
                        }
                        "session.input_transcript.delta" => on(ListenEv::Heard {
                            text: e["delta"].as_str().unwrap_or("").into(),
                            end_ms: e["end_ms"].as_u64().unwrap_or(0),
                        }),
                        "session.output_transcript.delta" if sees => on(ListenEv::Said(e["delta"].as_str().unwrap_or("").into())),
                        "decision.event" => {
                            let answers = &e["event"]["decision"]["answers"];
                            let a = |name: &str| answers.as_array()?.iter().find(|a| a["name"] == name);
                            let p = |name: &str| a(name)?["probability"].as_f64();
                            let think = a("how").is_some_and(|a| a["choice"] == "think");
                            if handed.as_ref().is_some_and(|h| e["delegation_id"] == h.0.as_str()) {
                                handed = None;
                                on(ListenEv::Handed { think });
                            } else if let (Some(addressed), Some(actionable)) = (p("addressed"), p("actionable")) {
                                on(ListenEv::Decision { addressed, actionable, think });
                            }
                        }
                        "session.delegation.created" => {
                            let id = e["delegation"]["id"].as_str().unwrap_or("").to_string();
                            if !sees {
                                // answering every delegation at once keeps the model from talking
                                wire.send(json!({"type": "session.thinking.append", "delegation_id": id, "content": "已执行。"})).await?;
                            } else if handed.replace((id, tokio::time::Instant::now() + HOW_LATE)).is_some() {
                                on(ListenEv::Handed { think: false });
                            }
                        }
                        "session.closed" => {
                            if let Wire::Line(l) = &wire {
                                self.log.ev("picture_line", l.report());
                            }
                            return if closing { Ok(e["usage"]["seconds"].as_f64()) } else { Err(anyhow!("Live 会话被服务端关闭")) };
                        }
                        "error" => {
                            let t = self.key.redact(&e["error"].to_string());
                            if !started { bail!("Live 拒绝会话：{t}") }
                            self.log.ev("ears_error", json!({"body": t}));
                            on(ListenEv::Warn(t));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Budget;
    use crate::frame::tests::flat;
    use crate::live_rtc::tests::{Got, stand_in};

    /// A whole session against a peer on this PC: the screen and the sound arrive, and what Live decides comes back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_that_watches() {
        let dir = std::env::temp_dir().join(format!("sayhand-listener-{}", std::process::id()));
        let (url, mut got, say) = stand_in().await;
        let store = Arc::new(FrameStore::default());
        store.push(flat(2560, 1440, 40));
        let key = Key::fake("test");
        let ledger = Ledger::open(&{ std::fs::create_dir_all(&dir).unwrap(); dir.join("costs.jsonl") }, Budget { daily_usd: 1.0, total_usd: 0.0 }, Default::default()).unwrap();
        let listener = Listener {
            http: reqwest::Client::new(), key, model: crate::config::Config::default().duplex().unwrap(), ledger: ledger.clone(), log: Log::open(&dir, true).unwrap(),
            screen: Some(store.clone()), prompts: Arc::default(), line_url: url,
        };
        let ((atx, arx), (ntx, nrx), (stop, srx), (etx, mut evs)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel(), oneshot::channel(), mpsc::unbounded_channel());
        // spoken while it is still connecting: half a second of a tone, then silence as from a real microphone
        for i in 0..12 {
            let _ = atx.send((0..CHUNK).map(|k| (((i * CHUNK + k) as f32 * 0.15).sin() * 9000.0) as i16).collect());
        }
        let mic = tokio::spawn(async move {
            while atx.send(vec![0i16; CHUNK]).is_ok() {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        let run = tokio::spawn(listener.run(arx, nrx, srx, move |e| drop(etx.send(e))));
        let soon = Duration::from_secs(12);
        let Got::Session(s) = tokio::time::timeout(soon, got.recv()).await.unwrap().unwrap() else { panic!("the session comes first") };
        assert_eq!((&s["delegation"]["type"], s.get("audio")), (&json!("decisions"), None), "the sound format is part of the connection here");
        assert!(matches!(tokio::time::timeout(soon, evs.recv()).await.unwrap(), Some(ListenEv::Up { sees: true, .. })));

        // the picture, then another one, and the sound
        let (mut tones, mut dark, mut bright) = (0, None, None);
        let t0 = Instant::now();
        while t0.elapsed() < soon && (tones < 15 || bright.is_none()) {
            match tokio::time::timeout(Duration::from_secs(3), got.recv()).await.expect("pictures keep coming").unwrap() {
                Got::Picture(size, y) => {
                    assert_eq!(size, (1920, 1080));
                    if y < 90 && dark.is_none() {
                        dark = Some(t0.elapsed());
                        store.push(flat(2560, 1440, 230));
                    } else if y > 180 && bright.is_none() {
                        bright = Some(t0.elapsed());
                    }
                }
                Got::Sound(_) => tones += 1,
                _ => {}
            }
        }
        println!("first picture after {dark:?}, the change {:?} later, {tones} packets of the tone", bright.zip(dark).map(|(b, d)| b - d));
        assert!(tones >= 15 && bright.is_some(), "{tones} {bright:?}");

        // what Live decides comes back, how to go about it included
        let how = |choice: &str| json!({"name": "how", "choice": choice});
        let decided = |id: Value, answers: Value| json!({"type": "decision.event", "delegation_id": id, "event": {"decision": {"answers": answers}}});
        for v in [
            json!({"type": "session.input_transcript.delta", "delta": "查一下", "end_ms": 5}),
            decided(json!(null), json!([{"name": "addressed", "probability": 0.9}, {"name": "actionable", "probability": 0.7}, how("think")])),
            json!({"type": "session.delegation.created", "delegation": {"id": "a"}}),
            decided(json!("a"), json!([how("think")])),
            json!({"type": "session.output_transcript.delta", "delta": "查蓝屏"}),
            json!({"type": "session.delegation.created", "delegation": {"id": "b"}}),
        ] {
            say.send(v).unwrap();
        }
        let mut names = vec![];
        for _ in 0..5 {
            names.push(match tokio::time::timeout(soon, evs.recv()).await.unwrap().unwrap() {
                ListenEv::Heard { text, .. } => text,
                ListenEv::Decision { addressed, actionable, think } => format!("{addressed} {actionable} {think}"),
                ListenEv::Handed { think } => format!("handed {think}"),
                ListenEv::Said(t) => t,
                _ => "?".into(),
            });
        }
        assert_eq!(names, ["查一下", "0.9 0.7 true", "handed true", "查蓝屏", "handed false"], "the last one had no answer in time");

        // news for Live, and the end
        ntx.send("点了“确定”".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.send(()).unwrap();
        run.await.unwrap();
        mic.abort();
        assert!(matches!(evs.recv().await, Some(ListenEv::Down { error: None })));
        let mut told = vec![];
        while let Ok(g) = got.try_recv() {
            if let Got::Event(v) = g {
                told.push(v["content"].as_str().unwrap_or(v["type"].as_str().unwrap()).to_string());
            }
        }
        assert_eq!(told, ["点了“确定”", "session.close"]);
        assert!((ledger.spent().0 - 0.07).abs() < 0.001, "the minute the server reported: {:?}", ledger.spent());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
