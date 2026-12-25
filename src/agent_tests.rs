//! The safety rules of the loop, driven by synthetic events. Requests go to a dead local address, so nothing leaves the machine.
use super::*;
use crate::config::Budget;
use crate::frame::tests::flat;
use crate::auth::Auth;
use crate::key::Key;
use crate::prompts::Case;
use crate::action::ACT;
use crate::displays::View;
use serde_json::Value;
use std::sync::mpsc::{Receiver, channel};

struct Rig {
    a: Agent,
    jobs: Receiver<Job>,
    _ev: mpsc::UnboundedReceiver<Ev>,
    dir: std::path::PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The owner's layout: two 2560x1440 displays side by side, the second one a little lower.
fn two_screens() -> Vec<crate::displays::Display> {
    let d = |x, y, primary| crate::displays::Display { x, y, w: 2560, h: 1440, scale: 100, primary };
    vec![d(0, 0, true), d(2560, 249, false)]
}

fn rig(name: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("sayhand-agent-{name}-{}", std::process::id()));
    let cfg = Config::default();
    let log = Log::open(&dir, true).unwrap();
    let ledger = Ledger::open(&dir.join("costs.jsonl"), Budget { daily_usd: 1.0, total_usd: 0.0 }, Default::default()).unwrap();
    let key = Key::fake("test");
    let vision = Vision { http: crate::vision::client().unwrap(), auth: Auth::Key(key.clone()), provider: cfg.provider.clone(), quality: 85, prompts: Default::default(), case: Case { screens: true, ask_first: true, ..Case::default() }, line: None };
    let vision = Vision { provider: crate::config::Provider { url: "http://127.0.0.1:9/".into(), ..vision.provider.clone() }, ..vision };
    let hearing = Hearing::Always { live: cfg.duplex().unwrap(), key, http: vision.http.clone() };
    let store = Arc::new(FrameStore::default());
    store.push(flat(1920, 1080, 200));
    let ((jtx, jobs), (tx, _ev)) = (channel(), mpsc::unbounded_channel());
    let opts = Opts { source: Source::Mic(String::new()), sim: None, execute: true, early_audio: false, once: None, autostart: false, mic: String::new(), touch: Default::default(), say: Default::default() };
    let generation = Arc::new(AtomicU64::new(1));
    let ours = store.clone();
    let ink = Ink::unseen(move |areas| {
        let r = |a: &annotate::Rf| crate::frame::Rect { x0: a[0] as i32, y0: a[1] as i32, x1: a[2] as i32 + 1, y1: a[3] as i32 + 1 };
        ours.set_ours(&areas.iter().map(r).collect::<Vec<_>>())
    });
    let mut a = Agent::new(Parts { cfg, view: Arc::new(View::new(two_screens(), 0)), log, ledger, vision: Arc::new(vision), store, pages: Default::default(), generation, next: Default::default(), tip: Default::default(), jobs: jtx, tx, ink, opts, hearing });
    a.greeted -= Duration::from_secs(10);
    let (audio_tx, _) = mpsc::unbounded_channel();
    a.session = Some(Session { id: 1, stop: None, audio_tx, _audio: None, _screen: None, up: true, sees: false, notes: mpsc::unbounded_channel().0 });
    Rig { a, jobs, _ev, dir }
}

impl Rig {
    fn hear(&mut self, text: &str, addressed: f64, actionable: f64) {
        self.a.on_heard(text, 0);
        self.a.on_decision(addressed, actionable);
    }
    /// Newest request that carries a screenshot.
    fn flight(&self) -> u64 {
        *self.a.flights.iter().rfind(|(_, f)| !f.quick && !f.used).expect("a request is in flight").0
    }
    fn reply(&mut self, id: u64, action: Action) {
        self.a.on_model(id, (1920, 1080), ModelEv::Call { action, call: String::new() });
    }
    fn done(&mut self, changed: bool) {
        // by then the answer is there completely
        let id = self.a.acting.as_ref().expect("a step is running").flight;
        self.end(id);
        self.hands_done(changed);
    }
    /// The step is done, whatever else the answer may still bring.
    fn hands_done(&mut self, changed: bool) {
        let step = self.a.acting.as_ref().and_then(|a| a.running).expect("a step is running");
        self.a.on_executed(Outcome { step, kind: Kind::Done { changed }, hurried: false, rested: false, drifted: false, started: None, acted: Instant::now() });
    }
    /// The answer has arrived completely.
    fn end(&mut self, id: u64) {
        let executor = self.a.acting.as_ref().is_some_and(|a| a.flight == id && self.a.marking.is_none());
        let calls = if executor { vec![(String::new(), "click".to_string())] } else { vec![] };
        self.a.on_model(id, (1920, 1080), ModelEv::End { ms: 1, usage: json!({}), usd: 0.0, tier: "fast".into(), calls, tokens: 0, place: None });
    }
    /// The answers to one question, all at once.
    fn answers(&mut self, id: u64, all: Vec<Action>) {
        all.into_iter().for_each(|a| self.reply(id, a));
        self.end(id);
    }
    /// Why the newest request with a screenshot was made; None if there is none.
    fn asked(&self) -> Option<&'static str> {
        self.a.flights.values().rfind(|f| !f.quick && !f.used).map(|f| f.why)
    }
    /// Let time pass until something is asked.
    fn wait_for_question(&mut self) -> Option<&'static str> {
        for _ in 0..150 {
            std::thread::sleep(Duration::from_millis(20));
            self.a.on_tick();
            if self.asked().is_some() {
                break;
            }
        }
        self.asked()
    }
    /// Let this much time pass and hear what the marks' targets did meanwhile.
    fn follow(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            while let Ok(e) = self._ev.try_recv() {
                if matches!(e, Ev::Track(_)) {
                    self.a.on(e);
                }
            }
            self.a.on_tick();
        }
    }
    /// The same until something is asked.
    fn follow_until_asked(&mut self) -> Option<&'static str> {
        let until = Instant::now() + Duration::from_secs(5);
        while self.asked().is_none() && Instant::now() < until {
            self.follow(20);
        }
        self.asked()
    }
    fn area(&self, id: &str) -> [i32; 4] {
        self.a.ink.watch.seen().marks.into_iter().find(|m| m.id == id).expect("it is there").area.map(|v| v.round() as i32)
    }
    fn marks(&self) -> Vec<String> {
        self.a.ink.watch.seen().marks.into_iter().map(|m| m.id).collect()
    }
    fn log(&self) -> String {
        self.a.task.prompt("", &self.a.ink.watch.seen())
    }
    /// What a question without a screenshot says.
    fn quick(&self) -> String {
        self.a.task.quick_prompt() + &Agent::quick_marks(&self.a.ink.watch.seen())
    }
    /// What a question with a screenshot says.
    fn full(&self) -> String {
        self.log() + &self.a.marks_text(&self.a.store.latest().unwrap(), (1920, 1080))
    }
    fn presses(&self) -> Vec<String> {
        self.jobs.try_iter().filter_map(|j| if let Job::Do { action, .. } = j { Some(action.describe()) } else { None }).collect()
    }
    /// Pretend the last word was spoken this long ago.
    fn silence(&mut self, ms: u64) {
        self.a.task.last_heard = Instant::now() - Duration::from_millis(ms);
        self.a.on_tick();
    }
}

/// `ms` later, while the user goes on speaking.
fn later_on(r: &mut Rig, ms: u64) {
    if let Some(t) = &mut r.a.task.unseen {
        *t -= Duration::from_millis(ms);
    }
    r.a.on_tick();
}

fn looking(r: &Rig) -> usize {
    r.a.flights.values().filter(|f| !f.quick).count()
}

#[tokio::test]
async fn a_long_request_is_looked_at_before_it_ends() {
    let mut r = rig("meanwhile");
    r.watching();
    // Live says all the time that nothing can be done yet, and that it takes planning
    let say = |r: &mut Rig, text: &str| {
        r.a.on_heard(text, 0);
        r.a.on_listen(ListenEv::Decision { addressed: 0.99, actionable: 0.02, think: true });
        r.a.on_tick();
    };
    say(&mut r, "帮我去查一下");
    assert_eq!(looking(&r), 0, "a moment for the next words");
    later_on(&mut r, 1000);
    assert_eq!((r.asked(), looking(&r)), (Some("meanwhile"), 1));
    let id = r.flight();
    assert!(!r.a.flights[&id].think, "the first step is to come soon");
    later_on(&mut r, 5000);
    assert_eq!(looking(&r), 1, "nothing new was said");
    r.answers(id, vec![Action::Wait { on: WaitFor::User }]);
    later_on(&mut r, 5000);
    assert_eq!(looking(&r), 0, "still nothing new");
    say(&mut r, "，就是那个，最近大家都在说的");
    later_on(&mut r, 600);
    assert_eq!(looking(&r), 0);
    later_on(&mut r, 400);
    let id = r.flight();
    say(&mut r, "，那个新出的显卡");
    r.reply(id, Action::OpenApp { name: "Google Chrome".into() });
    assert!(r.a.acting.is_some(), "it begins although the sentence goes on");
    say(&mut r, "到底值不值得买");
    later_on(&mut r, 1500);
    assert_eq!(looking(&r), 1, "whoever is at work sees the words with the next question");
    r.done(true);
    assert_eq!(r.asked(), Some("next step"));
    assert!(r.a.flights[&r.flight()].think, "now it is planned");
    assert!(r.a.task.unseen.is_none());
}

#[tokio::test]
async fn questions_while_somebody_speaks_have_their_limits() {
    let ready = |name: &str, addressed: f64| {
        let mut r = rig(name);
        r.hear("帮我去查一下", addressed, 0.02);
        r
    };
    let mut r = ready("meanwhile-off", 0.99);
    r.a.cfg.live.ask_every_ms = 0;
    later_on(&mut r, 60_000);
    assert_eq!(looking(&r), 0, "switched off");
    let mut r = ready("meanwhile-others", 0.3);
    later_on(&mut r, 60_000);
    assert_eq!(looking(&r), 0, "people talking to each other");
    // no more at once than the settings say, and the words are not forgotten
    let mut r = ready("meanwhile-many", 0.99);
    for i in 0..5 {
        later_on(&mut r, 1500);
        assert_eq!(looking(&r), (i + 1).min(3));
        r.hear("还有显卡的价格", 0.99, 0.02);
    }
    assert!(!r.a.dirty);
    let oldest = *r.a.flights.iter().find(|(_, f)| !f.quick).unwrap().0;
    r.answers(oldest, vec![Action::Wait { on: WaitFor::User }]);
    later_on(&mut r, 0);
    assert_eq!(looking(&r), 3);
    // a question before a risky step stays until it is answered
    let mut r = ready("meanwhile-confirm", 0.99);
    later_on(&mut r, 1500);
    let id = r.flight();
    r.answers(id, vec![Action::AskConfirm { what: "删除".into() }]);
    r.hear("嗯那个就是", 0.99, 0.02);
    later_on(&mut r, 60_000);
    assert!(r.a.confirm.is_some() && looking(&r) == 0);
}

#[tokio::test]
async fn words_for_us_and_steps_to_do_have_thresholds_of_their_own() {
    for (addressed, actionable, asks) in [(0.6, 0.3, true), (0.6, 0.29, false), (0.59, 0.9, false)] {
        let mut r = rig("gates");
        r.hear("帮我去查一下", addressed, actionable);
        assert_eq!(r.asked().is_some(), asks, "{addressed} {actionable}");
    }
}

#[tokio::test]
async fn without_quick_questions_the_marks_still_go() {
    let mut r = teach("noquick");
    r.wait_for_question();
    r.a.flights.clear();
    r.a.cfg.model.quick = false;
    // a sentence of its own
    r.a.task.last_heard -= Duration::from_secs(1);
    r.hear("好了", 0.9, 0.1);
    r.silence(500);
    assert!(r.a.task.finished.is_some() && r.asked() == Some("speech"));
}

/// A picture of the second display, as the capture thread would deliver it.
fn second() -> Frame {
    Frame { x: 2560, y: 249, display: 1, ..flat(2560, 1440, 90) }
}

#[tokio::test]
async fn the_model_can_look_at_the_other_display_and_click_there() {
    let mut r = rig("switch");
    r.hear("点一下记事本的文件菜单", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::SwitchDisplay { screen: 2 });
    assert_eq!(r.a.view.want(), 1);
    assert!(r.presses().is_empty() && r.a.acting.is_none());
    r.a.store.push(second());
    r.a.on_tick();
    let id = r.flight();
    assert_eq!(r.a.flights[&id].basis.frame.display, 1, "the new question shows the second display");
    // a point on the picture of the second display lands on the second display
    r.reply(id, Action::Click { x: 960, y: 540 });
    assert_eq!(r.presses(), ["click(3840, 969)"]);
    let p = r.a.task.prompt(&crate::displays::layout(&r.a.view.displays(), 1), &Default::default());
    assert!(p.starts_with("Screens: ") && p.contains("You see screen 2") && p.contains("switch_display(2) -> done"), "{p}");
    r.reply(id, Action::SwitchDisplay { screen: 7 });
}

#[tokio::test]
async fn a_window_opening_on_the_other_display_moves_the_view() {
    let mut r = rig("follow");
    r.hear("打开记事本", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::OpenApp { name: "记事本".into() });
    r.done(true);
    let old = r.flight();
    // Notepad came up on the second display
    r.a.store.push(second());
    r.a.on_tick();
    assert!(!r.a.flights.contains_key(&old), "the question about the old display is dropped");
    let new = r.flight();
    assert_eq!(r.a.flights[&new].basis.frame.display, 1);
    assert!(r.log().contains("the view moved to screen 2"));
}

#[tokio::test]
async fn the_same_place_can_be_pressed_on_and_on_and_the_model_hears_how_often() {
    let mut r = rig("repeat");
    r.hear("把记事本调出来", 0.9, 0.9);
    for i in 0..6 {
        let id = r.flight();
        r.reply(id, Action::Click { x: 1142, y: 1063 + i });
        assert_eq!(r.presses().len(), 1, "nobody stops it");
        r.done(false);
        let last = r.a.task.steps.last().unwrap();
        assert_eq!(last.result, if i == 0 { "done".into() } else { format!("done; you have pressed at this place {} times now", i + 1) });
        assert!(r.a.task.finished.is_none() && r.asked() == Some("next step"));
    }
    // another place is another matter
    let id = r.flight();
    r.reply(id, Action::Click { x: 200, y: 300 });
    r.done(false);
    assert_eq!(r.a.task.steps.last().unwrap().result, "done");
}

#[tokio::test]
async fn talk_between_people_asks_nothing() {
    let mut r = rig("chatter");
    r.hear("你晚上想吃什么", 0.1, 0.0);
    r.silence(2000);
    assert!(r.a.flights.is_empty());
    r.silence(9000);
    assert!(r.a.task.heard.is_empty(), "forgotten");
}

#[tokio::test]
async fn first_answer_wins_and_older_ones_are_dropped() {
    let mut r = rig("first");
    r.hear("打开记事本", 0.9, 0.9);
    let quick = *r.a.flights.iter().find(|(_, f)| f.quick).expect("quick question").0;
    let full = r.flight();
    r.reply(quick, Action::OpenApp { name: "记事本".into() });
    r.reply(full, Action::Click { x: 5, y: 5 });
    r.reply(quick, Action::OpenApp { name: "记事本".into() });
    assert_eq!(r.presses(), ["open_app(\"记事本\")"]);
    r.done(true);
    assert!(r.a.acting.is_none() && r.flight() > full, "looks again after the step");
}

#[tokio::test]
async fn correction_cancels_what_was_decided() {
    let mut r = rig("correct");
    r.hear("打开记事本", 0.9, 0.9);
    let (old, g) = (r.flight(), r.a.generation.load(Ordering::Relaxed));
    r.a.on_heard("，哦不对", 0);
    assert!(r.a.generation.load(Ordering::Relaxed) > g, "executor stop");
    r.reply(old, Action::Click { x: 5, y: 5 });
    assert!(r.presses().is_empty());
    assert!(r.flight() > old, "asks again with the new words");
}

#[tokio::test]
async fn takeover_pauses_until_new_speech() {
    let mut r = rig("takeover");
    r.hear("点一下确定", 0.9, 0.9);
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_none(), "nothing was going on yet, so there is nothing to pause");
    let id = r.flight();
    r.reply(id, Action::Click { x: 5, y: 5 });
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_some() && r.a.flights.is_empty());
    let step = r.a.acting.as_ref().unwrap().running.unwrap();
    r.a.on_executed(Outcome { step, kind: Kind::Aborted { typed: 0 }, hurried: false, rested: false, drifted: false, started: None, acted: Instant::now() });
    r.hear("按钮", 0.9, 0.9);
    r.a.on_tick();
    assert!(r.a.flights.is_empty(), "the tail of the same sentence does not resume");
    r.a.paused.as_mut().unwrap().0 -= Duration::from_secs(2);
    r.hear("继续", 0.9, 0.1);
    assert!(r.a.paused.is_none());
    r.silence(800);
    assert!(r.log().contains("the user took over"));
    r.flight();
}

#[tokio::test]
async fn touching_the_mouse_while_nothing_is_going_on_is_no_takeover() {
    let mut r = rig("resting");
    r.a.practice = true;
    r.hear("打开记事本", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::OpenApp { name: "记事本".into() });
    r.done(false);
    r.a.flights.clear();
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_none(), "the step is done and nothing else is planned");

    let mut r = rig("waiting");
    r.hear("打开记事本", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::OpenApp { name: "记事本".into() });
    r.done(true);
    r.a.flights.retain(|_, f| !f.quick);
    let id = r.flight();
    r.reply(id, Action::Wait { on: WaitFor::User });
    r.a.on_model(id, (1920, 1080), ModelEv::End { ms: 1, usage: json!({}), usd: 0.0, tier: "fast".into(), calls: vec![], tokens: 0, place: None });
    r.a.flights.clear();
    r.a.on_guard(GuardEv::Takeover(Touch::Key));
    assert!(r.a.paused.is_none(), "the model itself waits for the user");
}

#[tokio::test]
async fn the_microphone_keeps_running_while_paused() {
    let mut r = rig("pausedmic");
    r.hear("点一下确定", 0.9, 0.9);
    r.reply(r.flight(), Action::Click { x: 5, y: 5 });
    r.a.on_guard(GuardEv::Takeover(Touch::Wheel));
    let quiet = r.a.monitor.live_line(true);
    (0..5).for_each(|_| r.a.on_audio(AudioEv::Level(0.3)));
    assert_ne!(r.a.monitor.live_line(true), quiet, "the bar still moves");
    assert_eq!(r.a.mic_stats.0, 5);
}

#[tokio::test]
async fn the_newest_words_always_get_a_quick_question() {
    let mut r = rig("newest");
    r.a.cfg.model.max_parallel = 2;
    for w in ["帮我打开", "记", "事", "本"] {
        r.hear(w, 0.9, 0.1);
    }
    let quick: Vec<_> = r.a.flights.values().filter(|f| f.quick).map(|f| f.known.heard).collect();
    let full = r.a.task.heard.len();
    assert_eq!(quick, [full - 3, full]);
}

#[tokio::test]
async fn irreversible_step_waits_for_a_clear_yes() {
    for (words, yes) in [("确认。", true), ("不确认", false), ("算了，不要发", false)] {
        let mut r = rig(if yes { "yes" } else { "no" });
        r.hear("把这条消息发出去", 0.95, 0.0);
        r.silence(800);
        let id = r.flight();
        r.reply(id, Action::AskConfirm { what: "发送消息".into() });
        r.reply(id, Action::Click { x: 5, y: 5 });
        r.a.on_guard(GuardEv::Takeover(Touch::Button));
        r.silence(3000);
        assert!(r.a.flights.is_empty() && r.presses().is_empty(), "nothing happens while waiting");
        r.hear(words, 0.9, 0.9);
        assert!(r.a.confirm.is_some(), "waits for the end of the phrase");
        r.silence(500);
        assert!(r.a.confirm.is_none());
        assert_eq!(!r.a.flights.is_empty(), yes, "{words}");
        assert_eq!(r.log().contains("the user confirmed"), yes, "{words}");
    }
    let mut r = rig("key");
    r.a.on_guard(GuardEv::Confirm);
    r.hear("把这条消息发出去", 0.95, 0.0);
    r.silence(800);
    let id = r.flight();
    r.reply(id, Action::AskConfirm { what: "发送消息".into() });
    r.a.on_guard(GuardEv::Confirm);
    assert!(r.log().contains("the user confirmed") && !r.a.flights.is_empty());
}

#[tokio::test]
async fn stop_and_done_clear_the_log() {
    let mut r = rig("stop");
    r.hear("打开记事本", 0.9, 0.9);
    let id = r.flight();
    r.a.on_guard(GuardEv::Stop);
    r.reply(id, Action::Click { x: 5, y: 5 });
    r.a.on_heard("然后", 0);
    assert!(r.a.task.heard.is_empty() && r.presses().is_empty(), "leftover words of the stopped sentence are ignored");

    let mut r = rig("done");
    r.hear("打开记事本", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Done);
    r.a.flights.clear();
    r.a.task.finished = Some(Instant::now() - Duration::from_secs(4));
    r.silence(3500);
    assert!(r.a.task.heard.is_empty());

    let mut r = rig("spoken");
    r.hear("打开记事本", 0.9, 0.9);
    r.a.task.last_heard -= Duration::from_secs(1);
    r.a.on_heard("停。", 0);
    r.silence(500);
    assert!(r.a.flights.is_empty() && r.a.task.heard.is_empty());
}

/// A task in which something has been typed, and the question that follows.
fn typed(name: &str) -> Rig {
    let mut r = rig(name);
    r.hear("在记事本里写上你好", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![Action::Type { text: "你好".into() }]);
    r.done(true);
    assert_eq!(r.asked(), Some("next step"));
    r
}

/// Let the time after which a finished task is forgotten go by.
fn later(r: &mut Rig) {
    r.a.task.finished = r.a.task.finished.map(|_| Instant::now() - Duration::from_secs(4));
    r.silence(4000);
}

#[tokio::test]
async fn done_after_typing_ends_the_task() {
    let mut r = typed("typed");
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    assert!(r.a.task.finished.is_some(), "nothing was said since the question");
    r.silence(800);
    assert!(r.asked().is_none(), "and nobody looks again");
    later(&mut r);
    assert!(r.a.task.heard.is_empty() && r.a.task.steps.is_empty(), "the next task starts without the old words and steps");
    r.hear("打开计算器", 0.9, 0.9);
    let text = r.full();
    assert!(text.contains("打开计算器") && !text.contains("你好"), "{text}");
}

#[tokio::test]
async fn an_answer_after_typing_ends_the_task_and_can_be_shown_again() {
    let mut r = typed("typedreply");
    let id = r.flight();
    r.answers(id, vec![say_so("写好了，在第一行", true)]);
    assert!(r.a.task.finished.is_some());
    // our own look at the text does not take the task up again
    assert_eq!(r.wait_for_question(), Some(REVIEW));
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    later(&mut r);
    assert!(r.a.task.heard.is_empty() && r.a.task.steps.is_empty() && r.marks() == ["r1"], "the answer can still be read");
    r.a.on_guard(GuardEv::Close("r1".into()));
    std::thread::sleep(Duration::from_millis(60));
    r.hear("刚才说的啥", 0.9, 0.1);
    let text = r.quick();
    assert!(text.contains("Texts you wrote that are gone") && text.contains("写好了"), "{text}");
}

#[tokio::test]
async fn done_from_before_a_correction_does_not_end_the_task_but_a_later_one_does() {
    let mut r = typed("typedfix");
    let old = r.flight();
    r.hear("不对，写再见", 0.9, 0.9);
    r.reply(old, Action::Done);
    assert!(r.a.task.finished.is_none(), "decided before the correction");
    let id = r.flight();
    assert!(id != old && r.full().contains("不对，写再见"));
    r.answers(id, vec![Action::Type { text: "再见".into() }]);
    r.done(true);
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    assert!(r.a.task.finished.is_some());
}

#[tokio::test]
async fn words_that_may_belong_to_a_dictation_keep_the_task_going() {
    let mut r = typed("dictation");
    let id = r.flight();
    r.a.on_heard("吧", 0);
    r.answers(id, vec![Action::Done]);
    assert!(r.a.task.finished.is_none(), "the model has not read that word yet");
    r.silence(800);
    let new = r.flight();
    assert!(new != id && r.a.flights[&new].known.heard == r.a.task.heard.len(), "it is asked again with it");
    r.answers(new, vec![Action::Done]);
    assert!(r.a.task.finished.is_some());
}

#[tokio::test]
async fn done_before_the_typing_shows_gets_another_look() {
    let mut r = rig("typing");
    r.hear("在记事本里写上你好", 0.9, 0.9);
    let id = r.flight();
    // both in one answer: the keys are still being pressed
    r.answers(id, vec![Action::Type { text: "你好".into() }, Action::Done]);
    assert!(r.a.task.finished.is_none() && r.a.acting.is_some());
    r.done(false);
    assert_eq!(r.asked(), Some("next step"), "the model sees what has become of it");
    assert!(r.log().contains("type_text(\"你好\") -> done") && !r.log().contains("changed"), "whether it helped is for the model to see: {}", r.log());
    let id = r.flight();
    r.answers(id, vec![Action::Type { text: "你好".into() }]);
    r.done(true);
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    assert!(r.a.task.finished.is_some());
}

#[tokio::test]
async fn what_the_model_notes_is_there_for_all_later_steps() {
    let mut r = rig("notes");
    r.hear("帮我查一下这个模型的推理强度", 0.9, 0.9);
    let step = |r: &mut Rig, all: Vec<Action>| {
        let id = r.flight();
        r.answers(id, all);
        r.hands_done(true);
    };
    let long = "settings page has no such entry, not in the model list either; ruled out: settings, about page. next: the config file under the user folder, then the provider's web site";
    step(&mut r, vec![Action::Click { x: 300, y: 400 }, Action::Task { name: Some("查推理强度".into()) }]);
    step(&mut r, vec![Action::Hotkey { keys: "win+r".into() }, Action::TakeNote { text: long.into() }]);
    step(&mut r, vec![Action::Click { x: 900, y: 400 }]);
    let text = r.log();
    assert!(text.contains(&format!("take_note({long:?}) -> kept")), "whole, two steps later: {text}");
    assert!(text.contains("task(\"查推理强度\") -> ") && text.contains("hotkey(win+r) -> done"), "{text}");
    assert!(!r.quick().contains("take_note") && !r.quick().contains("推理强度\")"), "a question about opening apps does not need them: {}", r.quick());
    assert_eq!(r.a.task.acts(), 3, "they are no steps of the work");
}

#[tokio::test]
async fn a_task_without_any_effect_is_only_ended_by_the_model() {
    let mut r = rig("stuck");
    r.hear("点一下确定", 0.9, 0.9);
    for n in 0..45 {
        let id = r.flight();
        assert!(!r.a.flights[&id].think, "{n}");
        r.reply(id, Action::Click { x: 5 + 40 * n, y: 5 });
        r.done(false);
    }
    assert_eq!(r.presses().len(), 45);
    let id = r.flight();
    r.answers(id, vec![say_so("点了很多地方都没有反应", true)]);
    assert!(r.a.task.finished.is_some());
}

#[tokio::test]
async fn a_question_gets_an_answer_and_that_can_end_the_task() {
    let mut r = rig("reply");
    r.hear("这个页面里哪个模型最便宜", 0.9, 0.3);
    r.silence(800);
    let id = r.flight();
    r.answers(id, vec![say_so("最便宜的是 SDXL", false)]);
    assert!(r.a.task.finished.is_none());
    assert!(r.a.task.steps.last().unwrap().private, "the answer is not written to the log file");
    assert_eq!(r.wait_for_question(), Some("next step"), "the task goes on");
    let text = r.full();
    assert!(text.contains("reply \"r1\" (finished=false) -> shown to the user") && text.contains("\"r1\": white reply on dark, line 1 \"最便宜的是 SDXL\""), "{text}");
    let id = r.flight();
    r.answers(id, vec![say_so("每张图约 0.2 分钱", true)]);
    assert!(r.a.task.finished.is_some());
    assert_eq!(r.marks(), ["r1", "r2"], "both are on the screen");
    assert!(r.presses().is_empty(), "nothing was pressed for it");
}

fn say_so(text: &str, finished: bool) -> Action {
    Action::Reply { near: None, look: Look::default(), stay: Stay::Long, text: text.into(), finished }
}

fn label(id: &str, x: i32, y: i32, text: &str) -> Action {
    Action::Label { id: id.into(), x, y, with: None, look: Look::default(), stay: Stay::Keep, text: text.into() }
}

fn draw(id: &str, pen: Pen, points: &[(i32, i32)]) -> Action {
    Action::Draw { id: id.into(), pen, look: Look::default(), stay: Stay::Keep, text: String::new(), points: points.into() }
}

/// "怎么改分辨率": a circle, a label, and the user's turn.
fn teach(name: &str) -> Rig {
    let mut r = rig(name);
    r.hear("怎么改分辨率", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![draw("c1", Pen::Circle, &[(400, 300), (500, 340)]), label("t1", 520, 300, "先点这里"), Action::Wait { on: WaitFor::User }]);
    r
}

#[tokio::test]
async fn several_marks_of_one_answer_are_drawn_and_checked_once() {
    let mut r = teach("marks");
    assert_eq!(r.marks(), ["c1", "t1"]);
    assert!(r.log().contains("1. draw \"c1\", label \"t1\" -> done"), "{}", r.log());
    assert_eq!(r.a.task.acts(), 0, "drawing is no step of the task");
    assert!(r.asked().is_none(), "not before everything is written");
    assert_eq!(r.wait_for_question(), Some(REVIEW));
    assert!(r.a.ink.watch.seen().settled_at.unwrap() < Instant::now());
    let text = r.a.marks_text(&r.a.store.latest().unwrap(), (1920, 1080));
    assert!(text.contains("\"t1\": white label on dark, line 1 \"先点这里\", from (520, 300) to ("), "{text}");
    assert!(r.a.notes(REVIEW, None, false).contains("你的标注画好了"), "in the words of the user's own file");
    // it finds something to correct, and sees what has become of that
    let id = r.flight();
    r.answers(id, vec![Action::MoveMark { id: "t1".into(), x: 520, y: 380 }]);
    assert_eq!(r.wait_for_question(), Some(REVIEW));
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    assert!(r.wait_for_question().is_none(), "until it says that all is well");
    assert_eq!(r.a.ink.watch.cover_at(530, 390).as_deref(), Some("t1"));
}

#[tokio::test]
async fn a_check_and_a_paused_task_can_draw_but_not_press() {
    let mut r = teach("onlymarks");
    r.wait_for_question();
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 450, y: 320 }]);
    assert!(r.presses().is_empty(), "a look at the marks does nothing else");
    assert!(r.wait_for_question().is_none());

    let mut r = rig("pausedmarks");
    r.hear("点一下确定然后告诉我结果", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Click { x: 5, y: 5 });
    r.done(true);
    let id = r.flight();
    r.presses();
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_some());
    r.a.on_model(id, (1920, 1080), ModelEv::Growing { action: label("t1", 300, 300, "已经") });
    r.a.on_guard(GuardEv::Takeover(Touch::Key));
    r.reply(id, label("t1", 300, 300, "已经好了"));
    r.reply(id, Action::Click { x: 50, y: 50 });
    r.end(id);
    assert!(r.presses().is_empty() && r.a.paused.is_some(), "the user has the mouse");
    assert_eq!(r.marks(), ["t1"], "but writing is in nobody's way");
}

#[tokio::test]
async fn after_drawing_nothing_is_pressed_without_a_new_look() {
    let mut r = rig("drawclick");
    r.hear("圈出保存按钮再点它", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![draw("c1", Pen::Circle, &[(400, 300), (500, 340)]), Action::Click { x: 450, y: 320 }]);
    assert!(r.presses().is_empty());
    assert_eq!(r.wait_for_question(), Some("next step"));
    let id = r.flight();
    assert_eq!(r.a.flights[&id].basis.marks, r.a.ink.watch.rev());
    r.reply(id, Action::Click { x: 450, y: 320 });
    assert_eq!(r.presses(), ["click(450, 320)"]);
    let step = r.a.acting.as_ref().and_then(|a| a.running).unwrap();
    r.a.on_executed(Outcome { step, kind: Kind::Covered("t1".into()), hurried: false, rested: false, drifted: false, started: None, acted: Instant::now() });
    assert!(r.log().contains("your own mark \"t1\" lies over the target"), "{}", r.log());
    assert_eq!(r.asked(), Some("stale"));
}

#[tokio::test]
async fn marks_grow_while_the_answer_arrives_and_half_ones_do_not_stay() {
    let mut r = rig("grow");
    r.hear("这是什么", 0.9, 0.9);
    let id = r.flight();
    let part = |r: &mut Rig, a| r.a.on_model(id, (1920, 1080), ModelEv::Growing { action: a });
    part(&mut r, say_so("这是", false));
    part(&mut r, say_so("这是一张价", false));
    std::thread::sleep(Duration::from_millis(100));
    let first = r.a.ink.watch.seen().marks;
    assert_eq!((first.len(), first[0].text.as_str()), (1, "这是一张价"), "one text, not two");
    r.reply(id, say_so("这是一张价目表", false));
    part(&mut r, draw("u", Pen::Line, &[(1, 1), (90, 90)]));
    r.a.on_heard("，哦不对", 0);
    std::thread::sleep(Duration::from_millis(100));
    let now = r.a.ink.watch.seen();
    assert_eq!(now.marks.iter().map(|m| (m.id.as_str(), m.text.as_str())).collect::<Vec<_>>(), [("r1", "这是一张价目表")], "the line was never finished");
    assert!(now.marks[0].area[..2] == first[0].area[..2], "it stays where it began");
    assert!(r.a.marking.is_none() && r.flight() > id);
}

#[tokio::test]
async fn points_land_on_the_display_the_picture_shows() {
    let mut r = rig("second");
    r.a.store.push(second());
    r.a.on_tick();
    r.hear("这个怎么用", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![label("t1", 960, 540, "这里"), say_so("就是这里", true)]);
    let a = |i: usize| r.a.ink.watch.seen().marks[i].area;
    assert_eq!(a(0)[..2], [2560.0 + 1280.0, 249.0 + 720.0], "scaled up and moved over");
    assert!(a(1)[0] >= 2560.0 && a(1)[1] >= 249.0 && a(1)[2] <= 5120.0, "the free place is on it too: {:?}", a(1));
    let overlap = a(0)[0] < a(1)[2] && a(1)[0] < a(0)[2] && a(0)[1] < a(1)[3] && a(1)[1] < a(0)[3];
    assert!(!overlap, "and not on the label");
}

#[tokio::test]
async fn a_click_of_the_user_brings_the_next_step() {
    let mut r = teach("nextstep");
    r.wait_for_question();
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    // long after the task would have been forgotten
    r.a.task.finished = Some(Instant::now() - Duration::from_secs(20));
    r.silence(20_000);
    assert_eq!(r.a.task.heard, "怎么改分辨率", "the marks still show the user what to do");
    // people talk meanwhile
    r.hear("晚上吃什么", 0.1, 0.0);
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_none() && r.marks() == ["c1", "t1"], "a click pauses nothing and wipes nothing");
    let mut f = flat(1920, 1080, 200);
    crate::frame::tests::paint(&mut f, crate::frame::Rect { x0: 900, y0: 200, x1: 1500, y1: 900 }, 40);
    r.a.store.push(f);
    assert_eq!(r.wait_for_question(), Some(CLICKED));
    assert_eq!(r.a.task.heard, "怎么改分辨率", "talk that was not meant for us is not sent");
    assert!(r.a.notes(CLICKED, None, false).contains("用户刚才自己动了手"));
    // the model is told which text a window may have opened under
    let hides = |r: &Rig, x0: i32| {
        let mut f = flat(1920, 1080, 200);
        crate::frame::tests::paint(&mut f, crate::frame::Rect { x0, y0: 200, x1: 1500, y1: 900 }, 40);
        r.a.marks_text(&f, (1920, 1080)).contains("so it may hide something now")
    };
    assert!(hides(&r, 510) && !hides(&r, 900));
    let id = r.flight();
    r.answers(id, vec![Action::Erase { id: "all".into(), only: false }, label("t2", 920, 400, "再选这一项"), Action::Wait { on: WaitFor::User }]);
    assert_eq!(r.marks(), ["t2"]);
    // a click that changes nothing on the screen costs nothing
    r.wait_for_question();
    r.a.flights.clear();
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    std::thread::sleep(REACTED);
    assert!(r.wait_for_question().is_none());
}

/// The user does one step after the other without a word, and is shown the next one each time.
#[tokio::test]
async fn whoever_follows_is_shown_one_step_after_the_other() {
    let mut r = rig("guided");
    r.a.cfg.model.quick = false;
    r.hear("教我怎么改电脑的名字", 0.9, 0.9);
    let id = r.flight();
    // a short line below the button; what a line under words means is no pointing finger, so the user's turn has to be remembered
    r.answers(id, vec![label("t1", 520, 300, "点这里"), Action::Wait { on: WaitFor::Step }]);
    r.a.on_tick();
    assert_eq!(r.tag(), ("等待用户操作", true));
    assert_eq!(r.wait_for_question(), Some(REVIEW));
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    assert!(r.a.task.finished.is_none() && r.a.task.step, "the marks are fine; that is not the end of it");
    for n in 0..8 {
        r.a.on_guard(GuardEv::Takeover(if n % 2 == 0 { Touch::Button } else { Touch::Key }));
        assert!(r.a.paused.is_none(), "it is the user's turn anyway");
        assert_eq!(r.wait_for_question(), Some(CLICKED), "{n}");
        let id = r.flight();
        r.answers(id, vec![label("t1", 520, 300 + 5 * n, "再点这里"), Action::Wait { on: WaitFor::Step }]);
        r.a.look = None; // it would look whether that can be read
    }
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    r.wait_for_question();
    let id = r.flight();
    r.answers(id, vec![Action::Erase { id: "all".into(), only: false }, Action::Done]);
    assert!(r.marks().is_empty() && r.a.task.finished.is_some() && !r.a.task.step);
    r.a.look = None;
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.look.is_none(), "and after that a click is just a click");
}

/// Somebody who types is asked about when they have stopped, not after every letter.
#[tokio::test]
async fn typing_is_looked_at_when_it_is_over() {
    let mut r = rig("typed-step");
    r.a.cfg.model.quick = false;
    r.hear("教我怎么改电脑的名字", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![Action::Wait { on: WaitFor::Step }]);
    // long after the last word
    r.a.task.silence_looks = SILENCE_LOOKS;
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(700) {
        r.a.on_guard(GuardEv::Takeover(Touch::Key));
        r.a.on_tick();
        assert!(r.asked().is_none());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.wait_for_question(), Some(CLICKED));
    assert!(t.elapsed() > Duration::from_millis(1500), "{:?}", t.elapsed());
}

#[tokio::test]
async fn marks_go_with_the_window_and_the_model_is_asked_only_when_that_fails() {
    use crate::track::tests::{load, window};
    let mut r = rig("follow");
    r.a.store.push(window("prices_down", (200, 100)));
    r.hear("哪个最便宜，指给我看", 0.9, 0.9);
    let id = r.flight();
    // the cheapest price, an arrow to it from its label, and an answer in a corner
    r.answers(id, vec![
        draw("c1", Pen::Circle, &[(848, 556), (916, 588)]),
        label("t1", 1200, 700, "就是这个"),
        draw("a1", Pen::Arrow, &[(1195, 710), (935, 580)]),
        say_so("飞白最便宜", false),
        Action::Wait { on: WaitFor::User },
    ]);
    assert_eq!(r.wait_for_question(), Some(REVIEW));
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    let was = ["c1", "t1", "a1", "r1"].map(|m| r.area(m));
    // the user drags the window; the marks catch up without asking anybody
    let drag: Vec<Frame> = (1..6).map(|i| window("prices_down", (200 - 20 * i, 100 + 15 * i))).collect();
    for f in drag {
        r.a.store.push(Frame { at: Instant::now(), ..f });
        r.follow(40);
    }
    r.follow(1500);
    let now = ["c1", "t1", "a1", "r1"].map(|m| r.area(m));
    let by = |a: [i32; 4], x, y| [a[0] + x, a[1] + y, a[2] + x, a[3] + y];
    assert_eq!(now, [by(was[0], -100, 75), by(was[1], -100, 75), by(was[2], -100, 75), was[3]], "an answer stays where it is");
    assert!(r.asked().is_none());
    let text = r.a.marks_text(&r.a.store.latest().unwrap(), (1920, 1080));
    let line = |id: &str| text.lines().find(|l| l.contains(id)).unwrap().to_string();
    assert!(!line("\"t1\"").contains("has changed") && !text.contains("not there any more"), "it went along: {text}");
    assert!(line("\"r1\"").contains("has changed"), "the window has moved away from under it: {text}");
    // the window is closed: now somebody has to look
    let t = Instant::now();
    r.a.store.push(load("desktop"));
    assert_eq!(r.follow_until_asked(), Some(LOST));
    assert!(t.elapsed() < Duration::from_millis(2500), "soon: {:?}", t.elapsed());
    let text = r.a.marks_text(&r.a.store.latest().unwrap(), (1920, 1080));
    assert!(text.lines().any(|l| l.contains("\"c1\"") && l.contains("What it pointed at is not there any more")), "{text}");
    let id = r.flight();
    r.reply(id, Action::Click { x: 100, y: 100 });
    assert!(r.presses().is_empty(), "it may only draw");
    r.answers(id, vec![Action::Wait { on: WaitFor::User }]);
    r.follow(1500);
    assert!(r.asked().is_none(), "asked once");
}

#[tokio::test]
async fn a_look_that_has_seen_the_loss_is_enough() {
    use crate::track::tests::{load, window};
    let mut r = rig("lostclick");
    r.a.store.push(window("prices_down", (200, 100)));
    r.hear("怎么看详情", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![draw("c1", Pen::Circle, &[(848, 556), (916, 588)]), Action::Wait { on: WaitFor::User }]);
    r.wait_for_question();
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    r.follow(200);
    // the click of the user leads to another page, and the model is shown that anyway
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    r.a.store.push(load("calendar"));
    assert_eq!(r.follow_until_asked(), Some(CLICKED));
    let id = r.flight();
    r.answers(id, vec![Action::Erase { id: "all".into(), only: false }, label("t2", 920, 400, "再选这一项"), Action::Wait { on: WaitFor::User }]);
    r.follow(1500);
    assert!(r.marks() == ["t2"]);
}

#[tokio::test]
async fn wiping_and_showing_again_need_no_look_at_the_screen() {
    let mut r = rig("wipe");
    r.hear("擦掉", 0.9, 0.1);
    assert!(r.a.flights.is_empty(), "nothing there");
    let mut r = teach("wipe2");
    r.wait_for_question();
    r.a.flights.clear();
    r.hear("擦掉吧", 0.9, 0.1);
    let quick = *r.a.flights.iter().find(|(_, f)| f.quick).expect("a quick question").0;
    r.answers(quick, vec![Action::Erase { id: "all".into(), only: true }]);
    assert!(r.marks().is_empty() && r.a.task.finished.is_some() && r.a.flights.is_empty());
    // the end of the sentence arrives late: that is no new request
    r.hear("。", 0.9, 0.9);
    r.silence(800);
    assert!(r.a.task.finished.is_some() && r.a.flights.is_empty());
    r.a.task.steps.push(Step::plain(9, "type_text(\"走\")", "", "done"));
    r.hear("吧", 0.9, 0.9);
    assert!(r.a.task.finished.is_none(), "but it may belong to a dictation");
    r.a.stop_task("完成");
    r.hear("啥", 0.9, 0.1);
    r.hear("刚才说的啥", 0.9, 0.1);
    let text = r.quick();
    assert!(text.contains("Texts you wrote that are gone") && text.contains("\"先点这里\""), "known although the task is over: {text}");
    let quick = *r.a.flights.iter().rfind(|(_, f)| f.quick).expect("a quick question").0;
    r.answers(quick, vec![Action::ShowAgain { id: "t1".into() }]);
    assert_eq!(r.marks(), ["t1"]);
    assert!(r.a.task.finished.is_some() && r.log().contains("show_again(\"t1\") -> shown to the user"));
}

#[tokio::test]
async fn the_log_does_not_repeat_what_is_on_the_screen_but_every_change() {
    let mut r = rig("short");
    r.hear("哪个最便宜，圈出来", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::Scroll { x: 900, y: 500, down: true, notches: 3 });
    r.done(true);
    let id = r.flight();
    r.answers(id, vec![draw("c1", Pen::Circle, &[(400, 300), (500, 340)]), label("t1", 520, 300, "先看这里"), say_so("到目前为止是飞白", false)]);
    let mark = |r: &mut Rig, all: Vec<Action>| {
        let id = r.wait_for_question().map(|_| r.flight()).unwrap();
        r.answers(id, all);
    };
    let text = r.full();
    assert!(text.contains("2. draw \"c1\", label \"t1\" -> done\n3. reply \"r1\" (finished=false) -> shown to the user"), "{text}");
    assert_eq!((text.matches("先看这里").count(), text.matches("到目前为止是飞白").count()), (1, 1), "each text once: {text}");
    assert!(text.contains("line 1 \"先看这里\", from (520, 300) to ("), "{text}");
    // whatever the model or the user changes stays as it was done
    mark(&mut r, vec![Action::MoveMark { id: "t1".into(), x: 700, y: 360 }, Action::EditText { id: "r1".into(), line: 1, text: "最便宜的是飞白".into() }]);
    mark(&mut r, vec![draw("c1", Pen::Circle, &[(410, 310), (510, 350)])]);
    let text = r.full();
    for part in ["4. move_mark(\"t1\", 700, 360) -> done", "5. edit_text(\"r1\", line 1, \"最便宜的是飞白\") -> done", "6. draw(\"c1\", circle, (410, 310) (510, 350)) -> done"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(text.contains("2. draw \"c1\", label \"t1\" -> done") && !text.contains("(400, 300)"), "the first try is outdated: {text}");
    // what is no longer there can only be found in the log and among the texts that are gone
    r.a.on_guard(GuardEv::Close("t1".into()));
    let text = r.full();
    assert!(text.contains("3. label(\"t1\", 520, 300, \"先看这里\") -> done"), "{text}");
    assert!(text.contains("the user closed your mark \"t1\": \"先看这里\" -> it is gone"), "{text}");
    assert!(text.contains("closed by the user: \"先看这里\""), "{text}");
    mark(&mut r, vec![Action::Erase { id: "all".into(), only: false }]);
    let text = r.full();
    assert!(text.contains("draw(\"c1\", circle, (410, 310) (510, 350)) -> done") && text.contains("erase(\"all\") -> done"), "a drawing that was wiped can be drawn again: {text}");
    assert!(text.contains("reply \"r1\" (finished=false)") && text.contains("\"最便宜的是飞白\""), "{text}");
}

#[tokio::test]
async fn a_quick_question_is_short_and_still_knows_enough() {
    let mut r = rig("quickshort");
    r.hear("帮我打开计算器，然后", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, Action::OpenApp { name: "计算器".into() });
    r.done(true);
    for i in 0..30 {
        r.hear(&format!("然后模型{i}和外面的程序之间再连一条线，写上它们互相传什么，"), 0.9, 0.9);
        let id = r.flight();
        let points = [(100 + 40 * i, 100), (130 + 40 * i, 140)];
        r.answers(id, vec![draw(&format!("b{i}"), Pen::Box, &points), label(&format!("t{i}"), 100 + i / 15 * 700, 60 + i % 15 * 60, &format!("第{i}条线上传的是工具调用的结果和参数")), Action::Wait { on: WaitFor::User }]);
    }
    let (quick, full) = (r.quick(), r.full());
    assert!(quick.len() * 5 < full.len() && quick.chars().count() < 1300, "{} of {}: {quick}", quick.chars().count(), full.chars().count());
    assert!(quick.contains("帮我打开计算器") && quick.contains(" … ") && quick.contains("然后模型29和外面的程序"), "how it began and the newest words: {quick}");
    assert!(quick.contains("open_app(\"计算器\") -> done"), "it is not opened again: {quick}");
    assert!(quick.contains("31. draw \"b29\", label \"t29\" -> done") && !quick.contains("\"b20\", label"), "{quick}");
    // which one to wipe
    assert!(quick.contains("- \"t29\": white label \"第29条线上传的是工具调用的…\"") && quick.contains("- \"b29\": violet box"), "{quick}");
    assert!(quick.contains("- 44 older ones; if the user means one of these, call wait"), "{quick}");
    // wiped once, and not again because of the same words; every text that is remembered can be shown again
    r.hear("擦掉", 0.9, 0.1);
    let id = *r.a.flights.iter().rfind(|(_, f)| f.quick).expect("a quick question").0;
    r.answers(id, vec![Action::Erase { id: "all".into(), only: false }]);
    for i in 0..5 {
        r.hear("再画一个，", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![label("n", 900, 100 + 50 * i, &format!("新的{i}")), Action::Wait { on: WaitFor::User }]);
    }
    let quick = r.quick();
    assert!(quick.contains("erase(\"all\") -> done"), "{quick}");
    let past = r.a.ink.watch.seen().past;
    assert!(past.len() > 5 && past.iter().all(|p| quick.contains(&format!("- {:?}: \"{}", p.id, p.text.chars().take(14).collect::<String>()))), "{quick}");
    assert!(r.full().contains("第29条线上传的是工具调用的结果和参数"), "the whole text, to write it again");
}

#[tokio::test]
async fn wiping_in_the_middle_of_a_sentence_is_looked_at_once() {
    let mut r = teach("wipe3");
    r.wait_for_question();
    r.a.flights.clear();
    r.hear("擦掉", 0.9, 0.1);
    let quick = *r.a.flights.iter().find(|(_, f)| f.quick).expect("a quick question").0;
    r.answers(quick, vec![Action::Erase { id: "all".into(), only: false }]);
    assert!(r.marks().is_empty() && r.asked().is_none() && r.a.task.finished.is_none(), "there may be more to come");
    r.silence(750);
    assert_eq!(r.asked(), Some("silence"));
    let id = r.flight();
    r.answers(id, vec![Action::Done]);
    r.silence(1600);
    assert!(r.asked().is_none());
}

#[tokio::test]
async fn a_text_the_user_closes_stays_closed() {
    let mut r = teach("close");
    let id = r.wait_for_question().map(|_| r.flight()).unwrap();
    r.a.on_guard(GuardEv::Close("t1".into()));
    assert_eq!(r.marks(), ["c1"], "only that one");
    assert!(r.a.paused.is_none() && r.a.look.is_none() && r.a.flights.contains_key(&id), "no takeover, no new look");
    assert!(r.log().contains("the user closed your mark \"t1\": \"先点这里\" -> it is gone"), "{}", r.log());
    // an answer about the picture from before
    r.answers(id, vec![label("t1", 520, 380, "先点这里")]);
    assert_eq!(r.marks(), ["c1"]);
    assert!(r.log().contains("skipped: the user has closed it"));
    assert!(r.a.marks_text(&r.a.store.latest().unwrap(), (1920, 1080)).contains("closed by the user: \"先点这里\""), "but it can be asked for");
    r.hear("刚才那句再给我看看", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![label("t1", 520, 380, "先点这里")]);
    assert_eq!(r.marks(), ["c1", "t1"], "asked for, it comes back");
}

#[tokio::test]
async fn marks_outlive_the_task_but_not_a_double_escape() {
    let mut r = rig("outlive");
    r.hear("哪个最便宜", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![say_so("飞白 Lite", true)]);
    r.wait_for_question();
    r.a.flights.clear();
    r.a.task.finished = Some(Instant::now() - Duration::from_secs(4));
    r.silence(4000);
    assert!(r.a.task.heard.is_empty() && r.marks() == ["r1"], "the task is over, the answer can still be read");
    r.a.on_guard(GuardEv::Stop);
    std::thread::sleep(Duration::from_millis(60));
    assert!(r.marks().is_empty());
}

#[tokio::test]
async fn the_question_before_a_risky_step_is_on_the_screen() {
    let mut r = rig("question");
    r.hear("把这条消息发出去", 0.95, 0.9);
    let id = r.flight();
    r.reply(id, Action::AskConfirm { what: "发送这条消息".into() });
    std::thread::sleep(Duration::from_millis(60));
    assert!(r.a.ink.watch.seen().marks[0].text.starts_with("需要确认：发送这条消息"));
    r.a.on_guard(GuardEv::Confirm);
    assert!(r.marks().is_empty() && r.a.ink.watch.seen().past.is_empty());
    let id = r.flight();
    assert_eq!(r.a.flights[&id].basis.marks, r.a.ink.watch.rev(), "its going is no reason to look again");
}

#[tokio::test]
async fn drawing_on_and_on_is_only_pointed_out() {
    let mut r = rig("onandon");
    r.hear("画点什么，再点一下保存", 0.9, 0.9);
    for n in 0..ONLY_LOOKING as i32 + 4 {
        assert_eq!(r.a.notes("next step", None, false).contains(&format!("你最近 {n} 次回答都没有动鼠标键盘")), n >= ONLY_LOOKING as i32, "{n}");
        let id = r.flight();
        r.answers(id, vec![label("t", 100 + n, 100, "又一笔")]);
        assert_eq!(r.area("t")[0], 100 + n, "it is drawn all the same");
        r.a.look.as_mut().unwrap().0 -= Duration::from_secs(5);
        std::thread::sleep(Duration::from_millis(30));
        r.wait_for_question();
        assert_eq!(r.asked(), Some("next step"));
        // people talking in the background do not start the count again
        r.a.on_heard("嗯", 0);
        r.a.on_decision(0.1, 0.1);
    }
    let id = r.flight();
    r.reply(id, Action::Click { x: 100, y: 100 });
    r.done(true);
    assert_eq!(r.presses(), ["click(100, 100)"]);
    assert!(r.a.notes("next step", None, false).is_empty(), "a step is a new start");
}

#[tokio::test]
async fn after_many_steps_without_a_word_the_model_hears_how_many_and_goes_on() {
    let mut r = rig("limit");
    r.a.cfg.session.check_steps = 3;
    r.hear("把这些都点一遍", 0.9, 0.9);
    let mut told = vec![];
    for i in 0..10 {
        let id = r.flight();
        assert!(!r.a.flights[&id].think, "how much to think is not for us to say");
        told.push(r.a.task.checked);
        r.answers(id, vec![Action::Click { x: 100 + 100 * i, y: 500 }, Action::Click { x: 100 + 100 * i, y: 700 }]);
        r.executor(Kind::Done { changed: true }, true);
        assert_eq!(r.presses().len(), 2, "{i}");
        r.executor(Kind::Done { changed: true }, false);
    }
    assert_eq!(told, [0, 0, 0, 3, 3, 3, 6, 6, 6, 9], "every three answers that did something");
    assert_eq!(r.a.notes("next step", Some(9), false).trim(), "从用户上次对你说话到现在，你已经动手 9 次，过了 0 分钟。");
    // whoever is spoken to knows that the user is there
    r.hear("还有右边那几个", 0.9, 0.9);
    assert_eq!((r.a.task.checked, r.a.task.spoken.1), (10, 10));
}

#[tokio::test]
async fn silence_ends_no_task_that_has_a_name_or_was_taken_over() {
    let long = |r: &mut Rig| {
        r.a.drop_flights(|_| true);
        r.a.task.touched -= Duration::from_secs(3600);
        r.silence(3_600_000);
    };
    let begin = |name: &str, first: Vec<Action>| {
        let mut r = rig(name);
        r.hear("帮我查一下怎么申请", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, first);
        r
    };
    let named = || Action::Task { name: Some("查申请方法".into()) };
    let mut r = begin("silent-name", vec![named(), Action::Wait { on: WaitFor::User }]);
    // a word that was not for us does not stay
    r.a.on_heard("你吃了吗", 0);
    r.a.on_decision(0.1, 0.0);
    long(&mut r);
    assert_eq!((r.a.task.heard.as_str(), r.a.name.as_deref()), ("帮我查一下怎么申请", Some("查申请方法")));
    assert!(r.a.bar().is_none(), "it is the user's turn");
    // what is done in a moment is put away, and the model still knows of it
    let mut r = begin("silent-small", vec![Action::Click { x: 100, y: 100 }]);
    r.hands_done(true);
    let id = r.flight();
    r.answers(id, vec![Action::Wait { on: WaitFor::User }]);
    long(&mut r);
    assert!(r.a.task.heard.is_empty() && r.a.earlier().contains("怎么申请"));
    // the user has taken the mouse and reads
    let mut r = begin("silent-executor", vec![Action::Click { x: 100, y: 100 }]);
    r.hands_done(true);
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    r.a.on_heard("嗯嗯", 0);
    long(&mut r);
    assert!(r.a.paused.is_some() && r.a.task.heard == "帮我查一下怎么申请");
    r.a.paused.as_mut().unwrap().0 -= Duration::from_secs(2);
    r.hear("继续吧", 0.9, 0.9);
    assert!(r.a.paused.is_none() && r.asked().is_some(), "and it goes on where it was");
}

#[tokio::test]
async fn the_session_is_only_closed_when_nobody_is_there_and_nothing_is_going_on() {
    let mut r = rig("away");
    let away = Duration::from_secs(r.a.cfg.session.away_s + 1);
    let gone = |r: &mut Rig| {
        (r.a.last_voice, r.a.task.touched, r.a.task.last_heard) = (Instant::now() - away, Instant::now() - away, Instant::now() - away);
        r.a.on_tick();
    };
    r.hear("把这个装好", 0.9, 0.9);
    gone(&mut r);
    assert!(r.a.session.is_some(), "a question is on its way");
    let id = r.flight();
    r.a.task.screen_waits = WAIT_LOOKS_BLIND;
    r.a.flights.retain(|&i, _| i == id);
    r.answers(id, vec![Action::Wait { on: WaitFor::Screen }]);
    assert!(r.a.task.waiting.is_some(), "without Live's vision too");
    gone(&mut r);
    assert!(r.a.session.is_some(), "something on the screen is being waited for");
    r.a.stop_task("");
    r.a.last_voice = Instant::now();
    r.a.on_tick();
    assert!(r.a.session.is_some(), "somebody has just spoken");
    r.a.cfg.session.away_s = 0;
    gone(&mut r);
    assert!(r.a.session.is_some(), "never, if that is wanted");
    r.a.cfg.session.away_s = 1800;
    gone(&mut r);
    assert!(r.a.session.is_none());
}

#[tokio::test]
async fn the_question_before_a_risky_step_waits_as_long_as_it_takes() {
    let mut r = rig("patient");
    let ask = |r: &mut Rig| {
        r.hear("把邮件发给王明", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![Action::AskConfirm { what: "把邮件发给王明".into() }]);
        r.a.confirm.as_mut().unwrap().since -= Duration::from_secs(600);
        r.a.task.touched -= Duration::from_secs(600);
        // talk that has nothing to do with it
        r.a.on_heard("今天真冷啊", 0);
        r.a.on_decision(0.1, 0.0);
        r.silence(600_000);
        assert!(r.a.confirm.is_some() && r.a.task.heard == "把邮件发给王明" && r.presses().is_empty());
    };
    ask(&mut r);
    r.a.on_heard("确认", 0);
    r.a.on_decision(0.9, 0.9);
    assert!(r.a.confirm.is_some(), "the word is weighed when it is complete");
    r.silence(500);
    assert!(r.a.confirm.is_none());
    assert_eq!(r.asked(), Some("confirmed"));
    r.a.stop_task("");
    // a short order that comes much later is no answer
    ask(&mut r);
    r.hear("打开微信", 0.9, 0.9);
    assert!(r.a.confirm.is_none() && r.log().contains("the user did not confirm"));
    assert_eq!(r.asked(), Some("speech"));
}

#[tokio::test]
async fn what_cannot_be_reached_is_tried_again_later() {
    let mut r = rig("again");
    r.hear("点一下确定", 0.9, 0.9);
    r.a.flights.retain(|_, f| !f.quick);
    r.a.task.silence_looks = SILENCE_LOOKS;
    for n in 1..=5 {
        let id = r.flight();
        r.a.on_model(id, (0, 0), ModelEv::Failed("no network".into()));
        assert_eq!((r.asked(), r.a.task.again.is_some()), if n <= 2 { (Some("retry"), false) } else { (None, true) }, "{n}");
        r.silence(700_000);
        assert_eq!(r.a.task.heard, "点一下确定");
        if n > 2 {
            r.a.task.again = Some(Instant::now());
            r.a.on_tick();
        }
        assert_eq!(r.asked(), Some("retry"));
    }
    // Live has been gone for longer than three quick tries
    r.a.reconnects = 3;
    r.a.drop_flights(|_| true);
    r.a.on_listen(ListenEv::Down { error: Some("no network".into()) });
    assert!(r.a.session.is_none() && r.a.reopen.is_some());
    r.a.task.touched -= Duration::from_secs(600);
    r.silence(600_000);
    assert_eq!(r.a.task.heard, "点一下确定", "the task is kept");
    // the user does not want it any more
    r.a.on_guard(GuardEv::Toggle);
    assert!(r.a.reopen.is_none() && r.a.session.is_none() && r.a.task.heard.is_empty());
    assert_eq!([1, 2, 5, 6, 30].map(|n| super::later(n).as_secs()), [2, 4, 32, 60, 60]);
}

#[tokio::test]
async fn texts_that_were_meant_to_stay_are_looked_at_again() {
    let begin = |name: &str, stay: Stay| {
        let mut r = rig(name);
        r.hear("哪个最便宜", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![Action::Reply { near: None, look: Look::default(), stay, text: "最便宜的是 SDXL".into(), finished: true }]);
        // the look whether it can be read
        assert_eq!(r.wait_for_question(), Some(REVIEW));
        let id = r.flight();
        r.answers(id, vec![Action::Done]);
        r.a.task.finished = Some(Instant::now() - Duration::from_secs(4));
        r.silence(9000);
        assert!(r.a.task.heard.is_empty(), "the task is over");
        r
    };
    let after = |r: &mut Rig, s: u64| {
        r.a.tidy.1 = Instant::now() - Duration::from_secs(s);
        r.silence(9000);
        r.asked()
    };
    let mut r = begin("tidy", Stay::Keep);
    assert_eq!(after(&mut r, 20), None);
    assert_eq!(after(&mut r, 31), Some(TIDY));
    assert!(r.full().contains("stays until you erase it"), "{}", r.full());
    // the model lets it stand; pressing something is not up for debate
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 5, y: 5 }, Action::Wait { on: WaitFor::User }]);
    assert!(r.presses().is_empty());
    assert_eq!(after(&mut r, 31), None);
    assert_eq!(after(&mut r, 121), Some(TIDY));
    let id = r.flight();
    r.answers(id, vec![Action::Erase { id: "r1".into(), only: false }]);
    assert!(r.marks().is_empty() && r.a.task.finished.is_none() && !r.a.task.engaged, "wiped, and that was no new task");
    assert!(r.a.bar().is_none());
    assert_eq!(after(&mut r, 1000), None, "twice is enough");
    // what goes by itself is left alone
    let mut r = begin("tidy-short", Stay::Long);
    assert_eq!(after(&mut r, 31), None);
}

#[tokio::test]
async fn an_administrator_window_is_a_fact_and_no_reason_to_stop() {
    let mut r = rig("admin");
    r.hear("点一下结束任务", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 100, y: 100 }]);
    r.executor(Kind::Failed(OUT_OF_REACH), false);
    assert!(r.a.paused.is_none() && r.a.task.finished.is_none());
    assert!(r.log().contains("failed: the window there runs as administrator and this program does not"), "{}", r.log());
    assert_eq!(r.asked(), Some("not done"), "what to do about it is for the model to say");
}

// ---- something stays down ----

#[tokio::test]
async fn what_is_held_stays_down_from_one_answer_to_the_next() {
    let mut r = rig("hold");
    r.hear("按住 Ctrl 把这三个都选上", 0.9, 0.9);
    let g = r.a.generation.load(Ordering::Relaxed);
    for (n, a) in [Action::Hold { keys: "ctrl".into() }, Action::Click { x: 100, y: 100 }, Action::Click { x: 100, y: 200 }].into_iter().enumerate() {
        let id = r.flight();
        r.answers(id, vec![a]);
        r.executor(Kind::Done { changed: n > 0 }, false);
        assert_eq!(r.a.generation.load(Ordering::Relaxed), g, "the executor let go when this changes");
        assert_eq!(r.a.task.holding(), ["ctrl"]);
    }
    let f = r.a.store.latest().unwrap();
    assert!(r.a.state(&f, (1920, 1080)).contains("You still hold down ctrl."));
    // the program had to let go: a fact for the model and the user
    r.a.on_executed(Outcome { step: 0, kind: Kind::Failed(("everything held was let go: no further step came for 20 s", "已经松开")), hurried: false, rested: false, drifted: false, started: None, acted: Instant::now() });
    assert!(r.a.task.holding().is_empty() && !r.a.state(&f, (1920, 1080)).contains("You still"));
    assert!(r.log().contains("release -> done by the program: everything held was let go"), "{}", r.log());
    // new words that lead somewhere else do change it
    r.hear("算了，打开微信", 0.9, 0.9);
    r.a.stop_task(SAID_STOP);
    assert!(r.a.generation.load(Ordering::Relaxed) > g);
}

#[tokio::test]
async fn after_the_stop_button_nothing_begins_before_the_user_speaks() {
    let mut r = teach("stopped");
    let mut notes = r.watching();
    r.a.on_guard(GuardEv::Halt);
    assert_eq!(r.marks(), ["c1", "t1"], "what is written stays");
    assert!(Rig::told(&mut notes).iter().any(|n| n.contains("用户叫停了")));
    r.a.deaf_until = Instant::now();
    r.a.on_listen(ListenEv::Handed { think: false });
    r.a.tidy.1 = Instant::now() - Duration::from_secs(600);
    r.silence(9000);
    assert!(r.asked().is_none(), "neither Live nor tidying up starts anything");
    r.hear("接着教我", 0.9, 0.9);
    assert_eq!(r.asked(), Some("speech"));
}

// ---- Live watches and decides ----

impl Rig {
    /// Live sees the screen. Returns what it is told.
    fn watching(&mut self) -> mpsc::UnboundedReceiver<String> {
        let (tx, rx) = mpsc::unbounded_channel();
        let s = self.a.session.as_mut().unwrap();
        (s.sees, s.notes) = (true, tx);
        rx
    }
    fn quiet_for(&mut self, d: Duration) {
        self.a.task.last_heard -= d;
        self.a.task.touched -= d;
        self.a.last_voice -= d;
        self.a.task.phrase_checked = true;
        self.a.task.silence_looks = SILENCE_LOOKS;
    }
    fn wait_answer(&mut self, on: WaitFor) {
        self.a.flights.retain(|_, f| !f.quick);
        let id = self.flight();
        self.answers(id, vec![Action::Wait { on }]);
    }
    fn screen(&mut self, v: u8) {
        self.a.store.push(flat(1920, 1080, v));
    }
    fn told(notes: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| notes.try_recv().ok()).collect()
    }
}

#[tokio::test]
async fn live_calls_for_words_nobody_has_acted_on_yet() {
    let mut r = rig("live-words");
    let mut notes = r.watching();
    // the gate was not sure, Live is
    r.hear("把那个窗口关掉", 0.9, 0.2);
    assert_eq!(r.asked(), None);
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.asked(), Some("live"));
    // once more for the same words changes nothing while they are being looked at
    let n = r.a.flights.len();
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.a.flights.len(), n);
    // and nothing once a step has come out of them
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 9, y: 9 }]);
    r.done(true);
    assert_eq!(r.asked(), Some("next step"));
    r.wait_answer(WaitFor::User);
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.asked(), None, "it is dealt with");
    assert_eq!(Rig::told(&mut notes), ["双手：点击 (9, 9)（已执行）"], "Live hears what the executor did");
}

#[tokio::test]
async fn live_may_overrule_an_answer_that_only_waits() {
    let mut r = rig("live-overrule");
    r.watching();
    r.hear("把那个窗口关掉", 0.9, 0.9);
    r.wait_answer(WaitFor::User);
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.asked(), Some("live"));
}

#[tokio::test]
async fn what_takes_planning_is_thought_through_once() {
    let mut r = rig("think");
    r.watching();
    r.a.on_heard("查一下最近为什么老蓝屏", 0);
    r.a.on_listen(ListenEv::Decision { addressed: 0.9, actionable: 0.9, think: true });
    let id = r.flight();
    assert!(r.a.flights[&id].think);
    // it takes as long as it takes: no twin, and no look because of the silence
    r.a.flights.get_mut(&id).unwrap().t0 -= Duration::from_secs(5);
    r.a.task.last_heard -= Duration::from_secs(2);
    r.a.task.phrase_checked = true;
    r.a.on_tick();
    assert_eq!(r.a.flights.values().filter(|f| !f.quick).count(), 1);
    r.answers(id, vec![Action::Click { x: 9, y: 9 }]);
    r.done(true);
    let next = r.flight();
    assert!(!r.a.flights[&next].think, "the plan is made, the steps go fast");
    // the same words judged again do not start it anew, new ones do
    r.a.on_listen(ListenEv::Decision { addressed: 0.9, actionable: 0.9, think: true });
    assert!(!r.a.task.think);
    r.a.on_heard("顺便比较一下三种修法", 0);
    r.a.on_listen(ListenEv::Decision { addressed: 0.9, actionable: 0.9, think: true });
    assert!(r.a.task.think);
}

#[tokio::test]
async fn a_long_wait_ends_when_live_sees_that_it_is_over() {
    let mut r = rig("live-wait");
    let mut notes = r.watching();
    r.hear("等它装完就打开", 0.9, 0.9);
    r.wait_answer(WaitFor::Screen);
    for _ in 0..WAIT_LOOKS {
        r.a.on(Ev::ScreenWaited(r.a.task.id));
        assert_eq!(r.asked(), Some("screen"));
        r.wait_answer(WaitFor::Screen);
    }
    assert!(r.a.task.waiting.is_some() && r.asked().is_none(), "from now on Live watches");
    assert_eq!(Rig::told(&mut notes), ["双手：在等画面上的事做完，好了或者出错了就叫我"]);
    // minutes of silence neither end the task nor the session
    r.quiet_for(Duration::from_secs(300));
    r.a.on_tick();
    assert!(r.a.session.is_some() && r.a.task.heard == "等它装完就打开" && r.asked().is_none());
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.asked(), Some(WATCHED));
    assert!(r.a.notes(WATCHED, None, false).contains("没有人说新的话"));
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 9, y: 9 }]);
    r.done(true);
    assert!(r.a.task.waiting.is_none() && r.a.task.screen_waits == 0);
}

#[tokio::test]
async fn a_long_wait_has_a_net_and_an_end() {
    let mut r = rig("live-net");
    r.watching();
    r.hear("等它装完就打开", 0.9, 0.9);
    r.a.task.screen_waits = WAIT_LOOKS;
    r.wait_answer(WaitFor::Screen);
    // Live has missed it: only a screen that has changed is worth a look, and once it has come to rest
    r.quiet_for(WAIT_NET * 2);
    r.a.task.waiting.as_mut().unwrap().0 -= WAIT_NET * 2;
    r.a.on_tick();
    assert_eq!(r.asked(), None);
    r.screen(90);
    r.a.on_tick();
    assert_eq!(r.asked(), None, "it is still moving");
    std::thread::sleep(Duration::from_millis(1100));
    r.a.on_tick();
    assert_eq!(r.asked(), Some("screen"));
    r.wait_answer(WaitFor::Screen);
    // the next look comes later than the first
    r.screen(10);
    std::thread::sleep(Duration::from_millis(1100));
    r.a.task.waiting.as_mut().unwrap().0 -= WAIT_NET;
    r.a.on_tick();
    assert_eq!(r.asked(), None);
    // and if nothing changes at all, the model says from time to time whether to wait on
    r.a.task.waiting.as_mut().unwrap().0 -= Duration::from_secs(r.a.cfg.session.wait_screen_s);
    r.quiet_for(Duration::from_secs(3600));
    r.a.on_tick();
    assert_eq!((r.asked(), r.a.task.heard.as_str()), (Some("screen"), "等它装完就打开"));
}

#[tokio::test]
async fn without_the_screen_it_waits_as_before() {
    let mut r = rig("blind-wait");
    r.hear("打开它", 0.9, 0.9);
    r.a.task.screen_waits = WAIT_LOOKS;
    r.wait_answer(WaitFor::Screen);
    assert!(r.a.task.waiting.is_none() && !r.a.task.resting);
}

#[tokio::test]
async fn live_leaves_the_user_alone() {
    let mut r = rig("live-user");
    r.watching();
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!(r.asked(), None, "nothing has been asked for so far");
    r.hear("打开设置", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![Action::Click { x: 9, y: 9 }]);
    r.done(true);
    r.a.on_guard(GuardEv::Takeover(Touch::Button));
    assert!(r.a.paused.is_some());
    r.a.flights.clear();
    r.quiet_for(Duration::from_secs(5));
    r.a.on_listen(ListenEv::Handed { think: false });
    assert!(r.asked().is_none() && r.a.paused.is_some(), "the user has the mouse");
    // words after that go on with it
    r.a.paused.as_mut().unwrap().0 -= Duration::from_secs(5);
    r.a.on_heard("继续", 0);
    r.a.on_listen(ListenEv::Handed { think: false });
    assert!(r.asked() == Some("live") && r.a.paused.is_none());
}

#[tokio::test]
async fn earlier_tasks_are_remembered() {
    let mut r = rig("earlier");
    r.watching();
    for i in 0..10 {
        r.hear(&format!("打开第{i}个文件"), 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![Action::Click { x: 9, y: 9 }, Action::TakeNote { text: format!("第{i}条") }]);
        r.done(true);
        let id = r.flight();
        r.answers(id, vec![Action::Done]);
        r.a.stop_task("完成");
    }
    assert_eq!(r.a.past.len(), EARLIER);
    let s = r.a.earlier();
    assert!(s.contains("打开第9个文件") && s.contains("打开第2个文件") && !s.contains("打开第1个文件"), "{s}");
    assert!(s.contains("第2条") && s.contains("第9条"), "notes stay: {s}");
    assert!(s.contains("click(9, 9) -> done") && s.contains("It was finished."), "{s}");
    // chatter is not kept
    r.hear("晚上吃什么", 0.1, 0.1);
    r.a.stop_task("闲聊");
    assert!(!r.a.earlier().contains("晚上"));
    // Live can come back to one of them although nothing new was said, and what people say to each other is left out
    r.hear("晚上吃什么", 0.1, 0.1);
    r.quiet_for(Duration::from_secs(4));
    r.a.on_listen(ListenEv::Handed { think: false });
    assert_eq!((r.asked(), r.a.task.heard.as_str()), (Some(WATCHED), ""));
    // what it says to itself is passed on as a hint, for a while
    r.a.on_listen(ListenEv::Said("打开".into()));
    r.a.on_listen(ListenEv::Said("第三个".into()));
    assert!(r.a.murmur().contains("打开第三个"));
    r.a.said.0 -= SAID_FOR;
    assert!(!r.a.murmur().contains("打开第三个"));
}

#[tokio::test]
async fn earlier_screens_can_be_seen_again_for_a_while() {
    let mut r = rig("look-back");
    let old = flat(1920, 1080, 20);
    let id = r.a.pages.keep(&old, "价格 - Chrome", Instant::now()).unwrap();
    r.hear("把刚才最便宜的那个记下来", 0.9, 0.9);
    assert!(r.a.pages.list(&r.a.store.latest().unwrap(), 0).contains("价格 - Chrome"));
    let f = r.flight();
    r.answers(f, vec![Action::LookBack { pages: vec![id, 77] }]);
    assert_eq!((r.asked(), r.a.task.back.len(), r.a.task.back_for), (Some("looked back"), 1, BACK_FOR - 1));
    // the same again brings nothing new, one that is not there fails; the pictures do not stay for ever
    let f = r.flight();
    r.answers(f, vec![Action::LookBack { pages: vec![id] }]);
    let f = r.flight();
    r.answers(f, vec![Action::LookBack { pages: vec![77] }]);
    assert!(r.log().contains("look_back(1) -> it is shown already") && r.log().contains("look_back(77) -> failed"), "{}", r.log());
    for i in 0..BACK_FOR as i32 {
        let f = r.flight();
        r.answers(f, vec![Action::Click { x: 100 * i, y: 9 }]);
        r.done(true);
    }
    assert!(r.a.task.back.is_empty());
}

// ---- several steps in one answer ----

fn click(x: i32, y: i32) -> Action {
    Action::Click { x, y }
}
fn text(t: &str) -> Action {
    Action::Type { text: t.into() }
}
fn key(k: &str) -> Action {
    Action::Hotkey { keys: k.into() }
}

impl Rig {
    /// What became of the step the executor were at.
    fn executor(&mut self, kind: Kind, hurried: bool) {
        let step = self.a.acting.as_ref().and_then(|a| a.running).expect("a step is running");
        self.a.on_executed(Outcome { step, kind, hurried, rested: false, drifted: false, started: None, acted: Instant::now() });
    }
    fn questions(&self) -> usize {
        self.a.flights.values().filter(|f| !f.quick && !f.used).count()
    }
}

#[tokio::test]
async fn a_wait_at_the_end_brings_the_next_picture() {
    let mut r = rig("last-wait");
    r.hear("打开第一个结果", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![click(100, 100), Action::Wait { on: WaitFor::Screen }, click(500, 100)]);
    assert!(!r.a.next.last(), "something comes after the click");
    r.executor(Kind::Done { changed: true }, true);
    assert_eq!(r.questions(), 0, "not while it is waiting");
    r.executor(Kind::Done { changed: true }, false);
    assert_eq!(r.presses(), ["click(100, 100)", "wait(Screen)"], "what comes after the next picture is for the next answer");
    assert_eq!(r.asked(), Some("next step"));
    assert!(r.log().contains("wait(Screen) -> done"), "{}", r.log());
    // waiting for the user is no step
    let id = r.flight();
    r.answers(id, vec![click(100, 100), Action::Wait { on: WaitFor::User }]);
    r.executor(Kind::Done { changed: true }, false);
    assert_eq!((r.presses().len(), r.asked()), (1, Some("next step")));
}

impl Rig {
    /// How long it takes until the screen is looked at again, in ms.
    fn next_look(&mut self) -> u128 {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(5));
            while let Ok(e) = self._ev.try_recv() {
                if matches!(e, Ev::ScreenWaited(_)) {
                    self.a.on(e);
                    assert_eq!(self.asked(), Some("screen"));
                    return t.elapsed().as_millis();
                }
            }
        }
        panic!("nobody looked again")
    }
}

/// Seen in real runs: the page was there before the model had said that it wants to wait for it. Nothing moved
/// after that, and the full 1.5 s were sat out.
#[tokio::test]
async fn what_came_while_the_model_was_thinking_is_looked_at_right_away() {
    let mut r = rig("came-meanwhile");
    r.hear("打开它", 0.9, 0.9);
    r.screen(90);
    std::thread::sleep(Duration::from_millis(300));
    r.wait_answer(WaitFor::Screen);
    let ms = r.next_look();
    assert!(ms < 300, "{ms} ms");
    // nothing new since that picture: as patient as before
    std::thread::sleep(Duration::from_millis(300));
    r.wait_answer(WaitFor::Screen);
    let ms = r.next_look();
    assert!((1400..2000).contains(&ms), "{ms} ms");
}

#[tokio::test]
async fn a_screen_that_is_still_changing_comes_to_rest_first() {
    let mut r = rig("changing");
    r.hear("打开它", 0.9, 0.9);
    r.screen(90);
    std::thread::sleep(Duration::from_millis(300));
    r.screen(120);
    r.wait_answer(WaitFor::Screen);
    std::thread::sleep(Duration::from_millis(60));
    r.screen(150);
    let ms = r.next_look();
    assert!((100..400).contains(&ms), "{ms} ms");
}

/// Something that turns while the page loads is no news.
#[tokio::test]
async fn what_moves_by_itself_does_not_end_the_wait() {
    let mut r = rig("spinner");
    let spin = |r: &Rig, n: u8| {
        let mut f = flat(1920, 1080, 200);
        crate::frame::tests::paint(&mut f, crate::frame::Rect { x0: 640, y0: 640, x1: 700, y1: 700 }, 20 + n * 20);
        r.a.store.push(f);
    };
    r.hear("打开它", 0.9, 0.9);
    for n in 0..10 {
        spin(&r, n);
        std::thread::sleep(Duration::from_millis(80));
    }
    r.wait_answer(WaitFor::Screen);
    let ms = r.next_look();
    assert!(ms > 1400, "{ms} ms");
}

/// The look that comes right away is one more, so that a slow page is waited for as long as before.
#[tokio::test]
async fn a_look_right_away_takes_nothing_from_the_patience() {
    let mut r = rig("patience");
    r.watching();
    r.hear("打开它", 0.9, 0.9);
    r.screen(90);
    r.wait_answer(WaitFor::Screen);
    r.next_look();
    for _ in 0..WAIT_LOOKS {
        r.wait_answer(WaitFor::Screen);
        assert!(r.a.task.waiting.is_none());
        r.a.on(Ev::ScreenWaited(r.a.task.id));
    }
    r.wait_answer(WaitFor::Screen);
    assert!(r.a.task.waiting.is_some(), "from now on Live watches");
    // on a screen that is another one every time, only one look is extra
    let mut r = rig("patience-busy");
    r.watching();
    r.hear("打开它", 0.9, 0.9);
    for n in 0..=WAIT_LOOKS as u8 {
        r.screen(90 + 20 * n);
        r.wait_answer(WaitFor::Screen);
        assert!(r.a.task.waiting.is_none(), "{n}");
        r.a.on(Ev::ScreenWaited(r.a.task.id));
    }
    r.screen(10);
    r.wait_answer(WaitFor::Screen);
    assert!(r.a.task.waiting.is_some());
}

/// An answer takes "ok" along, which is not meant for the program and is forgotten before the next look at the marks. The next word then grows
/// over the place up to which everything has been dealt with, which may be in the middle of a character.
#[tokio::test]
async fn words_after_forgotten_talk_are_new_whatever_their_length() {
    for new in ["这", "这个也点一下", "ab", "再点右边的那个按钮"] {
        let mut r = rig("forgotten");
        r.hear("点一下左边", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![click(100, 100)]);
        // talk that nobody has judged yet goes along with the next question, and that one leads to something
        r.a.on_heard("ok", 0);
        r.hands_done(true);
        let id = r.flight();
        r.answers(id, vec![Action::Reply { near: None, look: Default::default(), stay: annotate::Stay::Keep, text: "点好了".into(), finished: true }]);
        r.a.task.silence_looks = SILENCE_LOOKS;
        r.a.task.last_heard = Instant::now() - Duration::from_secs(3);
        assert_eq!(r.wait_for_question(), Some(REVIEW));
        assert_eq!(r.a.task.heard, "点一下左边");
        let id = r.flight();
        r.a.on_heard(new, 0);
        r.a.on(Ev::Listen(1, ListenEv::Decision { addressed: 0.9, actionable: 0.9, think: true }));
        assert!(r.a.task.think, "{new}: these words have not been dealt with");
        assert_eq!(r.asked(), Some("speech"), "{new}: so they are asked about");
        assert_eq!(r.a.task.heard, format!("点一下左边{new}"));
        r.a.flights.remove(&id);
    }
}

/// The same for a question that is under way when the talk goes: its answer knows nothing of what is said afterwards.
#[tokio::test]
async fn a_question_that_knew_the_forgotten_talk_does_not_know_what_is_said_next() {
    for new in ["这", "ab", "再点右边"] {
        let mut r = rig("forgotten-flight");
        r.hear("点一下左边", 0.9, 0.9);
        r.a.flights.clear();
        r.a.on_heard("ok", 0);
        r.a.ask("silence");
        let id = r.flight();
        r.a.forget_talk();
        r.a.on_heard(new, 0);
        r.a.on_decision(0.9, 0.9);
        assert_ne!(r.flight(), id, "{new}: nobody is looking at these words yet");
        r.reply(id, Action::Done);
        assert!(r.a.task.finished.is_none(), "{new}: they are still to be done");
    }
}

#[tokio::test]
async fn an_answer_is_sent_back_only_once_in_a_row_because_its_target_changed() {
    let mut r = rig("game");
    r.hear("点一下那个怪", 0.9, 0.9);
    let insists = |r: &mut Rig| -> Vec<bool> { r.jobs.try_iter().filter_map(|j| if let Job::Do { basis, .. } = j { Some(basis.insist) } else { None }).collect() };
    for _ in 0..2 {
        let id = r.flight();
        r.answers(id, vec![click(100, 100)]);
        assert_eq!(insists(&mut r), [false]);
        r.executor(Kind::Stale(crate::executor::TARGET_CHANGED), false);
        assert_eq!(r.asked(), Some("stale"));
        // a closer look in between does not use it up
        let id = r.flight();
        r.answers(id, vec![Action::LookCloser { part: None }]);
        // the next one is carried out, all of it
        let id = r.flight();
        r.answers(id, vec![Action::Move { x: 300, y: 300 }, click(310, 300), key("w")]);
        for _ in 0..3 {
            r.executor(Kind::Done { changed: true }, false);
        }
        assert_eq!(insists(&mut r), [true, true, true]);
    }
    let id = r.flight();
    r.answers(id, vec![click(500, 100)]);
    let step = r.a.acting.as_ref().unwrap().running.unwrap();
    r.a.on_executed(Outcome { step, kind: Kind::Done { changed: true }, hurried: false, rested: false, drifted: true, started: None, acted: Instant::now() });
    assert!(r.log().contains("done; the target area had changed since your screenshot"), "{}", r.log());
    // any other reason is no reason to insist
    let id = r.flight();
    r.answers(id, vec![click(700, 100)]);
    r.executor(Kind::Stale(("another window came to the front", "换了窗口")), false);
    insists(&mut r);
    let id = r.flight();
    r.answers(id, vec![click(700, 100)]);
    assert_eq!(insists(&mut r), [false]);
}

#[tokio::test]
async fn the_hands_learn_that_a_pause_is_the_last_step() {
    let mut r = rig("last-pause");
    r.hear("打开第一个结果", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, click(100, 100));
    r.reply(id, Action::Pause { ms: 1400 });
    r.executor(Kind::Done { changed: true }, true);
    assert!(!r.a.next.last(), "more may come");
    r.end(id);
    assert!(r.a.next.last(), "the pause is under way, and that was all");
    let step = r.a.acting.as_ref().unwrap().running.unwrap();
    r.a.on_executed(Outcome { step, kind: Kind::Done { changed: true }, hurried: false, rested: true, drifted: false, started: None, acted: Instant::now() });
    assert!(r.log().contains("pause(1400) -> done; as the last step it did not go by its time"), "{}", r.log());
    // between two steps it is a pause like any other
    let id = r.flight();
    r.answers(id, vec![click(100, 100), Action::Pause { ms: 1400 }, click(500, 100)]);
    r.executor(Kind::Done { changed: true }, true);
    assert!(!r.a.next.last());
    r.executor(Kind::Done { changed: true }, false);
    assert!(r.a.next.last(), "the click is the last one");
}

#[tokio::test]
async fn one_answer_can_press_several_targets() {
    let mut r = rig("row");
    r.hear("把这五个都点一遍", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, click(100, 100));
    r.reply(id, click(300, 100));
    r.reply(id, Action::Task { name: Some("点数字".into()) });
    assert_eq!(r.presses(), ["click(100, 100)"], "one after the other");
    assert_eq!(r.a.name.as_deref(), Some("点数字"), "the name is there at once");
    r.executor(Kind::Done { changed: true }, true);
    assert_eq!(r.presses(), ["click(300, 100)"], "without asking in between");
    // the executor are faster than the answer
    r.executor(Kind::Done { changed: false }, false);
    assert!(r.presses().is_empty() && r.questions() == 0, "the answer goes on");
    r.reply(id, click(500, 100));
    r.reply(id, click(700, 100));
    r.reply(id, click(900, 100));
    r.end(id);
    for x in [500, 700, 900] {
        assert_eq!((r.presses(), r.questions()), (vec![format!("click({x}, 100)")], 0));
        r.executor(Kind::Done { changed: x < 900 }, x < 900);
    }
    assert_eq!((r.asked(), r.questions()), (Some("next step"), 1), "one look for all five");
}

#[tokio::test]
async fn a_click_that_shows_nothing_does_not_cost_the_typing() {
    let mut r = rig("field");
    r.hear("在框里填收到", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![click(100, 100), text("收到"), key("enter")]);
    r.presses();
    r.executor(Kind::Done { changed: false }, true);
    assert_eq!(r.presses(), [text("收到").describe()]);
    r.executor(Kind::Done { changed: false }, false);
    assert_eq!(r.presses(), ["hotkey(enter)"]);
    r.executor(Kind::Done { changed: false }, false);
    assert_eq!(r.asked(), Some("next step"));
}

#[tokio::test]
async fn what_could_not_be_pressed_ends_the_row() {
    let mut r = rig("broken");
    r.hear("把这三个都点一遍", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![click(100, 100), click(300, 100), click(500, 100), text("好")]);
    r.executor(Kind::Done { changed: true }, true);
    r.presses();
    r.executor(Kind::Stale(("the target area changed", "变了")), false);
    assert!(r.presses().is_empty());
    assert_eq!(r.asked(), Some("stale"));
    let log = r.log();
    assert!(log.contains("click(500, 100), then type_text") && log.contains("not done: the step before could not be done"), "{log}");
}

#[tokio::test]
async fn new_words_and_the_users_hands_end_the_row() {
    for by_hand in [false, true] {
        let mut r = rig(if by_hand { "row-hand" } else { "row-words" });
        r.hear("把这三个都点一遍", 0.9, 0.9);
        let id = r.flight();
        r.answers(id, vec![click(100, 100), click(300, 100), click(500, 100)]);
        r.presses();
        if by_hand {
            r.a.on_guard(GuardEv::Takeover(Touch::Button));
        } else {
            r.a.on_heard("，哦不对", 0);
        }
        // this one was pressed already when it happened
        r.executor(Kind::Done { changed: true }, false);
        assert!(r.presses().is_empty(), "nothing more of it");
        assert!(r.log().contains("not done: the user spoke or took over"));
        assert_eq!(r.questions(), !by_hand as usize);
    }
}

#[tokio::test]
async fn a_row_ends_where_a_look_or_the_users_word_is_needed() {
    let mut r = rig("closed");
    r.hear("写好了就发出去", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![text("你好"), Action::AskConfirm { what: "发送".into() }, click(500, 100)]);
    r.executor(Kind::Done { changed: true }, true);
    assert_eq!(r.presses(), [text("你好").describe()], "what comes after the question is not done");
    let id = r.flight();
    r.answers(id, vec![Action::OpenApp { name: "记事本".into() }, Action::Pause { ms: 300 }, text("你好"), Action::Done]);
    for _ in 0..3 {
        r.executor(Kind::Done { changed: true }, false);
    }
    assert_eq!(r.presses(), ["open_app(\"记事本\")", "pause(300)", "type_text(\"你好\")"], "what can go together is for the model to say");
    assert!(r.a.task.finished.is_none() && r.questions() == 1, "but nothing is finished without a look");
    // a click that has to wait for a look at the marks takes with it what relies on it
    let id = r.flight();
    r.answers(id, vec![label("t", 700, 700, "这里"), click(100, 100), text("你好")]);
    assert!(r.presses().is_empty() && r.a.acting.is_none());
    assert_eq!(r.marks(), ["t"]);
}

#[tokio::test]
async fn an_answer_that_never_ends_does_not_hold_the_task_up() {
    let mut r = rig("tail");
    r.hear("点一下确定", 0.9, 0.9);
    let id = r.flight();
    r.reply(id, click(100, 100));
    r.hands_done(true);
    r.a.on_tick();
    assert_eq!(r.questions(), 0);
    let long_ago = Instant::now() - ROW_WAIT * 2;
    r.a.acting.as_mut().unwrap().idle = Some(long_ago);
    // a long text is still coming in
    r.a.flights.get_mut(&id).unwrap().alive = long_ago;
    r.a.on_model(id, (1920, 1080), ModelEv::Coming);
    r.a.on_tick();
    assert_eq!(r.questions(), 0);
    r.a.flights.get_mut(&id).unwrap().alive = long_ago;
    r.a.on_tick();
    assert_eq!(r.asked(), Some("next step"));
    r.presses();
    r.reply(id, click(300, 100));
    r.reply(id, Action::Done);
    assert!(r.presses().is_empty() && r.a.task.finished.is_none(), "too late, the next question is out");
    let id = r.flight();
    r.reply(id, click(500, 100));
    assert_eq!(r.presses().len(), 1);
}

#[tokio::test]
async fn the_same_place_several_times_if_one_answer_says_so() {
    let mut r = rig("plus");
    r.hear("加号点四下", 0.9, 0.9);
    let id = r.flight();
    r.answers(id, vec![click(100, 100); 4]);
    for _ in 0..4 {
        assert_eq!(r.presses().len(), 1);
        r.executor(Kind::Done { changed: true }, false);
    }
    assert!(r.a.task.steps.iter().all(|s| s.result == "done"), "four times is what it wanted: {}", r.log());
    // one that was not pressed at all does not count
    let id = r.flight();
    r.reply(id, click(100, 100));
    r.executor(Kind::Stale(("the target area changed", "变了")), false);
    r.presses();
    let id = r.flight();
    r.reply(id, click(100, 100));
    assert_eq!(r.presses().len(), 1);
    r.done(true);
    assert_eq!(r.a.task.steps.last().unwrap().result, "done; you have pressed at this place 5 times now");
}

/// Function calls the way they come from OpenAI, piece by piece: (milliseconds after the one before, event).
fn stream(calls: &[(&str, Value)], first: u64) -> Vec<(u64, Value)> {
    static ANSWERS: AtomicU64 = AtomicU64::new(1);
    let n = ANSWERS.fetch_add(1, Ordering::Relaxed);
    let mut out = vec![(first, json!({"type": "response.created", "response": {"id": format!("resp_{n}")}}))];
    // what the executor do comes as one list
    let mut all: Vec<(&str, Value)> = vec![];
    for (name, args) in calls {
        if crate::action::draws(name) || ends_the_answer(name) {
            all.push((name, args.clone()));
            continue;
        }
        let mut step = serde_json::Map::from_iter([("do".to_string(), json!(name))]);
        step.extend(args.as_object().unwrap().clone());
        match all.last_mut() {
            Some((ACT, list)) => list["steps"].as_array_mut().unwrap().push(json!(step)),
            _ => all.push((ACT, json!({"steps": [step]}))),
        }
    }
    for (i, (name, args)) in all.iter().enumerate() {
        let took = args["steps"].as_array().map_or(200, |s| 60 * s.len() as u64);
        let (id, args) = (format!("fc_{n}_{i}"), args.to_string());
        let item = json!({"type": "function_call", "id": id, "call_id": format!("call_{n}_{i}"), "name": name, "arguments": ""});
        out.push((0, json!({"type": "response.output_item.added", "output_index": i, "item": item})));
        let pieces: Vec<String> = args.chars().collect::<Vec<_>>().chunks(3).map(|c| c.iter().collect()).collect();
        let ms = took / pieces.len() as u64;
        out.extend(pieces.iter().map(|d| (ms, json!({"type": "response.function_call_arguments.delta", "item_id": id, "output_index": i, "delta": d}))));
        out.push((0, json!({"type": "response.function_call_arguments.done", "item_id": id, "output_index": i, "arguments": args})));
        out.push((0, json!({"type": "response.output_item.done", "output_index": i, "item": item})));
    }
    let usage = json!({"input_tokens": 5800, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 28 * calls.len()});
    out.push((20, json!({"type": "response.completed", "response": {"id": format!("resp_{n}"), "service_tier": "fast", "usage": usage}})));
    out
}

type Script = Arc<std::sync::Mutex<VecDeque<Vec<(&'static str, Value)>>>>;

/// Stands in for OpenAI: every question with a picture gets the next answer of the script, any other one is told to wait.
/// Returns its address, and the questions with a picture as they come in.
async fn pretend_openai(script: Script) -> (String, mpsc::UnboundedReceiver<Value>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = server.accept().await {
            let (script, tx) = (script.clone(), tx.clone());
            tokio::spawn(async move {
                let (mut buf, mut piece) = (vec![], vec![0; 65536]);
                let body = loop {
                    let n = s.read(&mut piece).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&piece[..n]);
                    let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                    let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                    let len: usize = head.split("content-length:").nth(1).and_then(|l| l.lines().next()?.trim().parse().ok()).unwrap_or(0);
                    if buf.len() >= at + 4 + len {
                        break serde_json::from_slice::<Value>(&buf[at + 4..]).unwrap_or_default();
                    }
                };
                let looks = body["input"].is_array();
                let next = if looks { script.lock().unwrap().pop_front() } else { None };
                if looks {
                    let _ = tx.send(body);
                }
                let answer = stream(&next.unwrap_or_else(|| vec![("wait", json!({"for": "user"}))]), 850);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await;
                for (ms, event) in answer {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    if s.write_all(format!("data: {event}\n\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, rx)
}

/// The whole way but for the microphone: real executor on the pretend desktop, and answers that come over the wire the way OpenAI sends
/// them, as slowly as measured: 850 ms for the first step, and about 13 tokens of 5 ms each for every further one.
/// Returns the seconds from the first question to the end, and how many questions it took.
async fn keypad(name: &str, per_answer: usize, session: bool) -> (f64, usize) {
    keypad_with(name, per_answer, session, None).await
}

/// `last`: what the model writes after the steps of each answer.
async fn keypad_with(name: &str, per_answer: usize, session: bool, last: Option<(&'static str, Value)>) -> (f64, usize) {
    const AT: [(i32, i32); 6] = [(740, 435), (970, 435), (1200, 435), (740, 575), (970, 575), (1200, 575)];
    let ms = Duration::from_millis;
    let mut r = rig(name);
    let sim = Sim::load(std::path::Path::new("testdata/sim/keypad.json"), None, r.a.store.clone(), r.a.log.clone()).unwrap();
    r.a.opts.sim = Some(sim.clone());
    let jobs = std::mem::replace(&mut r.jobs, channel().1);
    let executor = crate::executor::Executor {
        body: Box::new(crate::input::DryInput { sim: Some(sim.clone()) }),
        tip: Default::default(),
        marks: r.a.ink.watch.clone(),
        lease: Default::default(),
        still: ms(50),
        patience: ms(2000),
        store: r.a.store.clone(),
        speed: crate::config::Speed::Balanced,
        settle: Settle { first: ms(350), quiet: ms(150), max: ms(1500) },
        generation: r.a.generation.clone(),
        reserved: vec![],
        aimed: None,
        practice: false,
        last_press: Instant::now(),
        hurried: false,
        rested: false,
        drifted: false,
        next: r.a.next.clone(),
        follows: false,
        grip: Default::default(),
        search: false,
    };
    let tx = r.a.tx.clone();
    std::thread::spawn(move || executor.run(jobs, move |o| drop(tx.send(Ev::Executed(o)))));
    // the places are measured on a sharp picture
    let k = |v: i32| if session { (v * 600 + 540) / 1080 } else { v };
    let press = |(x, y): (i32, i32)| ("click", json!({"x": k(x), "y": k(y)}));
    let mut todo: Vec<(&'static str, Value)> = [3, 1, 6, 2, 5, 4].iter().map(|&n: &usize| press(AT[n - 1])).collect();
    todo.extend([press((860, 726)), ("type_text", json!({"text": "收到"})), ("hotkey", json!({"keys": "enter"}))]);
    let script: Script = Arc::new(std::sync::Mutex::new(todo.chunks(per_answer).map(|c| [c, last.as_slice()].concat()).collect()));
    let mut questions = if session {
        r.on_a_line(move |_| Some(stream(&script.lock().unwrap().pop_front().unwrap_or_else(waits), 850))).await
    } else {
        let (url, questions) = pretend_openai(script).await;
        r.with_model(url, None);
        questions
    };
    r.hear("按顺序点一遍", 0.9, 0.9);
    // one question at a time, or the answers would be handed out twice
    r.a.task.silence_looks = SILENCE_LOOKS;
    let (t0, mut asked, mut took) = (Instant::now(), 0, None);
    // a little longer, for the end of the last answer
    while took.is_none_or(|t: Duration| t0.elapsed() < t + ms(200)) && t0.elapsed() < Duration::from_secs(30) {
        while let Ok(e) = r._ev.try_recv() {
            if matches!(e, Ev::Executed(_) | Ev::Model(..)) {
                r.a.on(e);
            }
        }
        while let Ok(q) = questions.try_recv() {
            assert_eq!(q["parallel_tool_calls"], true);
            assert_eq!(q["type"] == "response.create", session);
            asked += 1;
        }
        if sim.state() == "k_ok" {
            took.get_or_insert(t0.elapsed());
        } else {
            r.a.on_tick();
        }
        tokio::time::sleep(ms(2)).await;
    }
    assert_eq!(sim.state(), "k_ok", "{}\n{}", r.log(), r.written());
    if per_answer > 1 {
        assert_eq!(r.a.rows, vec![per_answer; 9 / per_answer], "the count of steps is what the model sent");
    }
    (took.expect("it got there").as_secs_f64(), asked)
}

/// Nothing waits for the end of a pause that nothing comes after.
#[tokio::test]
async fn a_pause_at_the_end_of_every_answer_costs_next_to_nothing() {
    let (plain, _) = keypad("keypad-plain", 1, true).await;
    for (name, last) in [("keypad-pause", ("pause", json!({"ms": 1200}))), ("keypad-wait", ("wait", json!({"for": "screen"})))] {
        let (s, asked) = keypad_with(name, 1, true, Some(last)).await;
        println!("{name}: {s:.1} s, without it {plain:.1} s");
        assert!(asked >= 9 && s < plain + 3.0, "{s:.1} s, without it {plain:.1} s");
    }
}

#[tokio::test]
async fn six_numbers_and_a_field_take_one_answer() {
    for session in [false, true] {
        let (s, asked) = keypad(if session { "keypad-line" } else { "keypad-row" }, 9, session).await;
        println!("nine steps in one answer: {s:.1} s");
        assert_eq!(asked, 1);
        assert!(s < 5.0, "{s}");
    }
}

/// Three steps an answer: the conversation goes on from each of them, with what became of its steps.
#[tokio::test]
async fn six_numbers_and_a_field_take_three_answers() {
    let (s, asked) = keypad("keypad-three", 3, true).await;
    println!("nine steps in three answers: {s:.1} s");
    assert_eq!(asked, 3);
    assert!(s < 9.0, "{s}");
}

/// For comparison, the same with one step an answer.
#[tokio::test]
#[ignore]
async fn six_numbers_one_by_one() {
    let (s, asked) = keypad("keypad-single", 1, true).await;
    println!("nine steps in {asked} answers: {s:.1} s");
}

// ---- one long conversation ----

fn waits() -> Vec<(&'static str, Value)> {
    vec![("wait", json!({"for": "user"}))]
}

fn texts(q: &Value) -> String {
    let all = q["input"].as_array().unwrap().iter().filter_map(|i| i["content"].as_array()).flatten();
    all.filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n")
}

fn pictures(q: &Value) -> usize {
    let all = q["input"].as_array().unwrap().iter().filter_map(|i| i["content"].as_array()).flatten();
    all.filter(|c| c["type"] == "input_image").count()
}

/// What became of the function calls of the answer before.
fn outputs(q: &Value) -> Vec<&str> {
    q["input"].as_array().unwrap().iter().filter(|i| i["type"] == "function_call_output").map(|i| i["output"].as_str().unwrap()).collect()
}

impl Rig {
    fn with_model(&mut self, url: String, line: Option<crate::conversation::Line>) {
        let old = self.a.vision.clone();
        // the program adds the end of the address by itself
        let provider = crate::config::Provider { url: url.trim_end_matches("responses").into(), ..self.a.cfg.provider.clone() };
        let case = Case { small: line.is_some(), ..old.case };
        self.a.vision = Arc::new(Vision { http: old.http.clone(), auth: Auth::Key(Key::fake("test")), provider, quality: 85, prompts: old.prompts.clone(), case, line });
    }

    /// Talk to a stand-in for OpenAI that answers over a line. Questions without a picture find nobody.
    async fn on_a_line(&mut self, reply: impl Fn(&Value) -> Option<Vec<(u64, Value)>> + Send + Sync + 'static) -> mpsc::UnboundedReceiver<Value> {
        let (url, questions) = crate::conversation::tests::stand_in(reply).await;
        let line = crate::conversation::Line::new(&url, Auth::Key(Key::fake("test")), self.a.log.clone());
        crate::conversation::tests::connected(&line).await;
        self.with_model("http://127.0.0.1:9/".into(), Some(line));
        self.a.cfg.model.quick = false;
        questions
    }

    /// Let things happen, with executor that do every step at once, until this is the case. Returns what they did.
    async fn until(&mut self, what: &str, is: impl Fn(&Rig) -> bool) -> Vec<String> {
        self.until_with(what, is, |_| true).await
    }

    /// The same; `changes`: whether anything on the screen is seen to change after this step.
    async fn until_with(&mut self, what: &str, is: impl Fn(&Rig) -> bool, changes: impl Fn(&str) -> bool) -> Vec<String> {
        let (t0, mut did) = (Instant::now(), vec![]);
        while !is(self) {
            if t0.elapsed() > Duration::from_secs(8) {
                panic!("{what} never came\n{}\n{}", self.log(), self.written());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            while let Ok(e) = self._ev.try_recv() {
                if matches!(e, Ev::Model(..)) {
                    self.a.on(e);
                }
            }
            for action in self.presses() {
                self.hands_done(changes(&action));
                did.push(action);
            }
            self.a.on_tick();
        }
        did
    }

    /// The log file.
    fn written(&self) -> String {
        let files = std::fs::read_dir(&self.dir).unwrap().filter_map(|f| f.ok());
        let run = files.map(|f| f.path()).find(|p| p.to_string_lossy().contains("run-")).unwrap();
        std::fs::read_to_string(run).unwrap()
    }

    fn tag(&self) -> (&str, bool) {
        self.a.bar.as_ref().map_or(("", false), |t| (t.text.as_str(), t.stop))
    }
}

/// A script for the line: answers by what the question says. The first rule whose words are in it counts, each only once.
/// Like OpenAI it insists on hearing what became of every function call of the answer the question goes on from.
fn rules(all: Vec<(&'static str, Vec<(&'static str, Value)>)>) -> impl Fn(&Value) -> Option<Vec<(u64, Value)>> + Send + Sync + 'static {
    let state = std::sync::Mutex::new((all, std::collections::HashMap::<String, Vec<String>>::new()));
    move |q| {
        let (text, mut s) = (texts(q), state.lock().unwrap());
        let told: Vec<_> = q["input"].as_array().unwrap().iter().filter_map(|i| i["call_id"].as_str()).collect();
        match q["previous_response_id"].as_str() {
            Some(p) => assert_eq!(told, s.1[p], "every call of {p} needs its result"),
            None => assert!(told.is_empty() && q["previous_response_id"].is_null()),
        }
        let found = s.0.iter().position(|r| text.contains(r.0));
        let answer = found.map_or_else(waits, |i| s.0.remove(i).1);
        if answer.is_empty() {
            return None;
        }
        let events = stream(&answer, 60);
        let id = |v: &Value| v.as_str().unwrap().to_string();
        let calls = events.iter().filter(|e| e.1["type"] == "response.output_item.added").map(|e| id(&e.1["item"]["call_id"])).collect();
        s.1.insert(id(&events[0].1["response"]["id"]), calls);
        Some(events)
    }
}

/// Two tasks and the way back: what the model would answer.
fn daybreak() -> Vec<(&'static str, Vec<(&'static str, Value)>)> {
    let name = || ("task", json!({"name": "Daybreak 申请机制"}));
    vec![
        ("继续刚才那个", vec![name(), ("click", json!({"x": 500, "y": 300}))]),
        ("打开记事本", vec![("open_app", json!({"name": "记事本"}))]),
        ("先别查这个", waits()),
        ("帮我查一下", vec![("click", json!({"x": 100, "y": 100})), name()]),
        ("The user has said nothing new", vec![("type_text", json!({"text": "daybreak"})), ("take_note", json!({"text": "官网没有申请入口，下一步看帮助中心"}))]),
        ("The user has said nothing new", vec![("click", json!({"x": 300, "y": 200}))]),
        ("The user has said nothing new", vec![("click", json!({"x": 700, "y": 200}))]),
        ("The user has said nothing new", vec![("done", json!({}))]),
    ]
}

/// "帮我查一下…", "先别查这个", "打开记事本", "继续刚才那个". `cut`: the connection is lost before the last one.
/// Returns the question that the last words led to.
async fn there_and_back(name: &str, cut: bool) -> Value {
    const NAME: (&str, bool) = ("Daybreak 申请机制", true);
    let mut r = rig(name);
    let mut asked = r.on_a_line(rules(daybreak())).await;
    // one question for all words, or the script would be used up twice
    r.a.cfg.model.max_parallel = 1;
    r.a.on_tick();
    assert_eq!(r.tag(), ("", false), "nothing is going on yet");
    r.hear("帮我查一下 OpenAI 的 Daybreak 的申请机制", 0.9, 0.9);
    r.until("the name", |r| r.tag() == NAME).await;
    let did = r.until("the note", |r| r.a.task.steps.iter().any(|s| s.text.starts_with("take_note"))).await;
    assert_eq!(did, ["type_text(\"daybreak\")"]);
    assert_eq!(r.tag(), NAME, "it stays while the work goes on");
    // stopping needs no answer of the model
    r.a.on_heard("先别查这个", 0);
    r.a.on_tick();
    assert_eq!(r.tag(), ("", false));
    r.until("nothing more", |r| r.a.flights.is_empty() && r.a.tails.is_empty() && r.a.held.is_none()).await;
    assert_eq!(r.tag(), ("", false));
    let did = {
        r.hear("打开记事本", 0.9, 0.9);
        r.until("a simple task", |r| r.a.task.steps.iter().any(|s| s.text.starts_with("open_app"))).await
    };
    assert_eq!((did.last().map(String::as_str), r.tag()), (Some("open_app(\"记事本\")"), ("执行中", true)), "without a name");
    r.until("its end", |r| r.a.task.finished.is_some()).await;
    r.a.on_tick();
    assert_eq!(r.tag(), ("", false));
    if cut {
        r.a.vision.line.as_ref().unwrap().cut();
    }
    while asked.try_recv().is_ok() {}
    r.hear("继续刚才那个", 0.9, 0.9);
    let did = r.until("the name again", |r| r.tag() == NAME).await;
    assert!(did.is_empty(), "the name comes before the first step: {did:?}");
    let did = r.until("the step", |r| r.a.task.steps.last().is_some_and(|s| s.text.starts_with("click(900"))).await;
    assert_eq!(did.len(), 1, "{did:?}");
    asked.recv().await.unwrap()
}

#[tokio::test]
async fn a_task_that_was_put_off_is_taken_up_again_with_its_name_and_notes() {
    let q = there_and_back("back-to-it", false).await;
    assert!(q["previous_response_id"].is_string(), "the same conversation");
    let text = texts(&q);
    assert!(text.starts_with("The user says: 继续刚才那个") && !text.contains("Daybreak"), "only what is new: {text}");
    assert_eq!(outputs(&q), ["ok"], "the answer before was `done`");
}

#[tokio::test]
async fn even_after_the_connection_was_lost() {
    let q = there_and_back("back-cut", true).await;
    assert!(q["previous_response_id"].is_null() && outputs(&q).is_empty(), "a new conversation");
    let text = texts(&q);
    for part in ["帮我查一下 OpenAI 的 Daybreak 的申请机制", "task(\"Daybreak 申请机制\")", "官网没有申请入口，下一步看帮助中心", "type_text(", "先别查这个", "open_app(\"记事本\")"] {
        assert!(text.contains(part), "{part} is missing: {text}");
    }
}

/// Everything in one conversation: what is new, and nothing twice.
#[tokio::test]
async fn a_question_brings_only_what_is_new() {
    let mut r = rig("new-only");
    let nothing_new = "The user has said nothing new";
    let mut asked = r.on_a_line(rules(vec![
        ("点一下", vec![("click", json!({"x": 100, "y": 100})), ("wait", json!({"for": "screen"}))]),
        (nothing_new, vec![("look_closer", json!({}))]),
        (nothing_new, vec![("click", json!({"x": 960, "y": 540})), ("click", json!({"x": 100, "y": 100}))]),
        ("再点右边", vec![("click", json!({"x": 1000, "y": 100}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.a.cfg.provider.think = "medium".into();
    r.hear("点一下左边", 0.9, 0.9);
    r.until("the first step", |r| r.a.task.acts() == 1).await;
    r.a.store.push(flat(1920, 1080, 90));
    let did = r.until("the second step", |r| r.a.task.acts() == 2).await;
    assert_eq!(did, ["wait(Screen)", "click(960, 540)"], "on a sharp picture, whose measures count");
    let first = asked.recv().await.unwrap();
    assert!(first["previous_response_id"].is_null() && texts(&first).contains("Screen now, 1067x600 pixels"), "{}", texts(&first));
    assert!(first["instructions"].as_str().unwrap().contains("look_closer") && first["tools"].to_string().contains("look_closer"));
    let second = asked.recv().await.unwrap();
    assert_eq!(outputs(&second), ["done", "done"]);
    assert_eq!(pictures(&second), 1);
    assert!(!texts(&second).contains("点一下"), "{}", texts(&second));
    let third = asked.recv().await.unwrap();
    assert_eq!(outputs(&third), ["done, the next screenshot is sharp"]);
    assert!(texts(&third).contains("Screen now, 1920x1080 pixels"), "{}", texts(&third));
    for key in ["instructions", "tools", "reasoning"] {
        assert_eq!(first[key], third[key], "or it would have to be read anew");
    }
    // the user talks in between: the step that was still to come is reported as left out
    r.hear("，再点右边", 0.9, 0.9);
    r.until("the third step", |r| r.a.task.acts() >= 3 && r.a.flights.is_empty()).await;
    let fourth = asked.recv().await.unwrap();
    assert!(texts(&fourth).starts_with("The user says: ，再点右边"), "{}", texts(&fourth));
    assert!(texts(&fourth).contains("x600 pixels") || pictures(&fourth) == 0, "small again: {}", texts(&fourth));
}

#[tokio::test]
async fn a_broken_connection_costs_one_more_question_and_no_step() {
    let mut r = rig("broken-line");
    let mut asked = r.on_a_line(rules(vec![
        ("点一下", vec![("click", json!({"x": 100, "y": 100}))]),
        ("The user has said nothing new", vec![]),
        ("click(180, 180) -> done", vec![("click", json!({"x": 300, "y": 100})), ("done", json!({}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.hear("点一下两边", 0.9, 0.9);
    let did = r.until("the end", |r| r.a.task.finished.is_some() || r.a.task.acts() == 2 && r.a.flights.is_empty()).await;
    // by then there may be a new connection or not yet one: the picture is sharp without it, and so the place another one
    assert_eq!(did.len(), 2, "{did:?}\n{}", r.written());
    let (_, second) = (asked.recv().await.unwrap(), asked.recv().await.unwrap());
    assert!(second["previous_response_id"].is_string());
    assert!(r.written().contains("line_down") || r.written().contains("anew"), "{}", r.written());
}

#[tokio::test]
async fn a_long_conversation_is_begun_anew_without_its_pictures() {
    let mut r = rig("long");
    let mut asked = r.on_a_line(rules(vec![
        ("点一下", vec![("click", json!({"x": 100, "y": 100})), ("take_note", json!({"text": "左边是设置"}))]),
        ("take_note", vec![("click", json!({"x": 300, "y": 100}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    // the stand-in says that every answer makes it 5828 tokens long
    r.a.cfg.provider.keep_tokens = 5000;
    r.hear("点一下两边", 0.9, 0.9);
    r.until("both steps", |r| r.a.task.acts() == 2).await;
    let (_, second) = (asked.recv().await.unwrap(), asked.recv().await.unwrap());
    assert!(second["previous_response_id"].is_null() && outputs(&second).is_empty());
    let text = texts(&second);
    assert!(text.contains("点一下两边") && text.contains("click(180, 180) -> done") && text.contains("左边是设置"), "{text}");
}

#[tokio::test]
async fn thinking_is_switched_within_the_conversation() {
    let mut r = rig("think-line");
    let mut asked = r.on_a_line(rules(vec![
        ("查", vec![("click", json!({"x": 100, "y": 100}))]),
        ("nothing new", vec![("click", json!({"x": 300, "y": 100}))]),
        ("nothing new", vec![("done", json!({}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.a.task.think = true;
    r.hear("查一下", 0.9, 0.9);
    r.until("the end", |r| r.a.task.finished.is_some()).await;
    let effort = |q: &Value| q["input"].as_array().unwrap().iter().find(|i| i["type"] == "configuration_update").map(|i| i["reasoning"]["effort"].as_str().unwrap().to_string());
    let all: Vec<_> = std::iter::from_fn(|| asked.try_recv().ok()).collect();
    assert_eq!(all.iter().map(effort).collect::<Vec<_>>(), [Some("medium".into()), Some("none".into()), None], "{}", r.written());
    assert!(all.iter().all(|q| q["reasoning"]["effort"] == "none"));
}

#[tokio::test]
async fn the_stop_button_ends_the_task_and_leaves_the_marks() {
    let mut r = rig("halt");
    let mut asked = r.on_a_line(rules(vec![
        ("比较", vec![("click", json!({"x": 100, "y": 100})), ("task", json!({"name": "比较显卡"}))]),
        ("继续", vec![("task", json!({"name": "比较显卡"})), ("click", json!({"x": 300, "y": 100}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.hear("比较三款显卡", 0.9, 0.9);
    r.until("the name", |r| r.tag() == ("比较显卡", true)).await;
    r.a.on(Ev::Guard(GuardEv::Halt));
    assert_eq!(r.tag(), ("", false));
    assert!(r.a.flights.is_empty() && r.a.task.heard.is_empty() && r.a.past.len() == 1);
    while asked.try_recv().is_ok() {}
    r.hear("点", 0.9, 0.9);
    assert!(r.a.task.heard.is_empty(), "the end of a sentence from before the click");
    r.a.deaf_until = Instant::now();
    r.hear("继续", 0.9, 0.9);
    r.until("the name again", |r| r.tag() == ("比较显卡", true)).await;
    let q = asked.recv().await.unwrap();
    assert!(texts(&q).contains(STOPPED), "{}", texts(&q));
}

#[tokio::test]
async fn a_name_alone_does_not_end_the_answer() {
    let mut r = rig("only-name");
    let _asked = r.on_a_line(rules(vec![
        ("比较", vec![("task", json!({"name": "比较显卡"}))]),
        ("nothing new", vec![("click", json!({"x": 100, "y": 100}))]),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.hear("比较三款显卡", 0.9, 0.9);
    let did = r.until("the step", |r| r.a.task.acts() == 1).await;
    assert_eq!((did.len(), r.tag()), (1, ("比较显卡", true)));
}

/// Without a line everything is told each time, with a sharp picture, as before.
#[tokio::test]
async fn without_a_line_nothing_changes() {
    let script: Script = Arc::new(std::sync::Mutex::new(VecDeque::from([vec![("click", json!({"x": 100, "y": 100}))], vec![("done", json!({}))]])));
    let (url, mut asked) = pretend_openai(script).await;
    let mut r = rig("no-line");
    r.with_model(url, None);
    r.a.cfg.model.max_parallel = 1;
    r.hear("点一下左边", 0.9, 0.9);
    r.until("the end", |r| r.a.task.finished.is_some()).await;
    let (first, second) = (asked.recv().await.unwrap(), asked.recv().await.unwrap());
    for q in [&first, &second] {
        assert!(texts(q).contains("点一下左边") && texts(q).contains("Screen now, 1920x1080 pixels") && q["previous_response_id"].is_null(), "{}", texts(q));
    }
}

#[tokio::test]
async fn the_model_hears_what_became_of_each_step_of_its_list() {
    let mut r = rig("list-results");
    let at = |x: i32| ("click", json!({"x": x, "y": 100}));
    let mut asked = r.on_a_line(rules(vec![
        ("点两下", vec![at(100), at(300), ("task", json!({"name": "点来点去"}))]),
        ("nothing new", vec![at(500), at(600), at(700), at(800)]),
        ("先别", waits()),
    ]))
    .await;
    r.a.cfg.model.max_parallel = 1;
    r.hear("点两下", 0.9, 0.9);
    r.until("the second list", |r| r.a.task.steps.iter().any(|s| s.text.starts_with("click(900"))).await;
    r.a.on_heard("先别", 0);
    r.until("the end of its answer", |r| r.a.tails.is_empty() && r.a.flights.is_empty() && r.a.held.is_none()).await;
    r.silence(2000);
    r.until("an answer", |r| r.a.flights.is_empty()).await;
    let all: Vec<_> = std::iter::from_fn(|| asked.try_recv().ok()).collect();
    assert_eq!(outputs(&all[1]), ["click, click -> done"], "the name needs no word");
    let last = outputs(all.last().unwrap())[0].to_string();
    assert!(last.starts_with("click -> ") && last.ends_with("the last 3: not carried out: something else came first"), "{last}");
}

#[path = "push_to_talk_tests.rs"]
mod push_to_talk_tests;

#[test]
fn the_size_of_a_text_is_said_where_the_usual_one_is_far_off() {
    let said = |w, h, scale| super::usual_text((w, h), scale, crate::frame::Frame::new(w, h, vec![]).size_in(crate::frame::FULL));
    for (w, h, scale) in [(1920, 1080, 1.0), (1920, 1080, 1.25), (2560, 1440, 1.0), (3840, 2160, 1.5), (3840, 2160, 2.0), (3440, 1440, 1.0)] {
        assert_eq!(said(w, h, scale), "", "{w}x{h} at {scale}");
    }
    assert!(said(3840, 2160, 1.0).contains("is 20 pixels high, and a Chinese character 9 wide"), "{}", said(3840, 2160, 1.0));
    assert!(said(1080, 1920, 1.0).contains("is 40 pixels high, and a Chinese character 18 wide"));
    assert!(said(5120, 1440, 1.0).contains("is 21 pixels high"));
}
