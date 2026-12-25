//! Without a model that listens all the time: the user holds a key, talks and lets go, or types a line. Every sentence then arrives as a
//! whole, all of it is meant for us, and nothing more of it is to come. The work goes on while the user is talking and while that is being
//! written down. Once the words are there, the step being done is finished, and what comes next is decided with them.
use super::*;
use crate::transcriber::{self, Transcriber};
use crate::console_input::Typed;

/// How the user's words get here.
pub enum Hearing {
    /// A model listens all the time, also while the executor is at work. All that comes from it is `ListenEv`: one of another maker needs a
    /// module like `listener` that sends these, and a place here.
    Always { live: crate::config::Live, key: crate::key::Key, http: reqwest::Client },
    /// They come as whole sentences. Without anybody to write down what is said, the user can only type.
    Held(Option<Arc<Transcriber>>),
}

/// The end of the last word may still be on its way when the key is let go.
const TAIL: Duration = Duration::from_millis(300);
/// Nobody says anything in so short a time: the user has only tapped the key.
const TAP: Duration = Duration::from_millis(400);
/// A refusal is short. "不要发给他，发给小王" is not one, although it begins like it.
const REFUSAL: usize = 6;

/// One press of the key, or one typed line, until the words are passed on. They are passed on in the order in which they were begun.
pub(super) struct Talk {
    id: u64,
    since: Instant,
    typed: bool,
    /// Goes off when the key is let go; dropped if the words are not wanted any more.
    held: Option<oneshot::Sender<()>>,
    /// The microphone delivers. Whatever is said before that is lost.
    open: bool,
    /// What was said, or what to tell the user instead.
    words: Option<Result<String, String>>,
}

/// What became of a recording that nobody could write down, so that the user need not say it again.
pub type Unwritten = Option<Arc<Vec<i16>>>;

/// Record from now until the key is let go. None: it is not wanted any more.
async fn record(source: Source, on: impl Fn(AudioEv) + Send + 'static, let_go: oneshot::Receiver<()>) -> Option<Result<Vec<i16>, String>> {
    let ((tx, mut rx), (open, mut opened)) = (mpsc::unbounded_channel(), oneshot::channel());
    // opening a microphone takes a moment, and nothing else should wait for it
    std::thread::spawn(move || drop(open.send(audio::start(&source, tx, on))));
    let end = async {
        let wanted = let_go.await.is_ok();
        if wanted {
            tokio::time::sleep(TAIL).await;
        }
        wanted
    };
    tokio::pin!(end);
    let (mut sound, mut mic) = (vec![], None);
    loop {
        tokio::select! {
            r = &mut opened, if mic.is_none() => match r {
                Ok(Ok(c)) => mic = Some(c),
                Ok(Err(e)) => return Some(Err(format!("无法打开麦克风：{e:#}"))),
                Err(_) => return Some(Err("无法打开麦克风".into())),
            },
            Some(c) = rx.recv() => sound.extend(c),
            wanted = &mut end => return wanted.then_some(Ok(sound)),
        }
    }
}

impl Agent {
    /// Every sentence arrives as a whole.
    pub(super) fn whole(&self) -> bool {
        matches!(self.hearing, Hearing::Held(_))
    }

    /// The user is talking, or what they said is being written down.
    pub(super) fn listening(&self) -> bool {
        !self.talks.is_empty()
    }

    /// The key is down and the microphone is open: the user can talk.
    pub(super) fn recording(&self) -> bool {
        self.talks.iter().any(|t| t.held.is_some() && t.open)
    }

    pub(super) fn key_is_down(&self) -> bool {
        self.talks.iter().any(|t| t.held.is_some())
    }

    pub(super) fn mic_is_open(&mut self) {
        self.talks.iter_mut().filter(|t| t.held.is_some()).for_each(|t| t.open = true);
    }

    /// How to say something, for the user.
    pub(super) fn how_to_talk(&self) -> String {
        let typing = "在终端输入";
        match &self.hearing {
            Hearing::Held(Some(_)) => format!("按住 {} 说话或{typing}", keys::pretty(&self.cfg.hotkeys.talk)),
            Hearing::Held(None) => typing.into(),
            Hearing::Always { .. } => "直接说话".into(),
        }
    }

    /// How to say yes or no, for the user; and what else would do.
    pub(super) fn how_to_answer(&self) -> (String, &'static str) {
        match &self.hearing {
            Hearing::Held(Some(_)) => (format!("按住 {} 说", keys::pretty(&self.cfg.hotkeys.talk)), "（或输入）"),
            Hearing::Held(None) => ("在终端输入".into(), ""),
            Hearing::Always { .. } => ("说".into(), ""),
        }
    }

    pub(super) fn listening_line(&self) -> String {
        let begun = self.talks.iter().rev().find(|t| t.held.is_some()).map(|t| (t.open, t.since.elapsed().as_secs()));
        let line = match begun {
            Some((false, _)) => "○ 正在打开麦克风".into(),
            Some((_, s)) => format!("● 录音 {s} 秒 {}", self.monitor.volume()),
            None if self.listening() => "… 转写中".into(),
            None if self.typing.is_empty() => format!("○ {}", self.how_to_talk()),
            None => return format!("› {}", ui::tail(&self.typing, 40)),
        };
        if self.paused.is_some() { format!("‖ 已暂停  {line}") } else { line }
    }

    /// There is nobody to connect to, so the session is there at once.
    pub(super) fn open_whole(&mut self, s: &mut Session) {
        s.up = true;
        self.fresh = self.opts.sim.is_none().then(Instant::now);
        if let Hearing::Held(Some(transcriber)) = &self.hearing {
            let transcriber = transcriber.clone();
            tokio::spawn(async move { transcriber.warm().await });
        }
        say!("● 已开始，{}", self.how_to_talk());
    }

    /// The key went down or up.
    pub(super) fn on_talk(&mut self, down: bool) {
        // the last press ends here too if nobody saw the key go up
        for t in &mut self.talks {
            if let Some(h) = t.held.take() {
                let _ = h.send(());
            }
        }
        let Hearing::Held(transcriber) = &self.hearing else { return };
        if !down {
            return;
        }
        let Some(transcriber) = transcriber.clone() else { return };
        if self.session.is_none() {
            self.open_session();
            if self.session.is_none() {
                return;
            }
        }
        let ((held, let_go), tx) = (oneshot::channel(), self.tx.clone());
        let sound = record(self.opts.source.clone(), move |e| drop(tx.send(Ev::Audio(e))), let_go);
        self.write_down(transcriber, Some(held), sound);
    }

    /// A recording instead of the microphone, as if it had been said while the key was held.
    pub(super) fn play(&mut self) {
        if let (Source::Wav(p), Hearing::Held(Some(transcriber))) = (&self.opts.source, &self.hearing) {
            let (p, transcriber) = (p.clone(), transcriber.clone());
            self.write_down(transcriber, None, async move { Some(audio::read_wav(&p).map(|c| c.concat()).map_err(|e| format!("{e:#}"))) });
        }
    }

    pub(super) fn talk_begins(&mut self, typed: bool, held: Option<oneshot::Sender<()>>, words: Option<Result<String, String>>) -> u64 {
        let id = self.next_id();
        self.talks.push_back(Talk { id, since: Instant::now(), typed, held, open: false, words });
        id
    }

    fn write_down(&mut self, transcriber: Arc<Transcriber>, held: Option<oneshot::Sender<()>>, sound: impl Future<Output = Option<Result<Vec<i16>, String>>> + Send + 'static) {
        let (id, since) = (self.talk_begins(false, held, None), Instant::now());
        self.last_voice = since;
        self.log.ev("talk", json!({"id": id}));
        let (tx, ledger, log, again) = (self.tx.clone(), self.ledger.clone(), self.log.clone(), self.unwritten.take());
        let key = keys::pretty(&self.cfg.hotkeys.talk);
        tokio::spawn(async move {
            let (words, left) = match sound.await {
                None => return,
                Some(Err(e)) => (Err(e), again),
                Some(Ok(sound)) => {
                    let spoken = transcriber::speaks(&sound);
                    match again.filter(|_| !spoken).or_else(|| spoken.then(|| Arc::new(sound))) {
                        None if since.elapsed() < TAP + TAIL => (Err(format!("录音过短，请按住 {key} 说完再松开")), None),
                        None => (Err(concat!("未检测到语音，可用 ", env!("CARGO_PKG_NAME"), " mic 检查麦克风").into()), None),
                        Some(sound) => match transcriber.write_down(&sound, &ledger, &log).await {
                            Ok(t) if t.is_empty() => (Err("未识别出文字".into()), None),
                            Ok(t) => (Ok(t), None),
                            Err(e) => (Err(format!("转写失败：{e}\n  录音已保留，短按 {key} 重试")), Some(sound)),
                        },
                    }
                }
            };
            let _ = tx.send(Ev::Written(id, words, left));
        });
    }

    pub(super) fn on_written(&mut self, id: u64, words: Result<String, String>, left: Unwritten) {
        // stopped in the meantime
        let Some(t) = self.talks.iter_mut().find(|t| t.id == id) else { return };
        (t.held, t.words) = (None, Some(words));
        if left.is_some() {
            self.unwritten = left;
        }
        self.pass_on();
    }

    pub(super) fn on_typed(&mut self, t: Typed) {
        match t {
            Typed::Sofar(s) => self.typing = s,
            Typed::Line(words) => {
                if self.session.is_none() {
                    self.open_session();
                }
                if self.session.is_some() {
                    self.talk_begins(true, None, Some(Ok(words)));
                    self.pass_on();
                }
            }
        }
    }

    /// Words go on in the order in which they were said.
    fn pass_on(&mut self) {
        while let Some(t) = self.talks.pop_front_if(|t| t.held.is_none() && t.words.is_some()) {
            match t.words {
                Some(Ok(words)) => {
                    say!("{}：{words}", if t.typed { "输入" } else { "语音" });
                    self.on_said(&words, t.since);
                }
                Some(Err(why)) => say!("！{why}"),
                None => {}
            }
            if !t.typed && matches!(self.opts.source, Source::Wav(_)) {
                self.on_audio(AudioEv::Ended);
            }
        }
    }

    /// What the user has said may change everything: the step being done is finished, but nothing else that was decided without these words
    /// is begun. Drawing and writing on the screen goes on, for it is in nobody's way.
    fn stand_still(&mut self) {
        if let Some(a) = &mut self.acting {
            a.closed = true;
        }
        if self.marking.is_some() {
            return;
        }
        if let Some(a) = self.acting.as_mut().filter(|a| a.running.is_some()) {
            let (flight, rest) = (a.flight, std::mem::take(&mut a.queue));
            if !rest.is_empty() {
                self.leave_out(flight, rest, true);
            }
            return self.announce();
        }
        self.drop_flights(|_| true);
        self.acting = None;
        (self.dirty, self.held) = (false, None);
    }

    /// A question that has to wait until there is a picture.
    pub(super) fn put_off(&mut self, why: &'static str) {
        // new words count more than whatever else there was to ask
        if self.put_off != Some("speech") {
            self.put_off = Some(why);
        }
    }

    /// The newest picture, unless it is from before the session was opened.
    pub(super) fn picture(&self) -> Option<Arc<Frame>> {
        self.store.latest().filter(|f| self.fresh.is_none_or(|t| f.at >= t))
    }

    /// A whole sentence, meant for us. `since`: when the user began it.
    fn on_said(&mut self, words: &str, since: Instant) {
        let now = Instant::now();
        (self.last_voice, self.stopped) = (now, false);
        self.log.ev("said", json!({"text": self.log.private(words)}));
        // a question that came up while the user was talking about something else is not answered by it
        let unseen = self.confirm.as_ref().is_some_and(|c| c.since > since);
        let answers = self.confirm.is_some() && !unseen;
        if !answers && phrases::is_stop(words) {
            say!("■ 已停止");
            return self.stop_task(SAID_STOP);
        }
        let over = !answers && phrases::is_finished(words) && self.acting.is_none();
        if over && !self.teaching() {
            return self.stop_task("用户结束");
        }
        // nothing decided before these words may still be carried out if the request is turning around
        if !answers && phrases::turned_around(words, words.len()) && (self.acting.is_some() || !self.flights.is_empty()) {
            self.log.ev("turned_around", json!({}));
            self.interrupt();
            self.halted = true;
            self.unname();
        }
        self.stand_still();
        let t = &mut self.task;
        if !t.heard.is_empty() {
            t.heard.push('\n');
        }
        t.heard += words;
        (t.last_heard, t.touched, t.finished) = (now, now, None);
        (t.engaged, t.addressed, t.think) = (true, 1.0, false);
        t.spoken_to();
        if answers {
            if phrases::is_confirm(words) {
                return self.answer(true, CONFIRMED);
            }
            if phrases::is_refusal(words) && words.chars().filter(|c| c.is_alphanumeric()).count() <= REFUSAL {
                self.answer(false, "the user refused");
                self.task.finished = Some(now);
                return;
            }
            self.answer(false, "the user did not confirm and said something else");
        } else if unseen {
            self.answer(false, "not confirmed: the user was saying something else when the question came up");
        }
        if self.paused.take().is_some() {
            self.log.ev("resume", json!({}));
            say!("▶ 继续");
        }
        self.ask_quick();
        if over {
            // whether the marks can go now is for the model to say
            self.task.finished = Some(now);
            return;
        }
        self.ask("speech");
    }
}
