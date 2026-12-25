//! The main loop between speech input, the model and the executor. Single-threaded state; everything else sends it events.
use crate::action::{ACT, Action, Pen, WaitFor, aside, draws, ends_the_answer, fields};
use crate::audio::{self, AudioEv, Source};
use crate::capture;
use crate::config::{Config, at};
use crate::listener::{ListenEv, Listener};
use crate::vision::{Ask, Vision, Link, ModelEv, Place as From};
use crate::frame::{FULL, Frame, FrameStore, Rect, Settle};
use crate::displays::{self, View};
use crate::input_hook::{GuardEv, Touch};
use crate::executor::{ANY_WINDOW, Basis, Job, Kind, Next, OUT_OF_REACH, Outcome, TARGET_CHANGED};
use crate::annotate::{self, Cmd, Effect, How, Ink, Look, P, Place, Seen, Shape, Stay};
use crate::ledger::{Hold, Ledger};
use crate::level_meter::{Hint, Monitor, db};
use crate::overlay::{Bar, Tip};
use crate::{keys, say, ui};
use crate::log::Log;
use crate::frame_history::Pages;
use crate::sim::Sim;
use crate::phrases;
use crate::track::{Ids, News, Target, Tracker};
use crate::crops::{self, Whole};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

#[path = "push_to_talk.rs"]
mod push_to_talk;
pub use push_to_talk::Hearing;
use push_to_talk::{Talk, Unwritten};

/// Looks after a pause: a half sentence, a dictation or a risky request may be complete now. The first comes after `live.pause_ms`,
/// the second so much later.
const SILENCE_LOOKS: usize = 2;
const SECOND_LOOK: Duration = Duration::from_millis(800);
const PHRASE_SETTLED: Duration = Duration::from_millis(450);
const DONE_CLEAR: Duration = Duration::from_secs(3);
const CHATTER_CLEAR: Duration = Duration::from_secs(8);
/// A few characters said right after a question before a risky step belong to the answer; later they are something new.
const CONFIRM_FRESH: Duration = Duration::from_secs(60);
/// A look at our own marks once they are finished; and one after the user has done something while marks show what to do.
/// The answers to both may only draw, write and wipe: the user has the mouse.
const REVIEW: &str = "review";
/// A look at texts that were meant to stay, some time after everything is done: does the user still need them?
const TIDY: &str = "tidy up";
const TIDY_AFTER: [Duration; 2] = [Duration::from_secs(120), Duration::from_secs(30)];
const CLICKED: &str = "user clicked";
/// What a mark points at is no longer where it was.
const LOST: &str = "target lost";
/// Live saw something on the screen while nobody spoke.
const WATCHED: &str = "watched";
/// When Live calls this soon after the last word, it is about the words, otherwise about what it sees.
const ABOUT_WORDS: Duration = Duration::from_millis(2500);
/// Looks at a screen that is still busy before only Live watches it; and in case it misses something, the next look after this long,
/// twice as long every time.
const WAIT_LOOKS: u32 = 2;
const WAIT_LOOKS_BLIND: u32 = 6;
const WAIT_NET: Duration = Duration::from_secs(5);
/// Without an answer from the model, or without Live, it is tried again later and later, at most this far apart and this often.
const RETRY_MOST: Duration = Duration::from_secs(60);
const RETRIES: u32 = 30;
/// What was done before the present task, for "the same again" and for going on later. The last few are told with more of their steps.
const EARLIER: usize = 8;
const EARLIER_FOR: Duration = Duration::from_secs(2 * 3600);
const EARLIER_LAST: usize = 3;
const EARLIER_STEPS: [usize; 2] = [8, 2];
/// A question that follows from an answer waits so long for the last bytes of it, to go on from there.
const TAIL_WAIT: Duration = Duration::from_millis(200);
/// So many failures in a row, and the conversation goes on without the line.
const LINE_FAILURES: u32 = 3;
/// After that the line gets another chance.
const LINE_PAUSE: Duration = Duration::from_secs(60);
/// From so many answers in a row without mouse or keyboard on, the model is told how many there were.
const ONLY_LOOKING: u32 = 8;
/// When nothing is going on, the conversation is shortened earlier than it has to be: from this share of its limit.
const REST_SHARE: f64 = 0.7;
const REST_FOR: Duration = Duration::from_secs(5);
/// Earlier screens the model wanted to see go along with this many questions; at most so many at a time.
const BACK_FOR: u32 = 3;
const BACK_MOST: usize = 4;
/// What Live said to itself is worth passing on for this long.
const SAID_FOR: Duration = Duration::from_secs(20);
/// A finished mark is on the captured picture after this long.
const SHOWN: Duration = Duration::from_millis(150);
/// So long the screen gets to react to a click of the user.
const REACTED: Duration = Duration::from_millis(600);
/// And so long after the newest key, for the user may be typing a word.
const TYPED: Duration = Duration::from_millis(900);
/// "Listening" stands at the top of the screen for so long after the beginning.
const GREETING: Duration = Duration::from_millis(2500);
/// What a question without a screenshot gets to read: characters from the beginning and the end of what was said, steps, marks,
/// and characters of each text that is on the screen or gone.
const HEARD_FIRST: usize = 40;
const HEARD_LAST: usize = 120;
const STEPS_LAST: usize = 3;
const MARKS_LAST: usize = 16;
const TEXT_SHOWN: usize = 14;
const TEXT_GONE: usize = 28;
/// While marks show the user what to do, the task they belong to is kept this long.
const TEACHING: Duration = Duration::from_secs(300);
/// The question before a risky step, on the screen.
const QUESTION: &str = "confirm";

/// The rest of an answer is given up if nothing of it has come in for so long after its last step was done.
const ROW_WAIT: Duration = Duration::from_millis(500);
const HOTKEY: &str = "快捷键";
const STARTED: &str = "started";
/// After "done", if so.
const DRIFTED: &str = "; the target area had changed since your screenshot";
/// The result of a step that was written in a way the program does not know begins with this, and shows so much of it.
const UNREAD: &str = "not carried out: the program cannot read it";
const UNREAD_SHOWN: usize = 300;
/// The ways in which the user stops a task.
const SAID_STOP: &str = "用户要求停止";
const HOTKEY_STOP: &str = "连按两次 Esc";
const PRESSED_STOP: &str = "停止按钮";
const CONFIRMED: &str = "the user confirmed; do exactly this step now, once";
const STOPPED: &str = "The user stopped this before it was finished.";

pub enum Ev {
    Listen(u64, ListenEv),
    Model(u64, (u32, u32), ModelEv),
    Executed(Outcome),
    Guard(GuardEv),
    ScreenWaited(u64),
    Audio(AudioEv),
    /// What marks point at has moved, or is gone.
    Track(News),
    /// What was said while the key was held, or what to tell the user instead; and the recording if it could not be written down.
    Written(u64, Result<String, String>, Unwritten),
    Typed(crate::console_input::Typed),
}

/// Results of steps that were carried out begin with this.
const DONE: &str = "done";

struct Step {
    id: usize,
    flight: u64,
    text: String,
    /// The same for the user.
    label: String,
    private: bool,
    /// Only something of ours on the screen, nothing done to the computer.
    mark: bool,
    /// The mark this step has put on the screen.
    made: Option<String>,
    result: String,
    /// The function call it comes from.
    call: String,
    /// Where it pressed.
    point: Option<(i32, i32)>,
    /// Nothing on the screen was seen to change after it.
    unmoved: bool,
}

/// One line of the log, and the last step it is about.
struct Line {
    step: usize,
    text: String,
}

/// The beginning of a longer text.
fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s.into(),
    }
}

impl Step {
    /// A name or a note.
    fn aside(&self) -> bool {
        self.text.split('(').next().is_some_and(aside)
    }

    fn plain(id: usize, text: &str, label: &str, result: &str) -> Self {
        Self { id, flight: 0, text: text.into(), label: label.into(), private: false, mark: false, made: None, result: result.into(), call: String::new(), point: None, unmoved: false }
    }
}

struct Task {
    id: u64,
    heard: String,
    steps: Vec<Step>,
    /// Last speech or finished step.
    touched: Instant,
    last_heard: Instant,
    finished: Option<Instant>,
    /// Speech since the last pause, for whole-phrase checks.
    utterance: String,
    phrase_checked: bool,
    /// When the first words came that no question with a picture has covered yet.
    unseen: Option<Instant>,
    addressed: f64,
    /// Something in this task was meant for us, so it is more than chatter.
    engaged: bool,
    silence_looks: usize,
    screen_waits: u32,
    /// There has been one look on top of these, for the screen had changed before the model said that it wants to wait for it.
    glanced: bool,
    /// So many times in a row the model could not be reached.
    trouble: u32,
    /// Nothing more to do until the user speaks again.
    resting: bool,
    /// The user does the next step by hand, and is shown the one after it once they have.
    step: bool,
    /// So much of what was heard was meant for us.
    meant: usize,
    /// Answers in a row that did nothing with mouse or keyboard, since the last words.
    only_looked: u32,
    /// So much of what was heard has led to a step or an answer.
    led: usize,
    /// Finding out or planning comes before the next step.
    think: bool,
    /// Something is going on on the screen that has to be over first: the last look at it, and what it showed.
    waiting: Option<(Instant, Arc<Frame>)>,
    waiting_since: Instant,
    /// Earlier screens the model wants to see, and with how many more questions.
    back: Vec<(i32, Arc<Vec<u8>>)>,
    back_for: u32,
    /// When the user last said something to us, and how many answers had done something by then.
    spoken: (Instant, usize),
    /// So many had when the model was last told how long it has been at this.
    checked: usize,
    /// The model could not be reached: when to try again.
    again: Option<Instant>,
    /// The newest answer that wanted to press something was sent back because its target had changed.
    sent_back: bool,
    /// The user's words come as whole sentences.
    whole: bool,
    /// When the first question of this task was asked, what the model had cost until then, and how many answers there were since.
    begun: Option<(Instant, f64)>,
    answers: u32,
    /// The user has been told what it took.
    told: bool,
}

impl Task {
    fn new(id: u64, whole: bool) -> Self {
        let now = Instant::now();
        Self {
            id,
            heard: String::new(),
            steps: vec![],
            touched: now,
            last_heard: now,
            finished: None,
            utterance: String::new(),
            phrase_checked: true,
            unseen: None,
            addressed: 0.0,
            engaged: false,
            silence_looks: 0,
            screen_waits: 0,
            glanced: false,
            trouble: 0,
            resting: false,
            step: false,
            meant: 0,
            only_looked: 0,
            led: 0,
            think: false,
            waiting: None,
            waiting_since: now,
            back: vec![],
            back_for: 0,
            spoken: (now, 0),
            checked: 0,
            again: None,
            sent_back: false,
            whole,
            begun: None,
            answers: 0,
            told: false,
        }
    }

    /// How long ago the newest words came, and whether more of them may follow.
    fn silence(&self) -> String {
        let ms = self.last_heard.elapsed().as_millis();
        if self.whole { format!("That was said completely, {ms} ms ago") } else { format!("Silence since the last word: {ms} ms") }
    }

    /// The user has said something to us.
    fn spoken_to(&mut self) {
        self.meant = self.heard.len();
        self.spoken = (Instant::now(), self.acts());
        self.checked = self.spoken.1;
        // talk in the background does not count, only words for us
        self.only_looked = 0;
    }

    /// An answer to these words has led to something. `thought`: it was a considered one.
    fn led_to(&mut self, heard: usize, thought: bool) {
        self.led = self.led.max(heard);
        self.think &= !thought;
    }

    /// What the executor still holds down, as far as the results say.
    fn holding(&self) -> Vec<&str> {
        let since = self.steps.iter().rposition(|s| s.text == "release" && s.result.starts_with(DONE)).map_or(0, |i| i + 1);
        self.steps[since..].iter().filter(|s| s.result.starts_with(DONE)).filter_map(|s| s.text.strip_prefix("hold(")?.strip_suffix(')')).collect()
    }

    /// What was said from this place on. Should the place ever lie inside a character, all of that character was: rather heard twice than
    /// lost.
    fn since(&self, at: usize) -> &str {
        &self.heard[self.heard.floor_char_boundary(at)..]
    }

    /// Words that were not meant for us go, and what was done about them goes with them: it must not count for the words that come next.
    fn forget_talk(&mut self) {
        self.heard.truncate(self.meant);
        self.unseen = None;
        self.led = self.led.min(self.meant);
    }

    /// Something has already been done about everything that was said.
    fn dealt_with(&self) -> bool {
        self.led > 0 && self.nothing_new(self.since(self.led))
    }

    /// These words say nothing that could change what was decided before them: "吧。" after "擦掉". In a dictation every word counts,
    /// but there has to be one.
    fn nothing_new(&self, words: &str) -> bool {
        words.is_empty() || phrases::is_tail(words) && !self.steps.iter().any(|s| s.text.starts_with("type_text"))
    }

    /// Answers so far that did something, however many steps each had, without those that only drew or wrote on the screen.
    fn acts(&self) -> usize {
        self.steps.iter().filter(|s| !s.mark).map(|s| s.flight).collect::<std::collections::BTreeSet<_>>().len()
    }

    /// `screens`: one line about the displays, empty when there is only one.
    fn prompt(&self, screens: &str, seen: &Seen) -> String {
        let mut s = if screens.is_empty() { String::new() } else { format!("{screens}\n") };
        s += &self.said("What the user has said in this task", &self.heard);
        s += "Steps so far:";
        if self.steps.is_empty() {
            s += " none";
        }
        // a mark is described where the marks are listed; the log only says that it was made. Everything that changed one afterwards stays
        // as it was, and so does the last of several drawings of the same mark: that is how the model knows what it has corrected already.
        let there = |id: &str| seen.marks.iter().any(|m| m.id == id);
        let short = |i: usize, id: &str| {
            let same = |s: &Step| s.made.as_deref() == Some(id);
            let (before, after) = (self.steps[..i].iter().any(same), self.steps[i + 1..].iter().any(same));
            after || there(id) && !before || self.steps[i].text.starts_with("reply(") && seen.past.iter().any(|p| p.id == id)
        };
        for l in self.lines(true, short) {
            s += &format!("\n{}", l.text);
        }
        s
    }

    /// The same for a question without a screenshot, which only decides whether to open an app, wipe marks or show a text again:
    /// how the task began and the newest words, every step of that kind, and the last few others.
    fn quick_prompt(&self) -> String {
        let n = self.heard.chars().count();
        let heard = if n <= HEARD_FIRST + HEARD_LAST + 10 {
            self.heard.clone()
        } else {
            let part = |from, n| self.heard.chars().skip(from).take(n).collect::<String>();
            format!("{} … {}", part(0, HEARD_FIRST), part(n - HEARD_LAST, HEARD_LAST))
        };
        let mut s = self.said("What the user has said in this task", &heard);
        let lines = self.lines(false, |_, _| true);
        let counts = |l: &Line| ["open_app(", "erase(", "show_again("].iter().any(|k| self.steps[l.step].text.starts_with(k));
        let first = lines.len().saturating_sub(STEPS_LAST);
        let kept: Vec<_> = lines.iter().enumerate().filter(|(i, l)| *i >= first || counts(l)).map(|(_, l)| l).collect();
        s += if kept.len() < lines.len() { "Steps so far, without those that do not matter here:" } else { "Steps so far:" };
        if kept.is_empty() {
            s += " none";
        }
        for l in kept {
            s += &format!("\n{}", clip(&l.text, 160));
        }
        s
    }

    fn said(&self, what: &str, words: &str) -> String {
        format!("{what}: {words}\n{}\n", self.silence())
    }

    /// The log line by line. What one answer has put on the screen goes on one line if `short` says so, by the names of the marks.
    /// `notes`: with the names and what the model wrote down for later.
    fn lines(&self, notes: bool, short: impl Fn(usize, &str) -> bool) -> Vec<Line> {
        let mut all: Vec<Line> = vec![];
        // the names so far on a line that can still grow, and what they belong to
        let mut open: Option<(u64, &str, String)> = None;
        for (i, st) in self.steps.iter().enumerate().filter(|(_, s)| notes || !s.aside()) {
            let Some(id) = st.made.as_ref().filter(|id| short(i, id)) else {
                open = None;
                all.push(Line { step: i, text: format!("{}. {} -> {}", all.len() + 1, st.text, st.result) });
                continue;
            };
            let mut name = format!("{} {id:?}", st.text.split('(').next().unwrap_or_default());
            if st.text.ends_with("finished=false)") {
                name += " (finished=false)";
            }
            let names = match open.take().filter(|o| o.0 == st.flight && o.1 == st.result) {
                Some((_, _, names)) => {
                    all.pop();
                    format!("{names}, {name}")
                }
                None => name,
            };
            all.push(Line { step: i, text: format!("{}. {names} -> {}", all.len() + 1, st.result) });
            open = Some((st.flight, &st.result, names));
        }
        all
    }
}

/// How things stood when a question was asked. What has come since then is news to whoever goes on from its answer.
#[derive(Clone)]
struct Known {
    task: u64,
    heard: usize,
    steps: usize,
    frame: Arc<Frame>,
    /// The picture was as sharp as it can be.
    sharp: bool,
    /// The newest of the earlier screens.
    page: i32,
    /// Earlier screens went along.
    back: bool,
    think: bool,
}

/// The answer from which the conversation goes on.
struct Head {
    flight: u64,
    at: From,
    calls: Vec<(String, String)>,
    tokens: u64,
    known: Known,
}

/// A task that is over, was put off or was stopped.
struct Past {
    at: Instant,
    task: Task,
    ending: &'static str,
}

struct Flight {
    t0: Instant,
    why: &'static str,
    basis: Basis,
    /// None for a question over the line: its answer is read to the end in any case, so that its cost is known.
    abort: Option<AbortHandle>,
    known: Known,
    /// Something came of it, so that it is part of the conversation.
    won: bool,
    /// Asked without a screenshot; may only open an app.
    quick: bool,
    /// Some output arrived.
    got: bool,
    /// Its step was carried out; only more of them and the usage report are still to come.
    used: bool,
    hedged: bool,
    /// Asked to think first.
    think: bool,
    waits: Option<WaitFor>,
    /// Newest sign that more steps of this answer are on their way.
    alive: Instant,
    /// Newest sign of anything at all.
    heard_of: Instant,
    /// Some of it could not be read, and the model has to be told.
    misread: bool,
    /// So many milliseconds until it began to do something.
    first: Option<u64>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Some(a) = &self.abort {
            a.abort();
        }
    }
}

struct Acting {
    flight: u64,
    generation: u64,
    /// What the step being done goes by.
    basis: Basis,
    running: Option<usize>,
    /// The picture the whole answer was decided on.
    seen: Basis,
    /// More steps of the same answer, in desktop coordinates. They are done one after another without asking in between. Whether they had
    /// the effect they were meant to have is for the model to say, from the next picture.
    queue: VecDeque<Queued>,
    /// Nothing more is taken from this answer: what follows cannot have been decided on that picture, or needs the user's word.
    closed: bool,
    /// The executor is through with what there is, and since then the rest of the answer is awaited.
    idle: Option<Instant>,
    /// The window in front when the newest step began.
    front: u64,
    /// Where this answer has pressed so far.
    pressed: Vec<(i32, i32)>,
    /// It is carried out even where its targets have changed since.
    insist: bool,
}

struct Queued {
    action: Action,
    call: String,
}

fn close_by(p: (i32, i32), q: (i32, i32)) -> bool {
    (p.0 - q.0).abs() <= 16 && (p.1 - q.1).abs() <= 16
}

/// How long to wait before the `n`th try.
fn later(n: u32) -> Duration {
    Duration::from_secs(1 << n.min(6)).min(RETRY_MOST)
}

fn after_marks(why: &str) -> bool {
    matches!(why, REVIEW | CLICKED | LOST | TIDY)
}

/// Follows at once from an answer whose last bytes may still be on their way.
fn follows(why: &str) -> bool {
    matches!(why, "next step" | "stale" | "looked back" | "look closer" | "switched" | "no such screen" | "display")
}

/// The picture on which a mark was put where it is.
struct Placed {
    id: String,
    /// Tells this place of the mark from earlier ones.
    stamp: u64,
    frame: Arc<Frame>,
    /// What it points at has gone.
    lost: bool,
}

impl Flight {
    /// Only looks after the marks.
    fn looks(&self) -> bool {
        after_marks(self.why)
    }
}

/// An answer that draws or writes, while it arrives.
struct Marking {
    flight: u64,
    why: &'static str,
    /// The mark whose points or words are still on their way.
    open: Option<String>,
    /// The answer being written: its id and where it starts.
    reply: Option<(String, P)>,
    /// There is something new to see, worth a look whether it came out well.
    drew: bool,
}

/// What a pen draws through these points of the desktop.
fn shape(pen: Pen, p: &[P], scale: f32) -> Option<Shape> {
    let (a, b) = (*p.first()?, *p.last()?);
    let around = || {
        let mut r = p.iter().fold([a.0, a.1, a.0, a.1], |r, p| [r[0].min(p.0), r[1].min(p.1), r[2].max(p.0), r[3].max(p.1)]);
        // a single point is still something to go around
        for k in 0..2 {
            let short = (16.0 * scale - (r[k + 2] - r[k])).max(0.0) / 2.0;
            (r[k], r[k + 2]) = (r[k] - short, r[k + 2] + short);
        }
        r
    };
    match pen {
        Pen::Circle => Some(Shape::Circle(around())),
        Pen::Box => Some(Shape::Box(around())),
        _ if p.len() < 2 || a == b && p.len() == 2 => None,
        Pen::Arrow => Some(Shape::Arrow(a, b)),
        Pen::Line => Some(Shape::Line(p.to_vec())),
    }
}

struct Confirm {
    step: usize,
    since: Instant,
    heard: usize,
}

struct Session {
    id: u64,
    stop: Option<oneshot::Sender<()>>,
    audio_tx: mpsc::UnboundedSender<Vec<i16>>,
    _audio: Option<audio::Capture>,
    _screen: Option<capture::Capture>,
    up: bool,
    /// Live sees the screen as well; and what it should know about our work goes here.
    sees: bool,
    notes: mpsc::UnboundedSender<String>,
}

pub struct Opts {
    pub source: Source,
    pub sim: Option<Arc<Sim>>,
    pub execute: bool,
    /// Play the wav while the session is still connecting, as a real microphone would.
    pub early_audio: bool,
    /// Leave after the wav ended and everything is quiet, or after this long.
    pub once: Option<Duration>,
    pub autostart: bool,
    /// The microphone already shown to the user at the start.
    pub mic: String,
    /// Test only: pretend the user clicks this long after the first word.
    pub touch: VecDeque<(Duration, Option<(i32, i32)>)>,
    /// Test only: pretend the user types these, each once the one before is done.
    pub say: VecDeque<String>,
}

pub struct Agent {
    pub cfg: Config,
    pub view: Arc<View>,
    /// The display shown in the newest picture.
    display: usize,
    /// The display the model asked for, until its picture arrives.
    switching: Option<usize>,
    pub log: Log,
    pub ledger: Ledger,
    pub vision: Arc<Vision>,
    pub store: Arc<FrameStore>,
    pages: Arc<Pages>,
    pub generation: Arc<AtomicU64>,
    pub jobs: std::sync::mpsc::Sender<Job>,
    pub tx: mpsc::UnboundedSender<Ev>,
    pub opts: Opts,
    hearing: Hearing,
    /// Presses of the key to talk with whose words have not been passed on yet.
    talks: VecDeque<Talk>,
    /// The last recording that could not be written down.
    unwritten: Unwritten,
    /// What the user has typed so far.
    typing: String,
    /// A question that waits for the first picture.
    put_off: Option<&'static str>,
    /// Pictures from before this moment are too old to go by.
    fresh: Option<Instant>,
    session: Option<Session>,
    task: Task,
    flights: BTreeMap<u64, Flight>,
    /// Where the conversation goes on from, if there is one.
    head: Option<Head>,
    /// Answers that were acted on and then given up before their end; it may still come.
    tails: BTreeMap<u64, Known>,
    /// What became of steps that were not even begun: the answer, the function call, the kind of step, the result.
    fates: Vec<(u64, String, String, String)>,
    /// A question that waits for the end of the answer it follows from.
    held: Option<(Instant, &'static str)>,
    line_failures: u32,
    line_failed: Instant,
    /// The model wants a sharp picture.
    sharp: bool,
    /// The part of the screen it wants to see enlarged, and the answer that asked for it.
    closer: Option<(u64, [i32; 4])>,
    /// What the user reads at the top of the screen.
    name: Option<String>,
    bar: Option<Bar>,
    /// Since when Live listens.
    greeted: Instant,
    tip: Tip,
    /// The user has turned around; nothing has been done since.
    halted: bool,
    /// The user has stopped everything; until they say something new nothing is begun.
    stopped: bool,
    acting: Option<Acting>,
    pub ink: Ink,
    /// Set while the answer in `acting` draws.
    marking: Option<Marking>,
    placed: Vec<Placed>,
    tracker: Tracker,
    /// Since when something that a mark points at is gone, and when the model last got a picture.
    lost_since: Instant,
    looked: Instant,
    /// Look at the screen again once it is ready: since when that is wanted, and why.
    look: Option<(Instant, &'static str)>,
    /// The screen before the user clicked.
    before_click: Option<Arc<Frame>>,
    /// Marks the user closed, and when.
    closed: Vec<(String, Instant)>,
    replies: u32,
    /// How many steps each answer had that did something.
    rows: Vec<usize>,
    /// When the user took over, and how much had been heard by then.
    paused: Option<(Instant, usize)>,
    next: Arc<Next>,
    confirm: Option<Confirm>,
    dirty: bool,
    deaf_until: Instant,
    last_voice: Instant,
    reconnects: u32,
    /// Live is gone: when to connect again.
    reopen: Option<Instant>,
    /// Looks at left-over texts still to come, and when something was last drawn or written.
    tidy: (usize, Instant),
    wav_ended: Option<Instant>,
    monitor: Monitor,
    mic: String,
    mic_lost: bool,
    /// Chunks and overruns since the last `mic_level` line in the log, and when that was.
    mic_stats: (u32, u32, f32, Instant),
    counter: u64,
    practice: bool,
    /// Tasks that are over or were put off.
    past: VecDeque<Past>,
    /// What Live said to itself last.
    said: (Instant, String),
}

pub struct Parts {
    pub cfg: Config,
    pub view: Arc<View>,
    pub log: Log,
    pub ledger: Ledger,
    pub vision: Arc<Vision>,
    pub store: Arc<FrameStore>,
    pub pages: Arc<Pages>,
    pub generation: Arc<AtomicU64>,
    pub next: Arc<Next>,
    pub tip: Tip,
    pub jobs: std::sync::mpsc::Sender<Job>,
    pub tx: mpsc::UnboundedSender<Ev>,
    pub ink: Ink,
    pub opts: Opts,
    pub hearing: Hearing,
}

/// The instructions say how large a text of ours usually is, as a part of the screen. Where that is far off, because the display has another shape
/// or scaling, it is said in pixels.
fn usual_text(screen: (u32, u32), scale: f32, sent: (u32, u32)) -> String {
    // one line with the space around it, and one Chinese character
    let (line, letter) = (40.0 * scale / screen.1 as f32, crate::annotate::FONT * scale / screen.0 as f32);
    if (0.02..=0.05).contains(&line) && (0.004..=0.015).contains(&letter) {
        return String::new();
    }
    format!(" On this screen a line of text of yours in the normal size is {:.0} pixels high, and a Chinese character {:.0} wide.", line * sent.1 as f32, letter * sent.0 as f32)
}

impl Agent {
    pub fn new(p: Parts) -> Self {
        let now = Instant::now();
        let Parts { cfg, view, log, ledger, vision, store, pages, generation, next, tip, jobs, tx, ink, opts, hearing } = p;
        let practice = !opts.execute && opts.sim.is_none();
        let news = tx.clone();
        let tracker = Tracker::start(store.clone(), ink.watch.clone(), move |n| news.send(Ev::Track(n)).is_ok());
        Self {
            practice,
            view,
            display: 0,
            switching: None,
            cfg,
            log,
            ledger,
            vision,
            store,
            pages,
            generation,
            jobs,
            tx,
            opts,
            session: None,
            task: Task::new(1, matches!(hearing, Hearing::Held(_))),
            hearing,
            talks: VecDeque::new(),
            unwritten: None,
            typing: String::new(),
            put_off: None,
            fresh: None,
            flights: BTreeMap::new(),
            head: None,
            tails: BTreeMap::new(),
            fates: vec![],
            held: None,
            line_failures: 0,
            line_failed: Instant::now(),
            sharp: false,
            closer: None,
            name: None,
            bar: None,
            greeted: now,
            tip,
            halted: false,
            stopped: false,
            acting: None,
            ink,
            marking: None,
            placed: Vec::new(),
            tracker,
            lost_since: now,
            looked: now,
            look: None,
            before_click: None,
            closed: vec![],
            replies: 0,
            rows: vec![],
            paused: None,
            next,
            confirm: None,
            dirty: false,
            deaf_until: now,
            last_voice: now,
            reconnects: 0,
            reopen: None,
            tidy: (0, now),
            wav_ended: None,
            monitor: Monitor::new(now),
            mic: "测试音频".into(),
            mic_lost: false,
            mic_stats: (0, 0, 0.0, now),
            counter: 1,
            past: VecDeque::new(),
            said: (now, String::new()),
        }
    }

    fn next_id(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }

    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Ev>) {
        let t0 = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(40));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if self.opts.autostart {
            self.open_session();
        }
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        // Windows allows a few seconds for this, enough to let go of everything and book the costs
        let mut closing = tokio::signal::windows::ctrl_close().ok();
        loop {
            tokio::select! {
                Some(ev) = rx.recv() => self.on(ev),
                _ = tick.tick() => {
                    self.on_tick();
                    if let Some(max) = self.opts.once {
                        let idle = self.flights.is_empty() && self.acting.is_none() && self.look.is_none() && !self.listening() && self.put_off.is_none() && self.task.touched.elapsed() > Duration::from_secs(4);
                        let over = self.wav_ended.is_some_and(|t| t.elapsed() > Duration::from_secs(4)) && idle && self.confirm.is_none();
                        if over || t0.elapsed() > max || (self.session.is_none() && t0.elapsed() > Duration::from_secs(1)) {
                            break;
                        }
                    }
                }
                _ = &mut ctrl_c => break,
                _ = async {
                    match &mut closing {
                        Some(c) => drop(c.recv().await),
                        None => std::future::pending().await,
                    }
                } => break,
            }
        }
        self.drop_work();
        ui::live(String::new());
        if let Some(s) = self.session.take_if(|s| s.stop.is_some()) {
            self.finish_session(s);
            // wait for the final usage report of the speech session
            let _ = tokio::time::timeout(Duration::from_secs(6), async {
                while let Some(ev) = rx.recv().await {
                    if matches!(ev, Ev::Listen(_, ListenEv::Down { .. })) {
                        break;
                    }
                }
            })
            .await;
        }
        let (run, today, total) = self.ledger.spent();
        let (all, rows, most) = (self.rows.len(), self.rows.iter().filter(|n| **n > 1).count(), self.rows.iter().max().copied().unwrap_or(0));
        self.log.ev("exit", json!({"usd": run, "acting_answers": all, "with_several_steps": rows, "most_steps": most}));
        say!("费用：本次 ${run:.4}，今日 ${today:.3}，累计 ${total:.3}");
        if self.vision.auth.plan().is_some() {
            say!("模型请求使用 ChatGPT 订阅，按 API 价格约 ${:.4}。用量：{}", self.ledger.worth(), crate::chatgpt::USAGE);
        }
    }

    fn on(&mut self, ev: Ev) {
        match ev {
            Ev::Listen(id, e) => {
                if self.session.as_ref().is_some_and(|s| s.id == id) {
                    self.on_listen(e)
                }
            }
            Ev::Model(id, size, e) => self.on_model(id, size, e),
            Ev::Executed(o) => self.on_executed(o),
            Ev::Guard(g) => self.on_guard(g),
            Ev::ScreenWaited(task) => {
                if task == self.task.id && self.flights.is_empty() && self.acting.is_none() {
                    self.screen_ready();
                }
            }
            Ev::Audio(e) => self.on_audio(e),
            Ev::Track(n) => self.on_track(n),
            Ev::Written(id, words, left) => self.on_written(id, words, left),
            Ev::Typed(t) => self.on_typed(t),
        }
        self.show_bar();
    }

    /// What stands at the top of the screen while something is going on: what the model calls it, and the button that stops it.
    fn bar(&self) -> Option<Bar> {
        if !self.session.as_ref().is_some_and(|s| s.up) {
            return None;
        }
        let t = &self.task;
        let begun = self.acting.is_some() || self.name.is_some() || t.steps.iter().any(|s| s.flight > 0);
        let working = begun && t.engaged && t.finished.is_none() && (!t.resting || t.waiting.is_some() || t.step) && !self.halted && self.paused.is_none() && self.confirm.is_none();
        let text = match &self.name {
            _ if self.recording() => return Some(self.at_the_top("聆听中", working)),
            _ if self.listening() && !self.key_is_down() => return Some(self.at_the_top("正在转写", working)),
            _ if !working && !self.whole() && self.greeted.elapsed() < GREETING => return Some(self.at_the_top("聆听中", false)),
            _ if !working => return None,
            Some(n) => n,
            None if t.step => "等待用户操作",
            None => "执行中",
        };
        Some(self.at_the_top(text, true))
    }

    fn at_the_top(&self, text: &str, stop: bool) -> Bar {
        let d = self.view.displays().get(self.display).copied();
        Bar { text: text.into(), stop, screen: d.map_or([0, 0, 1920, 1080], |d| [d.x, d.y, d.w as i32, d.h as i32]), scale: d.map_or(1.0, |d| d.scale as f32 / 100.0) }
    }

    fn show_bar(&mut self) {
        let bar = self.bar();
        if bar == self.bar {
            return;
        }
        self.log.ev("bar", json!({"what": match &bar { None => "off", Some(b) if !b.stop => "listening", _ if self.name.is_some() => "name", _ => "working" }}));
        // nothing for our pointer to do for now
        if bar.as_ref().is_none_or(|b| !b.stop) || self.task.step {
            self.tip.leave();
        }
        if self.cfg.screen.stop_button {
            self.tip.bar(bar.clone());
        }
        self.bar = bar;
    }

    // ---- session ----

    fn open_session(&mut self) {
        if self.ledger.exhausted() {
            say!("已达到费用上限（[budget]）");
            return;
        }
        if let Some(p) = self.vision.auth.plan() {
            p.go();
        }
        let id = self.next_id();
        let ((stop, stop_rx), (audio_tx, audio_rx), (notes, notes_rx)) = (oneshot::channel(), mpsc::unbounded_channel(), mpsc::unbounded_channel());
        let mut s = Session { id, stop: Some(stop), audio_tx, _audio: None, _screen: None, up: false, sees: false, notes };
        if !self.whole() && (matches!(self.opts.source, Source::Mic(_)) || self.opts.early_audio) && !self.open_audio(&mut s) {
            return;
        }
        if self.opts.sim.is_none() {
            s._screen = Some(capture::start(self.store.clone(), self.cfg.screen.fps, self.view.clone()));
        }
        if let Hearing::Always { live, key, http } = &self.hearing {
            let listener = Listener {
                key: key.clone(),
                line_url: at(&live.url, "live/sessions"),
                screen: live.watch.then(|| self.store.clone()),
                model: live.clone(),
                ledger: self.ledger.clone(),
                log: self.log.clone(),
                http: http.clone(),
                prompts: self.vision.prompts.clone(),
            };
            let tx = self.tx.clone();
            tokio::spawn(listener.run(audio_rx, notes_rx, stop_rx, move |e| drop(tx.send(Ev::Listen(id, e)))));
        } else {
            s.stop = None;
            self.open_whole(&mut s);
        }
        let vision = self.vision.clone();
        let hold = self.ledger.hold(&self.cfg.provider.model, &self.cfg.provider.tier, 0);
        let (warm_up, whole) = (self.cfg.model.quick, self.whole());
        if let Some(l) = self.line() {
            l.open();
        }
        tokio::spawn(async move {
            vision.warm().await;
            // the first request after a while is about half a second slower on the server side
            if let Some(h) = hold.filter(|_| warm_up) {
                vision.ask(Ask::quick(Task::new(0, whole).quick_prompt(), (false, false)), h, |_, _| ()).await;
            }
        });
        self.session = Some(s);
        self.last_voice = Instant::now();
        self.log.ev("session_open", json!({}));
        if whole {
            return self.play();
        }
        say!("● 连接中");
    }

    fn open_audio(&mut self, s: &mut Session) -> bool {
        let tx = self.tx.clone();
        match audio::start(&self.opts.source, s.audio_tx.clone(), move |e| drop(tx.send(Ev::Audio(e)))) {
            Ok(a) => {
                s._audio = Some(a);
                true
            }
            Err(e) => {
                say!("无法打开麦克风：{e:#}");
                false
            }
        }
    }

    fn on_audio(&mut self, e: AudioEv) {
        if matches!(e, AudioEv::Opened(_) | AudioEv::Level(_)) {
            self.mic_is_open();
        }
        match e {
            AudioEv::Opened(m) => {
                self.log.ev("mic_open", json!({"name": m.name, "default": m.default, "rate": m.rate, "channels": m.channels, "format": m.format}));
                // the one announced at the start needs no second line
                let (back, m2) = (std::mem::take(&mut self.mic_lost), m.to_string());
                if back || m2 != self.opts.mic {
                    say!("麦克风{}：{m2}", if back { "已恢复" } else { "" });
                    self.opts.mic = m2;
                }
                self.mic = m.name;
            }
            AudioEv::Level(l) => {
                self.monitor.level(l);
                let s = &mut self.mic_stats;
                (s.0, s.2) = (s.0 + 1, s.2.max(l));
            }
            AudioEv::Glitch => self.mic_stats.1 += 1,
            AudioEv::Lost(why) => {
                self.log.ev("mic_lost", json!({"why": why}));
                if !std::mem::replace(&mut self.mic_lost, true) {
                    say!("麦克风中断：{why}，正在重新打开");
                }
            }
            AudioEv::Ended => {
                self.wav_ended = Some(Instant::now());
                self.log.ev("wav_end", json!({}));
            }
        }
    }

    /// The live line, finished captions, and a word when speech gets lost on the way.
    fn show(&mut self, now: Instant) {
        let up = self.session.as_ref().is_some_and(|s| s.up);
        let state = match &self.session {
            Some(_) if self.whole() => self.listening_line(),
            Some(s) if s.up => self.monitor.live_line(self.paused.is_some()),
            Some(_) => "○ 连接中".into(),
            None if self.reopen.is_some() => "○ 语音连接已断开，等待重连".into(),
            None if self.whole() => self.listening_line(),
            None => format!("○ 未开始，{} 开始", keys::pretty(&self.cfg.hotkeys.toggle)),
        };
        let (run, today, _) = self.ledger.spent();
        // a cheap model moves nothing in the first two places
        let digits = if run < 0.1 { 4 } else { 2 };
        ui::live(format!("{}  ${run:.digits$} / 今日 ${today:.2}  {state}", self.cfg.provider.label()));
        if let Some(c) = self.monitor.caption(now) {
            say!("{c}");
        }
        // whoever only listens while a key is held knows without hints whether there was anything to hear
        if !up || self.whole() {
            return;
        }
        if self.mic_stats.3.elapsed() > Duration::from_secs(5) {
            let (chunks, glitches, loudest, _) = std::mem::replace(&mut self.mic_stats, (0, 0, 0.0, now));
            self.log.ev("mic_level", json!({"chunks": chunks, "overruns": glitches, "loudest_db": db(loudest)}));
        }
        let max = db(self.monitor.loudest);
        let Some(h) = self.monitor.hint(now) else { return };
        // a wav file ends in silence, which is no muted microphone
        if h == Hint::Muted && self.wav_ended.is_some() {
            return;
        }
        self.log.ev("mic_hint", json!({"hint": format!("{h:?}"), "loudest_db": max}));
        let which = concat!("用 ", env!("CARGO_PKG_NAME"), " mic 检查各麦克风的音量");
        match h {
            Hint::Silent => say!("麦克风“{}”完全静音，{which}", self.mic),
            Hint::Quiet => say!("未检测到语音，最大音量 {max} dB，{which}"),
            Hint::Muted => say!("麦克风“{}”已静音", self.mic),
            Hint::Unheard => say!("有声音（最大 {max} dB）但没有识别出文字，可按两次 {} 重开会话", keys::pretty(&self.cfg.hotkeys.toggle)),
        }
    }

    fn finish_session(&mut self, mut s: Session) {
        if let Some(stop) = s.stop.take() {
            let _ = stop.send(());
        }
    }

    fn close_session(&mut self, why: &str) {
        if let Some(s) = self.session.take() {
            self.finish_session(s);
            self.talks.clear();
            self.stop_task(why);
            // whoever switches us off wants the screen back; otherwise there may be something left to read
            self.ink.post(Cmd::Fade { after: Duration::from_secs(if why == HOTKEY { 1 } else { 30 }) });
            self.log.ev("session_closed", json!({"why": why}));
            say!("○ 会话已关闭（{why}）");
        }
    }

    fn on_listen(&mut self, e: ListenEv) {
        match e {
            ListenEv::Up { ms, sees } => {
                self.log.ev("ears_up", json!({"ms": ms, "sees": sees}));
                let back = std::mem::take(&mut self.reconnects) > 0;
                self.monitor = Monitor::new(Instant::now());
                say!("● 会话已开始（{ms} ms，{}）", if sees { "音频和屏幕" } else { "仅音频" });
                if let Some(mut s) = self.session.take() {
                    (s.up, s.sees) = (true, sees);
                    self.greeted = Instant::now();
                    if s._audio.is_none() {
                        self.open_audio(&mut s);
                    }
                    self.session = Some(s);
                }
                if back {
                    self.after_the_break();
                }
            }
            ListenEv::Heard { text, end_ms } => self.on_heard(&text, end_ms),
            ListenEv::Decision { addressed, actionable, think } => {
                if !self.task.dealt_with() {
                    self.task.think = think;
                }
                self.on_decision(addressed, actionable)
            }
            ListenEv::Handed { think } => self.on_delegated(think),
            ListenEv::Said(t) => {
                let now = Instant::now();
                if now - self.said.0 > Duration::from_secs(2) {
                    self.said.1.clear();
                }
                self.said.0 = now;
                self.said.1 += &t;
                self.log.ev("live_said", json!({"text": self.log.private(&t)}));
            }
            ListenEv::Warn(e) => say!("Live 错误：{e}"),
            ListenEv::Down { error } => {
                self.session = None;
                self.log.ev("ears_down", json!({"error": error}));
                if let Some(e) = error {
                    say!("语音连接断开：{e}");
                    self.reconnects += 1;
                    if matches!(self.opts.source, Source::Wav(_)) || self.reconnects > RETRIES {
                        self.stop_task("语音连接断开");
                    } else if self.reconnects <= 3 {
                        self.open_session();
                    } else {
                        // the task is kept: a network that is gone for a while is no reason to give it up
                        self.reopen = Some(Instant::now() + later(self.reconnects - 3));
                    }
                }
            }
        }
    }

    /// Live is there again. While it was gone nothing could be asked.
    fn after_the_break(&mut self) {
        let going = self.task.engaged && self.task.finished.is_none() && !self.task.resting;
        if going && self.acting.is_none() && self.flights.is_empty() && self.look.is_none() {
            self.ask("next step");
        }
    }

    // ---- listening ----

    fn on_heard(&mut self, text: &str, end_ms: u64) {
        let now = Instant::now();
        self.last_voice = now;
        self.monitor.heard(text, now);
        if now < self.deaf_until || text.is_empty() {
            return;
        }
        let t = &mut self.task;
        if now - t.last_heard > Duration::from_millis(900) {
            t.utterance.clear();
        }
        t.utterance += text;
        t.heard += text;
        t.phrase_checked = false;
        if !t.nothing_new(text) {
            t.unseen.get_or_insert(now);
        }
        (t.last_heard, t.touched) = (now, now);
        // what is done is not taken up again for the tail of its sentence
        if t.finished.is_none() || !t.nothing_new(text) {
            t.silence_looks = 0;
            t.finished = None;
        }
        self.log.ev("heard", json!({"text": self.log.private(text), "end_ms": end_ms}));
        // the request may be turning around: nothing decided before these words may still be carried out
        if self.confirm.is_none() && phrases::turned_around(&self.task.heard, text.len()) && (self.acting.is_some() || !self.flights.is_empty()) {
            self.log.ev("turned_around", json!({}));
            self.interrupt();
            self.halted = true;
            self.unname();
            if self.acting.is_none() {
                self.ask("correction");
            }
        }
        // the previous piece was meant for us, so this one most likely is too: no need to wait for the verdict
        if self.task.addressed >= self.cfg.live.gate && self.task.finished.is_none() {
            self.ask_quick();
        }
    }

    fn on_decision(&mut self, addressed: f64, actionable: f64) {
        self.log.ev("decision", json!({"addressed": addressed, "actionable": actionable}));
        let gate = self.cfg.live.gate;
        self.task.addressed = addressed;
        self.monitor.for_us = Some(addressed >= gate);
        if addressed < gate {
            return;
        }
        self.task.spoken_to();
        self.stopped = false;
        if !self.go_on() || self.task.finished.is_some() {
            return; // nothing new was said since then
        }
        self.ask_quick();
        let len = self.task.heard.len();
        if actionable < self.cfg.live.act_gate || self.flights.values().any(|f| !f.quick && !f.used && f.known.heard == len) {
            return; // not certain yet, or these words are already being looked at
        }
        self.task.engaged = true;
        if let Some(c) = &self.confirm {
            // still answering the question, or already asking for something else?
            let said = self.task.since(c.heard);
            let short = said.chars().count() < 6 && c.since.elapsed() < CONFIRM_FRESH;
            if short || [said, &self.task.utterance].iter().any(|s| phrases::is_confirm(s) || phrases::is_refusal(s)) {
                return;
            }
            self.answer(false, "the user did not confirm and said something else");
        }
        self.ask("speech");
    }

    /// After the user has taken over, only new words go on with the task.
    fn go_on(&mut self) -> bool {
        let Some((since, at)) = self.paused else { return true };
        // the tail of a sentence spoken while grabbing the mouse does not count as "go on"
        if self.task.heard.len() == at || self.task.last_heard < since + Duration::from_millis(800) {
            return false;
        }
        self.paused = None;
        self.log.ev("resume", json!({}));
        say!("▶ 继续");
        true
    }

    /// Live wants something done now. The questions about every new piece of speech are often faster, so what was said may have
    /// been dealt with already.
    fn on_delegated(&mut self, think: bool) {
        let (len, now) = (self.task.heard.len(), Instant::now());
        let words = len > 0 && self.task.last_heard.elapsed() < ABOUT_WORDS;
        let busy = self.acting.is_some() || self.flights.values().any(|f| !f.quick && !f.used && !f.looks() && (!words || f.known.heard == len));
        let known = words && self.task.dealt_with();
        self.log.ev("handed", json!({"think": think, "words": words, "busy": busy, "known": known}));
        if now < self.deaf_until || busy || known || self.confirm.is_some() {
            return;
        }
        if !words && (self.paused.is_some() || self.stopped) || !self.go_on() {
            return; // the user is at work
        }
        if !words && !self.task.engaged {
            // talk that was not meant for us stays here
            self.forget_talk();
        }
        self.task.engaged = true;
        self.task.finished = None;
        if words {
            self.task.spoken_to();
            self.task.addressed = self.task.addressed.max(self.cfg.live.gate);
            self.monitor.for_us = Some(true);
            self.stopped = false;
            self.task.think = think;
            return self.ask("live");
        }
        self.task.touched = now;
        self.ask(WATCHED);
    }

    /// Words that were not meant for us go. Every place in the text that somebody keeps has to go back with them.
    fn forget_talk(&mut self) {
        self.task.forget_talk();
        let (id, len) = (self.task.id, self.task.heard.len());
        if let Some(p) = &mut self.paused {
            p.1 = p.1.min(len);
        }
        if let Some(c) = &mut self.confirm {
            c.heard = c.heard.min(len);
        }
        for k in self.flights.values_mut().map(|f| &mut f.known).chain(self.tails.values_mut()).chain(self.head.as_mut().map(|h| &mut h.known)) {
            if k.task == id {
                k.heard = k.heard.min(len);
            }
        }
    }

    /// Something Live should know about our work.
    fn tell(&self, what: &str) {
        if let Some(s) = self.session.as_ref().filter(|s| s.sees) {
            let _ = s.notes.send(format!("双手：{}", clip(what, 300)));
        }
    }

    // ---- asking the model ----

    /// The line for one long conversation, if there is to be one.
    fn line(&self) -> Option<&crate::conversation::Line> {
        let usable = self.line_failures < LINE_FAILURES || self.line_failed.elapsed() > LINE_PAUSE;
        self.vision.line.as_ref().filter(|_| self.cfg.model.session && usable)
    }

    fn ask(&mut self, why: &'static str) {
        let looks = after_marks(why);
        if self.session.is_none() || self.paused.is_some() && !looks || self.confirm.is_some() {
            self.put_off = None;
            return;
        }
        // Live may remember what an earlier task was waiting for
        if self.task.heard.trim().is_empty() && (!matches!(why, WATCHED | TIDY) || self.past.is_empty()) {
            return;
        }
        // to go on from an answer it has to be there completely
        if follows(why) && self.held.is_none() && self.flights.values().any(|f| f.won && f.abort.is_none()) {
            self.held = Some((Instant::now(), why));
            return;
        }
        self.held = None;
        if self.acting.is_some() || self.flights.values().filter(|f| !f.quick).count() >= self.cfg.model.max_parallel {
            self.dirty = true;
            return;
        }
        let Some(frame) = self.picture() else {
            return if self.whole() { self.put_off(why) } else { say!("尚无画面") };
        };
        self.put_off = None;
        let conn = self.line().and_then(|l| {
            l.open();
            l.number()
        });
        if self.head.as_ref().is_some_and(|h| Some(h.at.conn) != conn || h.tokens > self.cfg.provider.keep_tokens) {
            self.begin_anew("too long, or the connection is a new one");
        }
        let several = self.view.displays().len() > 1;
        if self.vision.case.screens != several {
            Arc::make_mut(&mut self.vision).case.screens = several;
        }
        let back = if looks { vec![] } else { self.task.back.clone() };
        // without a memory of earlier pictures each of them has to be a good one
        let small = self.vision.case.small && conn.is_some() && !self.sharp;
        let size = self.vision.size(&frame, small);
        let views = if looks { vec![] } else { self.views(&frame, size) };
        let images = 1 + back.len() + views.len();
        let Some(hold) = self.ledger.hold(&self.cfg.provider.model, &self.cfg.provider.tier, images) else {
            return self.close_session("达到费用上限");
        };
        self.dirty = false;
        (self.look, self.before_click, self.task.again) = (None, None, None);
        self.looked = Instant::now();
        let spent = self.ledger.model();
        self.task.begun.get_or_insert((self.looked, spent));
        // a look at the marks does not take the task up again
        self.task.resting &= looks;
        if !looks {
            self.task.unseen = None;
            (self.task.waiting, self.task.step) = (None, false);
            self.task.back_for = self.task.back_for.saturating_sub(1);
            if self.task.back_for == 0 {
                self.task.back.clear();
            }
        }
        if matches!(why, "speech" | "live") {
            (self.task.screen_waits, self.task.glanced) = (0, false);
        }
        // nobody stops it but the model itself, so from time to time it has to know how long it has been at this
        let (acts, every) = (self.task.acts(), self.cfg.session.check_steps);
        let long = !looks && every > 0 && acts >= self.task.checked + every;
        if long {
            self.task.checked = acts;
            self.log.ev("long", json!({"acts": acts - self.task.spoken.1, "s": self.task.spoken.0.elapsed().as_secs()}));
        }
        let think = self.task.think && !looks && !matches!(why, "hedge" | "meanwhile") && self.cfg.provider.think != "none";
        let id = self.next_id();
        let basis = Basis { frame: frame.clone(), foreground: self.foreground(), marks: self.ink.watch.rev(), insist: false };
        let known = Known { task: self.task.id, heard: self.task.heard.len(), steps: self.task.steps.len(), frame: frame.clone(), sharp: !small || self.cfg.provider.small_height == FULL, page: self.pages.newest(), back: !back.is_empty(), think };
        self.log.ev("ask", json!({"id": id, "why": why, "heard": self.task.heard.chars().count(), "images": images, "height": size.1, "parts": views.iter().map(|v| v.area).collect::<Vec<_>>(), "screen": frame.display + 1, "think": think,
            "line": conn, "from": self.head.as_ref().map(|h| h.flight), "tokens": self.head.as_ref().map(|h| h.tokens)}));
        let layout = displays::layout(&self.view.displays(), frame.display);
        let mut text = match &self.head {
            Some(h) => {
                let moved = h.known.frame.display != frame.display && !layout.is_empty();
                self.news(h) + &if moved { format!("\n{layout}") } else { String::new() } + &self.pages.list(&frame, h.known.page)
            }
            None => self.task.prompt(&layout, &self.ink.watch.seen()) + &self.earlier() + &self.pages.list(&frame, 0),
        };
        text += &(self.murmur() + &self.marks_text(&frame, size));
        text += &self.notes(why, long.then(|| acts - self.task.spoken.1), think);
        text += &self.state(&frame, size);
        let link = conn.map(|conn| Link {
            conn,
            from: self.head.as_ref().map(|h| h.at.clone()),
            results: self.head.as_ref().map_or(vec![], |h| self.results(h)),
            thinking: self.head.as_ref().is_some_and(|h| h.known.think),
        });
        self.launch(id, why, Ask { frame: Some(frame), back, text, marks: (false, false), views, think, size, link }, hold, basis, known);
    }

    /// Parts of the screen that go along enlarged: what the model wanted to see, the place it has pressed without anything happening there,
    /// and the halves if the user wants them.
    fn views(&self, frame: &Frame, sent: (u32, u32)) -> Vec<crops::View> {
        if !self.vision.case.parts {
            return vec![];
        }
        let scale = self.view.scale(frame.display) as f64;
        let whole = Whole { screen: (frame.w, frame.h), sent, scale };
        let (mut views, b) = (vec![], &self.cfg.provider);
        if b.halves {
            views.extend(whole.halves());
        }
        views.extend(self.closer.map(|(_, part)| whole.closer(part)));
        // only what the newest answer did last: later ones have seen what came of it
        let last = self.task.steps.iter().rfind(|s| !s.mark).filter(|s| s.unmoved && self.head.as_ref().is_none_or(|h| h.flight == s.flight));
        let at = last.and_then(|s| s.point).map(|(x, y)| (x - frame.x, y - frame.y)).filter(|&(x, y)| x >= 0 && y >= 0 && x < frame.w as i32 && y < frame.h as i32);
        views.extend(at.filter(|_| b.show_press).map(|p| whole.pressed(p)));
        views
    }

    /// What the user's own files say about the occasion of this question. `long`: so many answers since the last words, if that is to be said.
    fn notes(&self, why: &str, long: Option<usize>, think: bool) -> String {
        let mut text = String::new();
        let mut note = |name: &str, values: &[(&str, u64)]| {
            let n = self.vision.prompts.note(name, values);
            if !n.trim().is_empty() {
                text += &format!("\n{n}");
            }
        };
        if let Some(answers) = long {
            note("long", &[("answers", answers as u64), ("minutes", self.task.spoken.0.elapsed().as_secs().div_ceil(60))]);
        }
        if self.task.only_looked >= ONLY_LOOKING {
            note("only_looking", &[("answers", self.task.only_looked as u64)]);
        }
        if why == "screen" && self.task.screen_waits > WAIT_LOOKS {
            note("waiting", &[("seconds", self.task.waiting_since.elapsed().as_secs())]);
        }
        match why {
            REVIEW => note("review", &[]),
            CLICKED => note("clicked", &[]),
            LOST => note("lost", &[]),
            TIDY => note("tidy", &[]),
            WATCHED => note("watched", &[]),
            _ => {}
        }
        if think {
            say!("… 规划中");
            note("think", &[]);
        }
        text
    }

    /// What was said and done before this task.
    fn earlier(&self) -> String {
        let old: Vec<_> = self.past.iter().filter(|p| p.at.elapsed() < EARLIER_FOR).collect();
        if old.is_empty() {
            return String::new();
        }
        let mut s = String::from("\nEarlier tasks, newest last. They help to understand what the user means now, and to go on with one of them if they want that:");
        for (i, p) in old.iter().enumerate() {
            let few = i + EARLIER_LAST < old.len();
            s += &format!("\n- {} s ago the user said: {}", p.at.elapsed().as_secs(), clip(p.task.heard.trim(), if few { 120 } else { 300 }));
            let lines = p.task.lines(true, |_, _| true);
            let first = lines.iter().filter(|l| !p.task.steps[l.step].aside()).count().saturating_sub(EARLIER_STEPS[few as usize]);
            let mut n = 0;
            for l in &lines {
                // names and notes stay, however old they are
                let note = p.task.steps[l.step].aside();
                n += !note as usize;
                if note || n > first {
                    s += &format!("\n    {}", clip(&l.text, 300));
                }
            }
            s += &format!("\n    {}", p.ending);
        }
        s
    }

    /// What Live makes of it.
    fn murmur(&self) -> String {
        if self.said.0.elapsed() > SAID_FOR || self.said.1.trim().is_empty() {
            return String::new();
        }
        format!("\nSomeone who hears and watches everything says (names and numbers may be wrong; what counts is what the user said and what you see): {}", clip(self.said.1.trim(), 200))
    }

    /// The time, and the state of the user's pointer and keys.
    fn state(&self, frame: &Frame, size: (u32, u32)) -> String {
        let ((x, y), held) = if self.opts.sim.is_some() || cfg!(test) { ((960, 540), vec![]) } else { crate::input::real_pointer() };
        let (x, y) = frame.from_desktop(x as f32, y as f32, size);
        // Windows does not say who holds a key down
        let ours = self.task.holding();
        let held = if ours.is_empty() { held } else { vec![] };
        let ours = if ours.is_empty() { String::new() } else { format!(" You still hold down {}.", ours.join(", ")) };
        format!(
            "\nIt is {}. Nothing on the screen has changed for {} ms. The user's mouse pointer is at ({x}, {y}), and they hold down {}.{ours}{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            frame.at.elapsed().as_millis(),
            if held.is_empty() { "nothing".into() } else { held.join(", ") },
            usual_text((frame.w, frame.h), self.view.scale(frame.display), size)
        )
    }

    /// What has been said and done since the answer from which the conversation goes on, apart from its own steps.
    fn news(&self, h: &Head) -> String {
        let (mut s, mut words) = (String::new(), false);
        let past = self.past.iter().map(|p| (&p.task, p.ending));
        for (t, ending) in past.chain([(&self.task, "")]).filter(|t| t.0.id >= h.known.task) {
            let (h0, s0) = if t.id == h.known.task { (h.known.heard, h.known.steps) } else { (0, 0) };
            let new = t.since(h0).trim();
            if !new.is_empty() {
                s += &format!("The user says: {new}\n");
                words = true;
            }
            for st in t.steps.iter().skip(s0).filter(|st| st.flight != h.flight) {
                s += &format!("Besides your last answer: {} -> {}\n", st.text, st.result);
            }
            if ending == STOPPED {
                s += &format!("{ending}\n");
            }
        }
        if !words {
            s += "The user has said nothing new.\n";
        }
        s + &self.task.silence()
    }

    /// What became of the function calls of the answer from which the conversation goes on. Each of them needs a word.
    fn results(&self, h: &Head) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = vec![];
        for (id, name) in &h.calls {
            if out.iter().any(|o| o.0 == *id) {
                continue;
            }
            let steps = self.past.iter().map(|p| &p.task).chain([&self.task]).flat_map(|t| &t.steps).filter(|s| s.call == *id);
            // a name or a note works in any case
            let mut all: Vec<(&str, &str)> = steps.filter(|s| !s.aside()).map(|s| (s.text.split('(').next().unwrap_or(""), s.result.as_str())).collect();
            all.extend(self.fates.iter().filter(|f| f.1 == *id).map(|f| (f.2.as_str(), f.3.as_str())));
            let asked = h.calls.iter().filter(|c| c.0 == *id && !aside(&c.1)).count();
            let unread = all.iter().any(|a| a.1.starts_with(UNREAD));
            let left = if unread { "not carried out: it came after what could not be read" } else { "not carried out: something else came first" };
            let text = match (all.as_slice(), asked) {
                ([], 0) => "ok".into(),
                ([], _) => if matches!(name.as_str(), "wait" | "done" | "look_closer") { "ok" } else { left }.into(),
                ([one], 1) => one.1.to_string(),
                _ => {
                    let mut s = String::new();
                    for (i, (name, result)) in all.iter().enumerate() {
                        s += if i > 0 && all[i - 1].1 == *result { ", " } else if i > 0 { "; " } else { "" };
                        s += name;
                        if all.get(i + 1).is_none_or(|n| n.1 != *result) {
                            s += &format!(" -> {result}");
                        }
                    }
                    if asked > all.len() {
                        s += &format!("; the last {}: {left}", asked - all.len());
                    }
                    s
                }
            };
            out.push((id.clone(), text));
        }
        out
    }

    /// The conversation goes on from this answer.
    fn adopt(&mut self, flight: u64, known: Known, at: Option<From>, calls: Vec<(String, String)>, tokens: u64) {
        let Some(at) = at.filter(|_| self.head.as_ref().is_none_or(|h| h.flight < flight)) else { return };
        if known.back {
            (self.task.back_for, self.task.back) = (0, vec![]);
        }
        if known.sharp {
            self.sharp = false;
        }
        self.closer.take_if(|c| c.0 < flight);
        self.fates.retain(|f| f.0 >= flight);
        self.head = Some(Head { flight, at, calls, tokens, known });
    }

    /// The next question tells in words what has been, without the old pictures.
    fn begin_anew(&mut self, why: &str) {
        if let Some(h) = self.head.take() {
            self.log.ev("anew", json!({"why": why, "tokens": h.tokens}));
        }
    }

    /// Give up these questions. The answers that something came of may still have their end to come.
    fn drop_flights(&mut self, which: impl Fn(&Flight) -> bool) {
        for (id, f) in std::mem::take(&mut self.flights) {
            if !which(&f) {
                self.flights.insert(id, f);
            } else if f.won && f.abort.is_none() {
                self.tails.insert(id, f.known.clone());
            }
        }
    }

    /// The name goes from the screen, and the model has to know that.
    fn unname(&mut self) {
        if let Some(n) = self.name.take() {
            self.counter += 1;
            let id = self.counter as usize;
            let text = format!("the user interrupted, and the name {n:?} is no longer shown");
            self.task.steps.push(Step { private: true, mark: true, ..Step::plain(id, &text, "", "the user reads it no longer") });
        }
    }

    /// A name for the user or a note for later: neither done to the computer nor drawn.
    fn jot(&mut self, flight: u64, call: String, a: Action) {
        self.counter += 1;
        let (id, label) = (self.counter as usize, a.label());
        say!("◆ {label}");
        let result = match &a {
            Action::Task { name } => {
                self.name = name.as_ref().map(|n| clip(n.trim(), 16)).filter(|n| !n.is_empty());
                (self.halted, self.task.resting) = (false, false);
                if name.is_some() { "shown at the top of the screen" } else { "taken away" }
            }
            _ => "kept",
        };
        self.task.steps.push(Step { flight, call, private: true, mark: true, ..Step::plain(id, &a.describe(), &label, result) });
        (self.task.engaged, self.task.touched) = (true, Instant::now());
    }

    /// The same for a quick question, which cannot change them: enough to know which one the user means.
    fn quick_marks(seen: &Seen) -> String {
        let mut s = String::new();
        if !seen.marks.is_empty() {
            s += "\nYour marks on the screen now, newest last:";
        }
        let more = seen.marks.len().saturating_sub(MARKS_LAST);
        if more > 0 {
            s += &format!("\n- {more} older ones; if the user means one of these, call wait");
        }
        for m in &seen.marks[more..] {
            s += &format!("\n- {:?}: {}", m.id, m.kind);
            if !m.text.is_empty() {
                s += &format!(" {:?}", clip(&m.text, TEXT_SHOWN));
            }
        }
        if !seen.past.is_empty() {
            s += "\nTexts you wrote that are gone, newest last:";
        }
        for p in &seen.past {
            s += &format!("\n- {:?}: {:?}", p.id, clip(&p.text, TEXT_GONE));
        }
        s
    }

    /// What there is of ours on the screen, and what there was, for the model. `frame`: the picture it gets.
    fn marks_text(&self, frame: &Frame, (w, h): (u32, u32)) -> String {
        let (seen, mut s) = (self.ink.watch.seen(), String::new());
        let over = |id: &str| seen.covers.iter().find(|(c, _)| c == id).map(|(_, r)| Rect { x0: r[0] as i32, y0: r[1] as i32, x1: r[2] as i32, y1: r[3] as i32 });
        if !seen.marks.is_empty() {
            s += "\nYour marks on the screen now:";
        }
        for m in &seen.marks {
            let (a, b) = (frame.from_desktop(m.area[0], m.area[1], (w, h)), frame.from_desktop(m.area[2], m.area[3], (w, h)));
            let here = b.0 > 0 && b.1 > 0 && a.0 < w as i32 && a.1 < h as i32;
            s += &if here { format!("\n- {}, from ({}, {}) to ({}, {})", m.what, a.0, a.1, b.0, b.1) } else { format!("\n- {}, on another screen", m.what) };
            if !m.text.is_empty() {
                s += &format!(". Written {} s ago{}", m.since.elapsed().as_secs(), if m.stay == Stay::Keep { ", stays until you erase it" } else { "" });
            }
            // under a text the model sees nothing, and what sticks out at its edge is easily missed
            let placed = self.placed.iter().find(|p| p.id == m.id);
            if placed.is_some_and(|p| p.lost) {
                s += ". What it pointed at is not there any more";
            } else if let Some((p, r)) = placed.filter(|_| !m.text.is_empty()).zip(over(&m.id)).filter(|_| here)
                && self.store.changed_around(&p.frame, frame, r)
            {
                s += ". The screen around it has changed since it was put there, so it may hide something now";
            }
        }
        if !seen.past.is_empty() {
            s += "\nTexts you wrote that are gone, newest last:";
        }
        for p in &seen.past {
            let how = if p.how == How::Closed { ", closed by the user" } else { "" };
            s += &format!("\n- {:?}, gone for {} s{how}: {:?}", p.id, p.at.elapsed().as_secs(), p.text);
        }
        s
    }

    /// Live often takes a long request for unfinished until its last word. So while somebody talks to us, new words are looked at with a
    /// picture from time to time, whatever Live thinks can be done about them.
    fn ask_meanwhile(&mut self) {
        let every = Duration::from_millis(self.cfg.live.ask_every_ms);
        if every.is_zero() || self.whole() || self.task.unseen.is_none_or(|t| t.elapsed() < every) || self.task.addressed < self.cfg.live.gate {
            return;
        }
        // whoever is at work, or about to look, sees the new words with the next question anyway
        let busy = self.acting.is_some() || self.look.is_some() || self.held.is_some() || self.paused.is_some() || self.confirm.is_some();
        let asked = self.flights.values().filter(|f| !f.quick);
        if busy || self.task.finished.is_some() || self.task.trouble > 4 || asked.clone().any(|f| f.think && !f.used) || asked.count() >= self.cfg.model.max_parallel || self.picture().is_none() {
            return;
        }
        self.task.engaged = true;
        self.ask("meanwhile");
    }

    /// Words only, no screenshot: much faster, and enough to know that an app has to be opened.
    fn ask_quick(&mut self) {
        let len = self.task.heard.len();
        let quick = || self.flights.values().filter(|f| f.quick);
        if !self.cfg.model.quick || self.session.is_none() || self.paused.is_some() || self.confirm.is_some() || self.acting.is_some() {
            return;
        }
        if quick().any(|f| f.known.heard == len) || self.task.trouble > 4 {
            return;
        }
        let seen = self.ink.watch.seen();
        let marks = (!seen.marks.is_empty(), !seen.past.is_empty());
        // a couple of characters cannot name an app, but they can say that the marks may go
        if self.task.heard.chars().filter(|c| c.is_alphanumeric()).count() < if marks.0 || marks.1 { 2 } else { 3 } {
            return;
        }
        let Some(frame) = self.picture() else { return };
        let Some(hold) = self.ledger.hold(&self.cfg.provider.model, &self.cfg.provider.tier, 0) else { return };
        let spent = self.ledger.model();
        self.task.begun.get_or_insert((Instant::now(), spent));
        // the newest words say the most, so the oldest question makes room for them
        if quick().count() >= self.cfg.model.max_parallel
            && let Some(old) = self.flights.iter().find(|(_, f)| f.quick).map(|(id, _)| *id)
        {
            self.flights.remove(&old);
        }
        let id = self.next_id();
        let known = Known { task: self.task.id, heard: len, steps: self.task.steps.len(), frame: frame.clone(), sharp: true, page: 0, back: false, think: false };
        let basis = Basis { frame, foreground: self.foreground(), marks: seen.rev, insist: false };
        self.log.ev("ask", json!({"id": id, "why": "quick", "heard": self.task.heard.chars().count(), "images": 0}));
        let text = self.task.quick_prompt() + &Self::quick_marks(&seen);
        self.launch(id, "quick", Ask::quick(text, marks), hold, basis, known);
    }

    fn launch(&mut self, id: u64, why: &'static str, ask: Ask, hold: Hold, basis: Basis, known: Known) {
        let (quick, think, lined) = (ask.frame.is_none(), ask.think, ask.link.is_some());
        let (vision, tx) = (self.vision.clone(), self.tx.clone());
        let h = tokio::spawn(async move { vision.ask(ask, hold, |size, e| drop(tx.send(Ev::Model(id, size, e)))).await });
        let abort = (!lined).then(|| h.abort_handle());
        self.flights.insert(id, Flight { t0: Instant::now(), why, basis, abort, known, won: false, quick, got: false, used: false, hedged: false, think, waits: None, alive: Instant::now(), heard_of: Instant::now(), misread: false, first: None });
    }

    fn foreground(&self) -> u64 {
        // tests must not depend on what the user is doing meanwhile
        self.opts.sim.as_ref().map_or_else(|| if cfg!(test) { 0 } else { crate::input::real_foreground() }, |s| s.foreground())
    }

    /// The first answer that wants to do something wins; answers to older questions are dropped.
    fn claim(&mut self, id: u64) -> bool {
        if let Some(a) = &self.acting {
            return a.flight == id && a.running.is_none() && a.idle.is_none();
        }
        let Some(f) = self.flights.get_mut(&id).filter(|f| !f.used) else { return false };
        f.won = true;
        let basis = f.basis.clone();
        self.flights.retain(|&k, _| k == id);
        self.halted = false;
        // whatever is given up is given up with a new number, so what is held down for the next answer stays down
        let generation = self.generation.load(Ordering::Relaxed);
        self.dirty = false;
        let (seen, front) = (basis.clone(), basis.foreground);
        self.acting = Some(Acting { flight: id, generation, basis, running: None, seen, front, queue: VecDeque::new(), closed: false, idle: None, pressed: vec![], insist: false });
        true
    }

    fn on_model(&mut self, id: u64, size: (u32, u32), e: ModelEv) {
        // nobody else is at work, or this answer has been drawing so far
        let mine = self.acting.as_ref().is_none_or(|a| a.flight == id && a.running.is_none() && self.marking.is_some());
        let Some(f) = self.flights.get_mut(&id) else {
            // given up before its end, but the conversation can go on from it
            if let ModelEv::End { calls, tokens, place, .. } = e
                && let Some(known) = self.tails.remove(&id)
            {
                self.adopt(id, known, place, calls, tokens);
            }
            return;
        };
        f.heard_of = Instant::now();
        // the user has the mouse, or only the marks are in question
        let only_marks = self.paused.is_some() || f.looks();
        let (ms, frame) = (f.t0.elapsed().as_millis() as u64, f.basis.frame.clone());
        let (words, thought) = (f.known.heard, f.think);
        if matches!(e, ModelEv::Aim { .. } | ModelEv::Growing { .. } | ModelEv::Call { .. }) {
            f.first.get_or_insert(ms);
        }
        match e {
            ModelEv::Aim { x, y } => {
                f.got = true;
                if !only_marks && mine && self.marking.is_none() && self.claim(id) {
                    let a = self.acting.as_ref().expect("claimed");
                    let (x, y) = frame.to_desktop(x, y, size);
                    let _ = self.jobs.send(Job::Aim { gen_: a.generation, x, y, basis: a.basis.clone() });
                }
            }
            ModelEv::Coming => f.alive = Instant::now(),
            ModelEv::Alive => {}
            ModelEv::Misread { name, written, call } => {
                f.got = true;
                let fields: Vec<_> = fields(&written).closed.into_iter().map(|f| f.0).collect();
                self.log.ev("misread", json!({"id": id, "ms": ms, "name": clip(&name, 40), "fields": fields}));
                // only the answer that is being carried out is worth correcting
                if !f.quick && self.acting.as_ref().is_none_or(|a| a.flight == id) {
                    (f.won, f.misread) = (true, true);
                    self.cannot_read(id, &name, &written, call);
                }
            }
            // after a step there is no drawing without a look
            ModelEv::Growing { .. } if f.used => {}
            ModelEv::Growing { action } => {
                f.got = true;
                self.mark(id, action, size, None);
            }
            ModelEv::Call { action, call } => {
                f.got = true;
                let shown = if action.private() { self.log.private_step(&action.describe()) } else { json!(action.describe()) };
                let stale_words = !self.task.nothing_new(self.task.since(f.known.heard));
                self.log.ev("call", json!({"id": id, "ms": ms, "action": shown, "stay": action.stays()}));
                if aside(&action.name()) {
                    // whoever is at work may name and note things; an answer that comes too late may not
                    if self.acting.as_ref().is_none_or(|a| a.flight == id) && !f.looks() {
                        f.won = true;
                        self.jot(id, call, action);
                    }
                    return;
                }
                if f.used {
                    return if !f.quick && self.acting.as_ref().is_some_and(|a| a.flight == id) {
                        self.in_a_row(action, call, size, only_marks)
                    } else {
                        // too late: the next question is under way
                        self.log.ev("ignored", json!({"id": id, "action": action.name()}))
                    };
                }
                match action {
                    Action::Wait { on } => {
                        if mine && !f.quick {
                            f.waits = Some(on);
                        }
                    }
                    Action::Done => {
                        if mine && (f.why == TIDY || f.why == REVIEW && self.task.step) {
                            // the marks are fine, and the user goes on with what they show
                            f.won = true;
                        } else if mine && !stale_words {
                            f.won = true;
                            self.task.led_to(words, thought);
                            self.finish();
                        }
                    }
                    a if a.is_mark() => {
                        // newer words may have changed the question; then the task goes on
                        let last = matches!(a, Action::Reply { finished: true, .. } | Action::Erase { only: true, .. } | Action::ShowAgain { .. });
                        if self.mark(id, a, size, Some(call)) {
                            self.task.led_to(words, thought);
                            if last && !stale_words {
                                self.finish();
                            }
                        }
                    }
                    a if only_marks || self.marking.is_some() && a.point().is_some() => {
                        // not now; or decided without seeing the marks that were just drawn, so it is decided again with them
                        self.log.ev("ignored", json!({"id": id, "action": a.name()}));
                        // and what comes after it relies on it
                        if let Some(a) = self.acting.as_mut().filter(|a| a.flight == id) {
                            a.closed = true;
                        }
                    }
                    Action::AskConfirm { what } => {
                        // a whole sentence that has come since then is to be read first
                        let overtaken = f.known.heard < self.task.heard.len() && matches!(self.hearing, Hearing::Held(_));
                        if mine && self.confirm.is_none() && !overtaken {
                            f.won = true;
                            self.task.led_to(words, thought);
                            self.start_confirm(id, call, what);
                        }
                    }
                    Action::SwitchDisplay { screen } => {
                        if self.claim(id) {
                            (self.acting, self.marking) = (None, None);
                            self.task.led_to(words, thought);
                            self.switch_display(id, call, screen);
                        }
                    }
                    Action::LookBack { pages } => {
                        if self.claim(id) {
                            (self.acting, self.marking) = (None, None);
                            self.task.led_to(words, thought);
                            self.look_back(id, call, pages);
                        }
                    }
                    Action::LookCloser { part } => {
                        if self.claim(id) {
                            (self.acting, self.marking) = (None, None);
                            self.task.led_to(words, thought);
                            self.look_closer(id, call, part);
                            self.ask("look closer");
                        }
                    }
                    a => {
                        if self.claim(id) && self.acting.as_ref().is_some_and(|a| !a.closed) {
                            self.marking = None;
                            self.task.led_to(words, thought);
                            self.begin(a.with_points(|p| frame.to_desktop(p.0, p.1, size)), call, false);
                        }
                    }
                }
            }
            ModelEv::End { ms, usage, usd, tier, calls, tokens, place } => {
                let names: Vec<_> = calls.iter().map(|c| c.1.as_str()).collect();
                self.log.ev("answered", json!({"id": id, "ms": ms, "usage": usage, "usd": usd, "tier": tier, "calls": names, "tokens": tokens}));
                let steps = names.iter().filter(|c| !draws(c) && !ends_the_answer(c) && !aside(c) && **c != "pause").count();
                if steps > 0 && !f.quick {
                    self.rows.push(steps);
                }
                // an answer without a single thing that could be carried out is no better than none
                let did = self.task.steps.iter().any(|s| s.flight == id && !s.call.is_empty());
                let fruitless = !f.quick && !did && (f.misread || names.is_empty() && self.vision.lenient());
                self.task.trouble = if fruitless { self.task.trouble + 1 } else { 0 };
                let only_jots = !names.is_empty() && names.iter().all(|c| aside(c));
                if !f.quick {
                    self.task.only_looked = if steps > 0 { 0 } else { self.task.only_looked + 1 };
                }
                let f = self.flights.remove(&id).expect("found above");
                let waits = f.waits;
                if f.abort.is_none() {
                    self.line_failures = 0;
                }
                if f.won {
                    self.adopt(id, f.known.clone(), place, calls, tokens);
                }
                self.account(&f, usd);
                self.flight_over(id, waits, Some(&f.basis.frame));
                if let Some((_, why)) = self.held.take() {
                    self.ask(why);
                } else if only_jots && self.acting.is_none() && self.flights.values().all(|f| f.quick) {
                    // the name comes first, the step with the next answer
                    self.ask("next step");
                } else if (f.misread || fruitless) && !f.looks() && self.acting.is_none() && self.look.is_none() && self.task.finished.is_none() && self.flights.values().all(|f| f.quick) {
                    self.once_more("next step", "模型多次返回无效步骤");
                }
            }
            ModelEv::Failed(err) => {
                self.log.ev("ask_failed", json!({"id": id, "ms": ms, "error": err}));
                say!("模型请求失败：{err}");
                let (quick, looks, lined) = self.flights.remove(&id).map_or((false, false, false), |f| (f.quick, f.looks(), f.abort.is_none()));
                if lined {
                    // what is still there of the conversation is not certain, so the next question tells everything again
                    self.begin_anew("failed");
                    (self.line_failures, self.line_failed) = (self.line_failures + 1, Instant::now());
                    if self.line_failures == LINE_FAILURES {
                        say!("长连接不可用，改用单次请求");
                    }
                }
                if (quick || looks) && self.marking.as_ref().is_none_or(|m| m.flight != id) {
                    return; // the request with the screenshot does the same job; and marks can do without a second look
                }
                self.task.trouble += 1;
                let acted = self.task.steps.iter().any(|s| s.flight == id);
                self.flight_over(id, None, None);
                if let Some((_, why)) = self.held.take() {
                    self.ask(why);
                } else if !acted && !looks && self.flights.is_empty() {
                    self.once_more("retry", "无法连接模型");
                }
            }
        }
    }

    /// Nothing came of the last answer. It is asked again, later and later if that goes on.
    fn once_more(&mut self, why: &'static str, trouble: &str) {
        match self.task.trouble {
            ..=2 => self.ask(why),
            n if n <= RETRIES => self.task.again = Some(Instant::now() + later(n - 2)),
            _ => {
                self.task.resting = true;
                say!("{trouble}，已停止当前任务");
            }
        }
    }

    /// A step the program cannot read. The model is told what it wrote and how that is written; what came before stays done.
    fn cannot_read(&mut self, flight: u64, name: &str, written: &str, call: String) {
        let how = self.vision.how_to_write(name);
        say!("→ 无效步骤{}，已退回模型重写", if name.is_empty() || name == ACT { String::new() } else { format!(" {name}") });
        let result = format!("{UNREAD}: {} — {how}", clip(written, UNREAD_SHOWN));
        self.counter += 1;
        // the call is left out here, for its result comes from `fates`
        self.task.steps.push(Step { flight, private: true, mark: true, ..Step::plain(self.counter as usize, &format!("{name}(?)"), "", &result) });
        self.fates.push((flight, call, name.into(), result));
        // a mark that cannot be drawn stands in nobody's way, but after anything else the next step would come too early
        if draws(name) {
            return;
        }
        if let Some(a) = self.acting.as_mut() {
            a.closed = true;
            if a.idle.is_some() {
                self.go_on_in_the_row();
            } else {
                self.announce();
            }
        }
    }

    /// What this answer took, and at the end of a task what all of them did.
    fn account(&mut self, f: &Flight, usd: f64) {
        let name = &self.cfg.provider.name;
        if f.won || !f.quick {
            let first = f.first.filter(|_| f.won).map_or(String::new(), |ms| format!("首个动作 {:.1} 秒，", ms as f64 / 1000.0));
            say!("  {name}：{first}共 {:.1} 秒，${usd:.4}", f.t0.elapsed().as_secs_f64());
        }
        let t = &mut self.task;
        if f.known.task != t.id {
            return;
        }
        t.answers += !f.quick as u32;
        if let (Some(end), Some((begun, spent)), false) = (t.finished, t.begun, t.told) {
            t.told = true;
            say!("  任务共 {:.1} 秒，{} 次看图请求，${:.4}", (end - begun).as_secs_f64(), t.answers, self.ledger.model() - spent);
        }
    }

    /// `seen`: the picture this answer goes by.
    fn flight_over(&mut self, id: u64, waits: Option<WaitFor>, seen: Option<&Frame>) {
        if let Some(a) = &self.acting {
            if a.flight == id && a.idle.is_some() {
                self.row_over();
            } else if a.flight == id && a.running.is_none() {
                match self.marking.take() {
                    Some(m) => self.marks_over(m, waits, seen),
                    // the pointer was already moving, but the click never came
                    None => self.interrupt(),
                }
            } else {
                // the step being done may be a pause, and it goes by the screen if nothing comes after it
                self.announce();
            }
            return;
        }
        if waits == Some(WaitFor::Screen) && self.flights.is_empty() && !self.dirty {
            self.wait_for_screen(seen);
        } else if self.dirty {
            self.ask("new words");
        } else if matches!(waits, Some(WaitFor::User | WaitFor::Step)) && self.flights.values().all(|f| f.used) {
            (self.task.resting, self.task.step) = (true, waits == Some(WaitFor::Step));
        }
    }

    /// The model wants to see the screen again once what is going on there is over. That may have happened while it was still thinking
    /// about the picture it has `seen`; then nothing more may come, and it is enough that the screen is at rest.
    fn wait_for_screen(&mut self, seen: Option<&Frame>) {
        let now = Instant::now();
        let news = seen.zip(self.store.latest()).is_some_and(|(f, l)| !self.store.calm(now).blind && self.store.differs(f, &l, now));
        if self.task.screen_waits == 0 && !self.task.glanced {
            self.task.waiting_since = now;
        }
        // the first look that comes at once is not one of those that wait, so a slow screen is waited for as long as ever
        if news && !self.task.glanced {
            self.task.glanced = true;
        } else {
            self.task.screen_waits += 1;
        }
        // Live sees when it is over; if it only listens, the screen is looked at a few times more
        let sees = self.session.as_ref().is_some_and(|s| s.sees);
        let looks = if sees { WAIT_LOOKS } else { WAIT_LOOKS_BLIND };
        if self.task.screen_waits > looks {
            let Some(f) = self.store.latest() else { return };
            self.task.waiting = Some((Instant::now(), f));
            self.task.resting = true;
            self.log.ev("waiting", json!({"looks": self.task.screen_waits}));
            if self.task.screen_waits == looks + 1 {
                say!("… 等待画面变化");
                self.tell("在等画面上的事做完，好了或者出错了就叫我");
            }
            return;
        }
        let (store, tx, task) = (self.store.clone(), self.tx.clone(), self.task.id);
        let q = Duration::from_millis(self.cfg.screen.quiet_ms);
        let patient = Settle::patient(q);
        let (since, s) = if news { (now - q, Settle { first: q, max: patient.max + q, ..patient }) } else { (now, patient) };
        std::thread::spawn(move || {
            store.settle(since, s, || false);
            let _ = tx.send(Ev::ScreenWaited(task));
        });
    }

    /// While the user has the mouse only the marks are in question.
    fn screen_ready(&mut self) {
        self.ask(if self.paused.is_some() { CLICKED } else { "screen" });
    }

    // ---- drawing and writing ----

    fn finish(&mut self) {
        if self.task.finished.is_none() {
            self.task.finished = Some(Instant::now());
            (self.name, self.task.step, self.task.told) = (None, false, false);
            self.tell("做完了");
            say!("✓ 完成");
        }
    }

    /// Draw, write, change or wipe something on the screen. `call`: the function call, once the model has finished saying what.
    /// False if another answer came first.
    fn mark(&mut self, flight: u64, a: Action, size: (u32, u32), call: Option<String>) -> bool {
        let whole = call.is_some();
        if !self.claim(flight) {
            return false;
        }
        let Some(f) = self.flights.get(&flight) else { return false };
        let (asked, why, mut frame) = (f.t0, f.why, f.basis.frame.clone());
        if self.marking.as_ref().is_none_or(|m| m.flight != flight) {
            self.marking = Some(Marking { flight, why, open: None, reply: None, drew: false });
        }
        if matches!(a, Action::Reply { near: None, .. }) {
            frame = self.store.latest().unwrap_or(frame);
        }
        let scale = self.view.scale(frame.display);
        let (x, y) = (frame.x as f32, frame.y as f32);
        let place = Place { bounds: [x, y, x + frame.w as f32, y + frame.h as f32], scale };
        let at = |p: (i32, i32)| {
            let p = frame.to_desktop(p.0, p.1, size);
            (p.0 as f32, p.1 as f32)
        };
        let cmd = match &a {
            Action::Reply { near, look, stay, text, .. } => {
                let (id, corner) = match self.marking.as_ref().and_then(|m| m.reply.clone()) {
                    Some(r) => r,
                    None => {
                        self.replies += 1;
                        (format!("r{}", self.replies), near.map_or_else(|| self.free_place(&frame, look, scale), at))
                    }
                };
                let m = self.marking.as_mut().expect("set above");
                // another answer in the same breath gets its own place
                m.reply = (!whole).then(|| (id.clone(), corner));
                let text = text.trim_end().to_string();
                Some(Cmd::Put { id, shape: Shape::Text(corner), text, look: *look, stay: *stay, answer: true, with: None, place })
            }
            Action::Label { id, x, y, with, look, stay, text } => {
                let (shape, text) = (Shape::Text(at((*x, *y))), text.trim_end().to_string());
                Some(Cmd::Put { id: id.clone(), shape, text, look: *look, stay: *stay, answer: false, with: with.clone(), place })
            }
            Action::Draw { id, pen, look, stay, text, points } => {
                let points: Vec<P> = points.iter().map(|p| at(*p)).collect();
                let put = |shape| Cmd::Put { id: id.clone(), shape, text: text.clone(), look: *look, stay: *stay, answer: false, with: None, place };
                shape(*pen, &points, scale).map(put)
            }
            Action::EditText { id, line, text } => Some(Cmd::Line { id: id.clone(), n: *line.max(&0) as usize, text: text.trim_end().into() }),
            Action::MoveMark { id, x, y } => Some(Cmd::Move { id: id.clone(), corner: at((*x, *y)) }),
            Action::Erase { id, .. } => Some(Cmd::Erase { which: id.as_str().into() }),
            Action::Restyle { id, look } => Some(Cmd::Restyle { which: id.as_str().into(), look: *look }),
            Action::ShowAgain { id } => Some(Cmd::Again { id: id.clone() }),
            _ => None,
        };
        // the user may close a text while it is still being written, or while the model thinks about an older picture
        let put = match &cmd {
            Some(Cmd::Put { id, .. }) => Some(id.clone()),
            _ => None,
        };
        let shut = put.as_ref().is_some_and(|id| self.closed.iter().any(|c| c.0 == *id && c.1 > asked));
        let m = self.marking.as_mut().expect("set above");
        m.open = put.clone().filter(|_| !whole && !shut);
        if !whole {
            if let Some(c) = cmd.filter(|_| !shut) {
                self.ink.post(c);
            }
            return true;
        }
        let effect = match cmd {
            _ if shut => None,
            Some(c) => Some(self.ink.run(c)),
            None => None,
        };
        m.drew |= put.is_some() && effect.is_some() || effect == Some(Effect::Changed) && !matches!(a, Action::Erase { .. } | Action::ShowAgain { .. });
        let result = match effect {
            None if shut => "skipped: the user has closed it",
            None => "failed: it needs two different points",
            Some(Effect::Missing) => "failed: there is no such mark or line",
            Some(_) if matches!(a, Action::Reply { .. } | Action::ShowAgain { .. }) => "shown to the user",
            Some(Effect::Same) if put.is_none() => "it was like that already",
            Some(_) => "done",
        };
        let made = put.clone().filter(|_| effect.is_some());
        if why != TIDY && made.is_some() {
            self.tidy = (TIDY_AFTER.len(), Instant::now());
        }
        let moved = if let Action::MoveMark { id, .. } = &a { Some(id.clone()) } else { put };
        if let Some(id) = moved.filter(|_| matches!(effect, Some(Effect::Changed | Effect::Same))) {
            let stamp = self.next_id();
            let live = self.ink.watch.seen().marks;
            self.placed.retain(|p| p.id != id && live.iter().any(|m| m.id == p.id));
            if let Some(m) = live.into_iter().find(|m| m.id == id && m.points) {
                self.tracker.put(Target { id: m.id, stamp, group: flight, aim: m.aim, with: m.with, area: m.area, scale, frame: frame.clone() });
            }
            self.placed.push(Placed { id, stamp, frame, lost: false });
        }
        self.counter += 1;
        let id = self.counter as usize;
        let label = a.label();
        if result.starts_with("failed") { say!("→ {label}（失败）") } else if let Action::Reply { text, .. } = &a { say!("→ 回复：{}", text.trim()) } else { say!("→ {label}") }
        self.task.steps.push(Step { flight, private: a.private(), mark: true, made, call: call.unwrap_or_default(), ..Step::plain(id, &a.describe(), &label, result) });
        (self.task.engaged, self.task.touched) = (true, Instant::now());
        true
    }

    /// Where to write if the model does not say: a calm place where nothing of ours is yet.
    fn free_place(&self, frame: &Frame, look: &Look, scale: f32) -> P {
        // the text is not known yet, so this is the room for two or three lines
        let k = scale * look.size.unwrap_or(1.0);
        let taken: Vec<_> = self.ink.watch.seen().marks.iter().map(|m| m.area).collect();
        let p = frame.calm_place(((440.0 * k) as i32, (92.0 * k) as i32), scale, &taken);
        (p.0 as f32, p.1 as f32)
    }

    /// An answer that drew something has arrived completely.
    fn marks_over(&mut self, m: Marking, waits: Option<WaitFor>, seen: Option<&Frame>) {
        self.acting = None;
        if let Some(id) = m.open {
            self.ink.post(Cmd::Discard { id });
        }
        self.task.touched = Instant::now();
        if self.dirty {
            return self.ask("new words");
        }
        if m.why == TIDY && self.task.meant == 0 {
            // tidying up is no new task
            self.task.engaged = false;
        }
        let over = self.task.finished.is_some() || matches!(waits, Some(WaitFor::User | WaitFor::Step));
        if matches!(m.why, REVIEW | TIDY) || over {
            // a look at the marks alone does not change whose turn it is
            self.task.step = waits == Some(WaitFor::Step) || self.task.step && after_marks(m.why) && self.task.finished.is_none() && waits.is_none();
            self.rest();
            // whether everything can be read and is in the right place is for the model to see, also after it has corrected something
            if m.drew && self.look.is_none() {
                self.look = Some((Instant::now(), REVIEW));
            }
        } else if waits == Some(WaitFor::Screen) {
            self.wait_for_screen(seen);
        } else if m.drew {
            // the task goes on, and the picture for the next step shows the marks as well
            self.look = Some((Instant::now(), "next step"));
        } else if m.why != "quick" || self.task.silence_looks == SILENCE_LOOKS {
            // after a quick "擦掉" the look that a short silence brings anyway sees whether anything is left to do
            self.ask("next step");
        }
    }

    /// It is the user's turn. What they said has been answered, so their silence means nothing more.
    fn rest(&mut self) {
        self.task.resting = true;
        self.task.silence_looks = SILENCE_LOOKS;
    }

    /// Marks that point at something on the screen show the user what to do.
    fn teaching(&self) -> bool {
        self.ink.watch.seen().marks.iter().any(|m| m.points)
    }

    /// The user did something while marks show what to do: these may be out of place now, or the next step is due.
    fn on_user_touch(&mut self, touch: Touch) {
        let executor = touch == Touch::Button && self.teaching() || self.task.step && matches!(touch, Touch::Button | Touch::Key);
        if !executor || self.confirm.is_some() || self.task.heard.trim().is_empty() {
            return;
        }
        // what is being checked on the old picture no longer matters
        let drawing = self.marking.as_ref().map(|m| m.flight);
        self.drop_flights(|f| f.looks() && drawing.is_none());
        if self.before_click.is_none() {
            self.before_click = self.store.latest();
        }
        self.look = Some((Instant::now() + if touch == Touch::Key { TYPED } else { Duration::ZERO }, CLICKED));
    }

    /// What marks point at has moved, is gone or is back. The model decides only about what could not be found.
    fn on_track(&mut self, n: News) {
        let known = |s: &Self, ids: Ids| -> Vec<String> { ids.into_iter().filter(|(id, t)| s.placed.iter().any(|p| p.id == *id && p.stamp == *t)).map(|i| i.0).collect() };
        match n {
            News::Moved { marks, by, frame } => {
                // a mark the model has just put somewhere else is not carried off from there
                let ids = known(self, marks);
                if ids.is_empty() || self.ink.run(Cmd::Follow { ids: ids.clone(), by }) != Effect::Changed {
                    return;
                }
                self.log.ev("marks_followed", json!({"marks": ids.len(), "by": [by.0, by.1], "after_ms": frame.at.elapsed().as_millis() as u64}));
                for p in self.placed.iter_mut().filter(|p| ids.contains(&p.id)) {
                    (p.frame, p.lost) = (frame.clone(), false);
                }
            }
            News::Back { marks } => {
                let ids = known(self, marks);
                self.placed.iter_mut().filter(|p| ids.contains(&p.id)).for_each(|p| p.lost = false);
            }
            News::Lost { marks, since } => {
                let ids = known(self, marks);
                self.placed.iter_mut().filter(|p| ids.contains(&p.id)).for_each(|p| p.lost = true);
                if ids.is_empty() || self.confirm.is_some() || self.task.heard.trim().is_empty() {
                    return;
                }
                self.log.ev("target_lost", json!({"marks": ids.len()}));
                self.lost_since = since;
                if self.look.is_none() {
                    self.look = Some((Instant::now(), LOST));
                }
            }
        }
    }

    /// Look at the screen again if that was wanted and everything is in place.
    fn look_again(&mut self, now: Instant) {
        let Some((since, why)) = self.look else { return };
        if self.acting.is_some() || self.confirm.is_some() || self.flights.values().any(|f| !f.quick) {
            return;
        }
        if now < since + if why == CLICKED { REACTED } else { SHOWN } || self.ink.watch.seen().settled_at.is_some_and(|t| now < t + SHOWN) {
            return;
        }
        if why == CLICKED && self.store.moving(Duration::from_millis(300)).is_some() && now < since + REACTED * 4 {
            return;
        }
        if why != "next step" && self.task.heard.len() > self.task.meant {
            // words nobody has judged yet: the user may be asking for something, and if not, the model does not get to read them
            if now < self.task.last_heard + Duration::from_secs(2) {
                return;
            }
            self.forget_talk();
        }
        self.look = None;
        if why == LOST {
            if self.looked > self.lost_since {
                return; // the model has seen it already
            }
        }
        if why == CLICKED {
            // whoever is being shown a step has most likely done it; otherwise a click that did nothing to the screen moved no mark either
            let same = self.before_click.take().zip(self.store.latest()).is_some_and(|(b, f)| !self.store.differs(&b, &f, since));
            if same && !self.task.step {
                return self.log.ev("click_without_effect", json!({}));
            }
            self.task.only_looked = 0;
            // the user follows the marks, so the session stays open
            (self.last_voice, self.task.touched) = (now, now);
        }
        self.ask(why);
    }

    /// The user pressed the small cross of a text.
    fn on_close(&mut self, id: String) {
        let text = self.ink.watch.seen().marks.into_iter().find(|m| m.id == id).map_or(String::new(), |m| m.text);
        self.ink.run(Cmd::Close { id: id.clone() });
        self.log.ev("mark_closed", json!({}));
        if self.task.engaged {
            self.counter += 1;
            let n = self.counter as usize;
            let what = format!("the user closed your mark {id:?}: {text:?}");
            self.task.steps.push(Step { private: true, mark: true, ..Step::plain(n, &what, "", "it is gone") });
        }
        self.closed.push((id, Instant::now()));
        if self.closed.len() > 20 {
            self.closed.remove(0);
        }
    }

    /// Texts that stay until they are erased are on the screen while nothing is being done, and may still be looked at.
    fn untidy(&self) -> bool {
        let idle = self.task.finished.is_some() || self.task.resting || !self.task.engaged;
        self.tidy.0 > 0 && idle && self.paused.is_none() && self.session.as_ref().is_some_and(|s| s.up) && !self.teaching() && !self.task.step
            && self.ink.watch.seen().marks.iter().any(|m| m.stay == Stay::Keep && !m.text.is_empty())
    }

    /// How long nobody has said or touched anything, and nothing was done either.
    fn away(&self) -> Duration {
        // tests must not depend on what the user is doing meanwhile
        let executor = if self.opts.sim.is_some() || cfg!(test) { Duration::MAX } else { crate::input::real_untouched() };
        self.last_voice.elapsed().min(self.task.touched.elapsed()).min(executor)
    }

    /// The task is over. But while marks still show the user what to do, it has to be known what for once the user has clicked.
    /// And one that has a name, or that the user has only taken over for a while, is not over because nobody says anything.
    fn end_task(&mut self, why: &str) {
        let open = self.task.finished.is_none() && (self.name.is_some() || self.paused.is_some() || self.task.step);
        if !open && (self.task.touched.elapsed() > TEACHING || !self.teaching()) {
            return self.stop_task(why);
        }
        // what is said from now on has to be meant for us again, and other talk is forgotten as usual
        self.task.addressed = 0.0;
        self.task.resting = true;
        if self.task.last_heard.elapsed() > CHATTER_CLEAR {
            self.forget_talk();
        }
    }

    // ---- acting ----

    /// One more call of the answer whose first steps are being done.
    fn in_a_row(&mut self, action: Action, call: String, size: (u32, u32), paused: bool) {
        let Some(a) = &mut self.acting else { return };
        let last = matches!(action, Action::Wait { .. });
        if let (Action::LookCloser { part }, true, false) = (&action, self.vision.case.parts, a.closed || paused) {
            // enlarged on the picture that shows what the steps before it did
            let (flight, part) = (a.flight, *part);
            a.closed = true;
            self.look_closer(flight, call, part);
        } else if a.closed || paused || !action.by_hand() {
            // drawing, waiting, finishing and questions to the user come after a look at what the steps have done;
            // and what follows them relies on them
            self.log.ev("ignored", json!({"id": a.flight, "action": action.name()}));
            a.closed = true;
        } else {
            let frame = &a.seen.frame;
            a.queue.push_back(Queued { action: action.with_points(|p| frame.to_desktop(p.0, p.1, size)), call });
            // what comes after the next picture is for the next answer
            a.closed = last;
        }
        if self.acting.as_ref().is_some_and(|a| a.idle.is_some()) {
            return self.go_on_in_the_row();
        }
        self.announce();
    }

    /// Let the executor know what comes after the current step.
    fn announce(&self) {
        let Some(a) = &self.acting else { return };
        let q = a.queue.front().map(|q| &q.action);
        let again = q.and_then(Action::point).is_some_and(|p| a.pressed.iter().any(|&o| close_by(o, p)));
        if q.is_none() && (a.closed || !self.flights.contains_key(&a.flight)) {
            return self.next.none_comes();
        }
        self.next.set(q, again);
    }

    /// The next step of the same answer, or the end of it.
    fn go_on_in_the_row(&mut self) {
        let (frame, front, marks) = (self.store.latest(), self.foreground(), self.ink.watch.rev());
        let Some(a) = &mut self.acting else { return };
        let Some(q) = a.queue.pop_front() else {
            return if a.closed { self.row_over() };
        };
        let frame = frame.unwrap_or_else(|| a.seen.frame.clone());
        a.basis = match q.action.point() {
            // the keyboard goes to whatever has the focus by now
            None => Basis { frame, foreground: ANY_WINDOW, marks, insist: a.insist },
            // pressing it may well have changed it, but must not have put another window there
            Some(p) if a.pressed.iter().any(|&o| close_by(o, p)) => Basis { frame, foreground: a.front, marks: a.seen.marks, insist: a.insist },
            // the target has to look as it did on the picture, whichever window is in front
            Some(_) => Basis { foreground: ANY_WINDOW, insist: a.insist, ..a.seen.clone() },
        };
        a.front = front;
        self.begin(q.action, q.call, true);
    }

    /// Everything the answer wanted has been done.
    fn row_over(&mut self) {
        if self.acting.take().is_some() {
            self.after_step("next step");
        }
    }

    /// `row`: comes right after another step of the same answer.
    fn begin(&mut self, action: Action, call: String, row: bool) {
        self.counter += 1;
        let id = self.counter as usize;
        let Some(a) = &mut self.acting else { return };
        a.running = Some(id);
        if !row {
            // for all of this answer: a click may come after a move to the same moving thing
            a.insist = std::mem::take(&mut self.task.sent_back);
            a.basis.insist = a.insist;
        }
        self.task.engaged = true;
        if let Some(f) = self.flights.get_mut(&a.flight) {
            f.used = true;
        }
        let (flight, point) = (a.flight, action.point());
        a.idle = None;
        let job = Job::Do { gen_: a.generation, step: id, action: action.clone(), basis: a.basis.clone(), follows: row };
        a.pressed.extend(point);
        self.task.steps.push(Step { flight, point, call, private: action.private(), ..Step::plain(id, &action.describe(), &action.label(), STARTED) });
        self.announce();
        let _ = self.jobs.send(job);
    }

    fn on_executed(&mut self, o: Outcome) {
        if let (0, Kind::Failed((why, said))) = (o.step, &o.kind) {
            // something that was to stay down did not
            self.log.ev("let_go", json!({"why": why}));
            if !self.task.holding().is_empty() {
                let n = self.next_id() as usize;
                self.task.steps.push(Step::plain(n, "release", "松开", &format!("{DONE} by the program: {why}")));
                say!("→ {said}");
            }
            return;
        }
        let Some(mut a) = self.acting.take_if(|a| a.running == Some(o.step)) else { return };
        let times = self.pressed_here(o.step);
        let Some(st) = self.task.steps.iter_mut().find(|s| s.id == o.step) else { return };
        // what was done, and nothing about whether it helped: that is for the model to see on the next picture
        st.result = match &o.kind {
            Kind::Done { .. } if self.practice => "practice run, not really carried out; treat it as done".into(),
            Kind::Done { .. } if times > 1 => format!("done; you have pressed at this place {times} times now{}", if o.drifted { DRIFTED } else { "" }),
            Kind::Done { .. } if o.drifted => format!("done{DRIFTED}"),
            Kind::Done { .. } if o.rested => "done; as the last step it did not go by its time: the next picture was taken once the screen was at rest".into(),
            Kind::Done { .. } => "done".into(),
            Kind::Stale((why, _)) => format!("skipped, nothing was pressed: {why}"),
            Kind::Covered(id) => format!("skipped, nothing was pressed: your own mark {id:?} lies over the target"),
            Kind::Aborted { typed: 0 } => "stopped before it took effect".into(),
            Kind::Aborted { typed } => format!("stopped after {typed} characters"),
            Kind::Failed((why, _)) => format!("failed: {why}"),
        };
        st.unmoved = o.kind == Kind::Done { changed: false } && ["click(", "double_click(", "right_click("].iter().any(|k| st.text.starts_with(k));
        let shown = if st.private { self.log.private_step(&st.text) } else { json!(st.text) };
        let since = |t: Instant| t.saturating_duration_since(self.task.last_heard).as_millis() as u64;
        // a step that waited for the full time: where did the screen keep moving?
        let busy = (o.acted.elapsed().as_millis() as u64 + 100 >= self.cfg.screen.max_settle_ms)
            .then(|| self.store.moving(Duration::from_millis(400)))
            .flatten()
            .map(|(r, n)| json!({"area": [r.x0, r.y0, r.x1, r.y1], "squares": n}));
        self.log.ev(
            "step",
            json!({"id": a.flight, "action": shown, "result": match &o.kind { Kind::Stale(_) => "过期".into(), Kind::Covered(_) => "被标注遮挡".into(), k => format!("{k:?}") },
                "started_ago": o.started.map(|t| t.elapsed().as_millis() as u64), "acted_ago": o.acted.elapsed().as_millis() as u64,
                "after_last_word": o.started.map(since), "kept_moving": busy, "hurried": o.hurried, "rested": o.rested, "drifted": o.drifted, "times_here": times,
                "why": match &o.kind { Kind::Stale((_, why)) => Some(*why), _ => None }}),
        );
        self.task.sent_back |= o.kind == Kind::Stale(TARGET_CHANGED);
        let result = match &o.kind {
            Kind::Done { .. } if self.practice => "仅记录".into(),
            Kind::Done { .. } if o.drifted => "已执行，目标区域在截图后有变化".into(),
            Kind::Done { .. } if times > 1 => format!("已执行，同一位置第 {times} 次"),
            Kind::Done { .. } => "已执行".into(),
            Kind::Stale((_, why)) => format!("未执行，{why}"),
            Kind::Covered(_) => "未执行，目标被标注遮挡".into(),
            Kind::Aborted { typed: 0 } => "已取消".into(),
            Kind::Aborted { typed } => format!("已中断，已输入 {typed} 个字"),
            Kind::Failed((_, why)) => format!("失败，{why}"),
        };
        say!("→ {}（{result}）", st.label);
        let news = format!("{}（{result}）", st.label);
        self.tell(&news);
        // the rest is only given up if this step could not be done at all, or the user has something else in mind by now
        let going = matches!(o.kind, Kind::Done { .. }) && self.generation.load(Ordering::Relaxed) == a.generation;
        if !going && !a.queue.is_empty() {
            self.leave_out(a.flight, std::mem::take(&mut a.queue), matches!(o.kind, Kind::Done { .. } | Kind::Aborted { .. }));
        }
        if o.kind == Kind::Failed(OUT_OF_REACH) {
            // what to do about it is for the model to say, but the user should know how it could be done
            self.log.ev("admin_window", json!({}));
            say!("  以管理员身份运行本程序才能操作此窗口");
        }
        self.task.touched = Instant::now();
        match o.kind {
            Kind::Done { .. } => {
                (self.task.screen_waits, self.task.glanced) = (0, false);
                let more = going && (!a.queue.is_empty() || !a.closed && self.flights.contains_key(&a.flight));
                (a.running, a.idle) = (None, Some(Instant::now()));
                self.acting = Some(a);
                if more { self.go_on_in_the_row() } else { self.row_over() }
            }
            k => {
                self.drop_flights(|_| true);
                self.after_step(if matches!(k, Kind::Stale(_) | Kind::Covered(_)) { "stale" } else { "not done" });
            }
        }
    }

    /// How many times this task has pressed where this step did, itself included, if more than one answer did so.
    fn pressed_here(&self, step: usize) -> usize {
        let Some(st) = self.task.steps.iter().find(|s| s.id == step) else { return 0 };
        let kind = |s: &Step| s.text.split('(').next().map(String::from);
        let there: Vec<&Step> = self.task.steps.iter().filter(|s| {
            let never = ["skipped", "stopped", "failed", "not done"].iter().any(|r| s.result.starts_with(r));
            !never && kind(s) == kind(st) && matches!(kind(s).as_deref(), Some("click" | "double_click" | "right_click")) && s.point.zip(st.point).is_some_and(|(p, q)| close_by(p, q))
        }).collect();
        if there.iter().any(|s| s.flight != st.flight) { there.len() } else { 0 }
    }

    /// Steps of an answer that are not done because of the one before them.
    fn leave_out(&mut self, flight: u64, rest: VecDeque<Queued>, user: bool) {
        self.counter += 1;
        let id = self.counter as usize;
        let list = |f: fn(&Action) -> String, by: &str| rest.iter().map(|q| f(&q.action)).collect::<Vec<_>>().join(by);
        let private = rest.iter().any(|q| q.action.private());
        let why = if user { "not done: the user spoke or took over first" } else { "not done: the step before could not be done" };
        self.fates.extend(rest.iter().map(|q| (flight, q.call.clone(), q.action.name().to_string(), why.to_string())));
        self.log.ev("left_out", json!({"id": flight, "steps": rest.len(), "user": user}));
        say!("→ {}（未执行，{}）", list(Action::label, "、"), if user { "有新的输入" } else { "前一步失败" });
        self.task.steps.push(Step { flight, private, ..Step::plain(id, &list(Action::describe, ", then "), "", why) });
    }

    fn after_step(&mut self, why: &'static str) {
        // record-only on the real screen: nothing happened, so looking again only makes sense after new words
        if self.practice {
            self.task.silence_looks = SILENCE_LOOKS;
            self.task.resting = true;
            return;
        }
        self.ask(why);
    }

    /// Cancel everything that was decided so far, keep the task.
    fn interrupt(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.drop_flights(|_| true);
        (self.dirty, self.look, self.held, self.put_off) = (false, None, None, None);
        if let Some(id) = self.marking.take().and_then(|m| m.open) {
            self.ink.post(Cmd::Discard { id });
        }
        // the executor reports back within milliseconds if something was running; the next question is asked then
        self.acting.take_if(|a| a.running.is_none());
    }

    fn drop_work(&mut self) {
        self.interrupt();
        self.acting = None;
        self.take_question();
        self.paused = None;
        self.before_click = None;
    }

    /// End the current task. It is kept, for the user may want to go on with it.
    fn stop_task(&mut self, why: &str) {
        self.drop_work();
        (self.name, self.halted, self.sharp, self.closer) = (None, false, false, None);
        let by_user = matches!(why, SAID_STOP | HOTKEY_STOP | PRESSED_STOP);
        if by_user {
            // not even a look whether the texts on the screen are still needed
            (self.stopped, self.tidy.0) = (true, 0);
            self.tell("用户叫停了。用户说新的话之前，不用叫我");
        }
        let id = self.next_id();
        let task = std::mem::replace(&mut self.task, Task::new(id, matches!(self.hearing, Hearing::Held(_))));
        if task.engaged || !task.steps.is_empty() {
            self.log.ev("task_end", json!({"why": why, "steps": task.steps.len()}));
            self.remember(task, by_user);
        }
    }

    /// Keep what the task was about, and how far it got.
    fn remember(&mut self, mut task: Task, stopped: bool) {
        task.forget_talk();
        if task.heard.trim().is_empty() {
            return;
        }
        for s in task.steps.iter_mut().filter(|s| s.result == STARTED) {
            s.result = "stopped by the user; it may or may not have taken effect".into();
        }
        (task.back, task.waiting) = (vec![], None);
        let ending = if task.finished.is_some() { "It was finished." } else if stopped { STOPPED } else { "It was not finished." };
        self.past.push_back(Past { at: Instant::now(), task, ending });
        if self.past.len() > EARLIER {
            self.past.pop_front();
        }
    }

    // ---- confirmation and takeover ----

    fn start_confirm(&mut self, id: u64, call: String, what: String) {
        self.interrupt();
        self.counter += 1;
        let step = self.counter as usize;
        let (say, or) = self.how_to_answer();
        say!("需要确认：{what}\n  {say}“确认”{or}或按 {} 执行，{say}“不要”{or}取消", keys::pretty(&self.cfg.hotkeys.confirm));
        self.log.ev("confirm_asked", json!({"what": self.log.private(&what)}));
        self.task.steps.push(Step { flight: id, call, private: true, ..Step::plain(step, &format!("ask_confirm({what:?})"), "", "waiting for the user") });
        self.confirm = Some(Confirm { step, since: Instant::now(), heard: self.task.heard.len() });
        self.task.utterance.clear();
        self.task.phrase_checked = true;
        if let Some(f) = self.store.latest() {
            let scale = self.view.scale(f.display);
            let (x, y, look) = (f.x as f32, f.y as f32, Look::default());
            let text = format!("需要确认：{what}\n{say}“确认”执行，{say}“不要”取消");
            let place = Place { bounds: [x, y, x + f.w as f32, y + f.h as f32], scale };
            let shape = Shape::Text(self.free_place(&f, &look, scale));
            self.ink.post(Cmd::Put { id: QUESTION.into(), shape, text, look, stay: Stay::Keep, answer: true, with: None, place });
        }
        if self.opts.execute {
            let _ = unsafe { windows::Win32::System::Diagnostics::Debug::MessageBeep(windows::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK) };
        }
    }

    /// The question is answered or dropped, so it goes from the screen too.
    fn take_question(&mut self) -> Option<Confirm> {
        let c = self.confirm.take()?;
        self.ink.run(Cmd::Discard { id: QUESTION.into() });
        Some(c)
    }

    fn answer(&mut self, yes: bool, words: &str) {
        let Some(c) = self.take_question() else { return };
        if let Some(s) = self.task.steps.iter_mut().find(|s| s.id == c.step) {
            s.result = words.into();
        }
        self.log.ev("confirm_answer", json!({"yes": yes, "ms": c.since.elapsed().as_millis() as u64}));
        say!("{}", if yes { "已确认" } else { "已取消" });
        self.task.touched = Instant::now();
        if yes {
            self.ask("confirmed");
        }
    }

    fn on_guard(&mut self, g: GuardEv) {
        match g {
            GuardEv::Toggle => match self.session {
                Some(_) => self.close_session(HOTKEY),
                None if self.reopen.take().is_some() => {
                    self.stop_task(HOTKEY);
                    say!("○ 停止重连");
                }
                None => self.open_session(),
            },
            GuardEv::Miss { missing, extra } => {
                self.log.ev("hotkey_miss", json!({"missing": keys::modifier_names(missing), "extra": keys::modifier_names(extra)}));
                let n = keys::modifier_names(if missing != 0 { missing } else { extra });
                let what = if missing != 0 { "未按下" } else { "多余" };
                say!("快捷键不完整：{n} {what}，应为 {}", keys::pretty(&self.cfg.hotkeys.toggle));
            }
            GuardEv::Talk(down) => self.on_talk(down),
            GuardEv::Confirm => self.answer(true, CONFIRMED),
            GuardEv::Stop => {
                self.talks.clear();
                self.stop_task(HOTKEY_STOP);
                self.ink.post(Cmd::Erase { which: annotate::Which::All });
                self.deaf_until = Instant::now() + Duration::from_millis(1000);
                say!("■ 已停止");
            }
            GuardEv::Halt => {
                self.talks.clear();
                self.stop_task(PRESSED_STOP);
                // the end of a sentence that was still on its way does not start anything again
                self.deaf_until = Instant::now() + Duration::from_millis(1000);
                say!("■ 已停止");
            }
            GuardEv::Takeover(touch) => {
                let going = !self.task.steps.is_empty() && self.task.finished.is_none() && !self.task.resting;
                // before the first step there is nothing to stop: the user may click where the command is meant to go
                let busy = self.acting.is_some() && self.marking.is_none() || going;
                if busy && self.paused.is_none() && self.confirm.is_none() {
                    // the executor stops; drawing and writing may go on, as they are in nobody's way
                    self.generation.fetch_add(1, Ordering::Relaxed);
                    self.acting.take_if(|a| a.running.is_none() && self.marking.is_none());
                    self.drop_flights(|f| f.quick || f.used);
                    self.dirty = false;
                    self.paused = Some((Instant::now(), self.task.heard.len()));
                    self.counter += 1;
                    let id = self.counter as usize;
                    self.task.steps.push(Step::plain(id, "the user took over mouse and keyboard", "", "the screen may be different now"));
                    self.log.ev("takeover", json!({"what": format!("{touch:?}")}));
                    let how = if self.whole() { format!("{}继续", self.how_to_talk()) } else { "说话继续".into() };
                    say!("‖ 已暂停（{touch}），{how}");
                }
                self.on_user_touch(touch);
            }
            GuardEv::Close(id) => self.on_close(id),
        }
    }

    /// The model wants to see earlier screens again.
    fn look_back(&mut self, flight: u64, call: String, pages: Vec<i32>) {
        self.counter += 1;
        let id = self.counter as usize;
        let text = Action::LookBack { pages: pages.clone() }.describe();
        let shown = |p: &i32| self.task.back.iter().any(|b| b.0 == *p);
        let found: Vec<_> = pages.iter().take(BACK_MOST).filter_map(|&p| Some((p, self.pages.get(p)?))).collect();
        let result = match () {
            _ if found.is_empty() => "failed: there is no such earlier screen".to_string(),
            _ if pages.iter().all(shown) => "it is shown already".into(),
            _ if self.flights.get(&flight).is_some_and(|f| f.abort.is_none()) => "done, shown together with the next screenshot".into(),
            _ => format!("done, shown together with the next {BACK_FOR} screenshots"),
        };
        self.log.ev("look_back", json!({"pages": pages, "found": found.len()}));
        say!("→ 查看之前的画面（{} 张）", found.len());
        self.task.steps.push(Step { flight, call, mark: true, ..Step::plain(id, &text, "", &result) });
        if !found.is_empty() {
            (self.task.back, self.task.back_for) = (found, BACK_FOR);
        }
        self.task.touched = Instant::now();
        self.ask("looked back");
    }

    /// The model wants to read something it cannot make out.
    fn look_closer(&mut self, flight: u64, call: String, part: Option<[i32; 4]>) {
        self.counter += 1;
        let (id, a) = (self.counter as usize, Action::LookCloser { part });
        let sharp = self.flights.get(&flight).is_some_and(|f| f.known.sharp);
        let result = match () {
            _ if self.vision.case.parts => "done, that part comes enlarged with the next screenshot",
            _ if sharp => "the last screenshot was sharp already, there is no sharper one",
            _ => "done, the next screenshot is sharp",
        };
        self.log.ev("look_closer", json!({"id": flight, "sharp_already": sharp, "part": part}));
        say!("→ {}", a.label());
        self.task.steps.push(Step { flight, call, mark: true, ..Step::plain(id, &a.describe(), "", result) });
        match part {
            Some(p) if self.vision.case.parts => self.closer = Some((flight, p)),
            _ => self.sharp = true,
        }
        (self.task.engaged, self.task.touched) = (true, Instant::now());
    }

    // ---- displays ----

    fn switch_display(&mut self, flight: u64, call: String, screen: i32) {
        self.counter += 1;
        let id = self.counter as usize;
        let i = (screen - 1).max(0) as usize;
        let text = format!("switch_display({screen})");
        if screen < 1 || !self.view.switch(i) {
            self.task.steps.push(Step { flight, call, ..Step::plain(id, &text, "", &format!("failed: there is no screen {screen}")) });
            return self.ask("no such screen");
        }
        self.task.resting = false;
        self.task.steps.push(Step { flight, call, ..Step::plain(id, &text, "", "done, the screenshot shows it now") });
        self.log.ev("display_wanted", json!({"screen": screen}));
        if self.display == i {
            return self.ask("switched");
        }
        self.switching = Some(i);
        if let Some(s) = &self.opts.sim {
            s.refresh();
        }
    }

    /// The newest picture shows another display than before.
    fn on_display(&mut self, to: usize) {
        let from = std::mem::replace(&mut self.display, to);
        let chosen = self.switching.take() == Some(to);
        let name = displays::name_zh(&self.view.displays(), to);
        self.log.ev("display", json!({"from": from + 1, "to": to + 1, "by": if chosen { "model" } else { "front window" }}));
        say!("↔ {name}{}", if chosen { "" } else { "（跟随前台窗口）" });
        // what was decided on a picture of the other display no longer fits
        self.drop_flights(|f| !f.quick && f.basis.frame.display != to);
        if self.acting.as_ref().is_some_and(|a| a.running.is_none()) {
            self.interrupt();
        }
        if !chosen && !self.task.steps.is_empty() {
            self.counter += 1;
            let id = self.counter as usize;
            self.task.steps.push(Step::plain(id, &format!("the view moved to screen {}", to + 1), "", "the window in front is there"));
        }
        let going = self.task.engaged && self.task.finished.is_none() && !self.task.resting;
        if self.acting.is_none() && (going || chosen) {
            self.ask("display");
        }
    }

    // ---- time ----

    fn on_tick(&mut self) {
        let now = Instant::now();
        self.show(now);
        if let Some(d) = self.store.latest().map(|f| f.display).filter(|&d| d != self.display) {
            self.on_display(d);
        }
        if let Some((_, at)) = self.opts.touch.pop_front_if(|(t, _)| self.log.since_audio().is_some_and(|a| a > *t)) {
            self.on_guard(GuardEv::Takeover(Touch::Button));
            if let (Some((x, y)), Some(s)) = (at, &self.opts.sim) {
                s.apply(&Action::Click { x, y });
            }
        }
        let quiet = now - self.task.last_heard;
        if !self.task.phrase_checked && quiet >= PHRASE_SETTLED {
            self.task.phrase_checked = true;
            let u = self.task.utterance.clone();
            if self.confirm.is_some() {
                if phrases::is_confirm(&u) {
                    return self.answer(true, CONFIRMED);
                }
                if phrases::is_refusal(&u) {
                    self.answer(false, "the user refused");
                    self.task.finished = Some(now);
                    return;
                }
            } else if phrases::is_stop(&u) {
                say!("■ 已停止");
                return self.stop_task(SAID_STOP);
            } else if phrases::is_finished(&u) && self.acting.is_none() {
                if !self.teaching() {
                    return self.stop_task("用户结束");
                }
                // whether the marks can go now is for the model to say
                if self.cfg.model.quick {
                    self.ask_quick();
                } else {
                    self.ask("speech");
                }
                self.task.finished = Some(now);
            }
        }
        if self.held.is_some_and(|(t, _)| now > t + TAIL_WAIT) && let Some((_, why)) = self.held {
            self.ask(why);
        }
        if let Some(why) = self.put_off.filter(|_| self.picture().is_some()) {
            self.ask(why);
        }
        self.look_again(now);
        if self.acting.as_ref().is_some_and(|a| a.idle.is_some_and(|t| t.elapsed() > ROW_WAIT) && self.flights.get(&a.flight).is_none_or(|f| f.alive.elapsed() > ROW_WAIT)) {
            self.row_over();
        }
        // Live should say when the screen is ready; this is only in case it does not
        if let Some((looked, f)) = &self.task.waiting {
            // counted from when the looks one after another were over
            let looks = if self.whole() { WAIT_LOOKS_BLIND } else { WAIT_LOOKS };
            let pause = WAIT_NET * (1 << self.task.screen_waits.saturating_sub(looks + 1).min(4));
            let still = || self.store.moving(Duration::from_millis(1000)).is_none();
            let changed = || self.store.latest().is_some_and(|l| self.store.differs(f, &l, now));
            // even if nothing changes at all it is for the model to say how long that is worth waiting for
            if looked.elapsed() > Duration::from_secs(self.cfg.session.wait_screen_s) || looked.elapsed() > pause && (looked.elapsed() > pause * 4 || still()) && changed() {
                self.screen_ready();
            }
        }
        if self.task.again.is_some_and(|t| now >= t) && self.paused.is_none() && self.flights.is_empty() && self.acting.is_none() {
            self.ask("retry");
        }
        if self.reopen.is_some_and(|t| now >= t) {
            self.reopen = None;
            self.open_session();
        }
        let waiting = self.task.waiting.is_some();
        let calm = self.acting.is_none() && self.flights.is_empty() && self.look.is_none() && self.held.is_none() && self.put_off.is_none() && !self.listening();
        let free = calm && self.confirm.is_none();
        // a good moment to let the old pictures go
        let long = (self.cfg.provider.keep_tokens as f64 * REST_SHARE) as u64;
        if free && quiet > REST_FOR && self.task.touched.elapsed() > REST_FOR && self.head.as_ref().is_some_and(|h| h.tokens > long) {
            self.begin_anew("at rest");
        }
        if self.confirm.is_some() {
            // the question stays until it is answered; only talk that has nothing to do with it goes
            if quiet > CHATTER_CLEAR && self.task.heard.len() > self.task.meant {
                self.forget_talk();
            }
        } else if self.task.finished.is_some_and(|t| t.elapsed() > DONE_CLEAR) && quiet > DONE_CLEAR && free {
            self.end_task("完成");
        } else if !self.task.engaged && !self.task.heard.is_empty() && quiet > CHATTER_CLEAR && free {
            // talk that was not meant for us is forgotten and never sent to the vision model
            self.stop_task("非指令");
        } else if self.task.engaged && free && !waiting && self.task.again.is_none() && self.reopen.is_none() && self.task.touched.elapsed() > Duration::from_secs(self.cfg.session.task_clear_s) {
            self.end_task("长时间无活动");
        }

        if free && self.session.is_some() && (self.task.heard.is_empty() || self.task.finished.is_some())
            && let Some(words) = self.opts.say.pop_front()
        {
            self.on_typed(crate::console_input::Typed::Line(words));
            if self.opts.say.is_empty() {
                self.wav_ended = Some(now);
            }
        }
        if self.untidy() && free && quiet > CHATTER_CLEAR && self.tidy.1.elapsed() > TIDY_AFTER[self.tidy.0 - 1] {
            self.tidy = (self.tidy.0 - 1, now);
            if self.task.heard.len() > self.task.meant {
                self.forget_talk();
            }
            self.ask(TIDY);
        }
        let looks = self.task.silence_looks;
        if !self.whole() && looks < SILENCE_LOOKS && quiet >= Duration::from_millis(self.cfg.live.pause_ms) + SECOND_LOOK * looks as u32 {
            self.task.silence_looks += 1;
            let len = self.task.heard.len();
            let thinking = self.flights.values().any(|f| f.think && !f.used && f.known.heard == len);
            let idle = self.acting.is_none() && self.confirm.is_none() && self.task.finished.is_none() && !thinking;
            if idle && self.task.addressed >= self.cfg.live.gate && self.task.trouble <= 4 {
                self.task.engaged = true;
                self.ask("silence");
            }
        }
        self.ask_meanwhile();
        // the window in front changed while the model is still thinking about the old picture: ask again with a new one
        let front = self.foreground();
        if self.acting.is_none() && self.flights.values().any(|f| !f.quick && !f.got && f.basis.foreground != front) {
            self.log.ev("picture_outdated", json!({}));
            let looks = self.flights.values().find(|f| f.looks()).map(|f| f.why);
            self.drop_flights(|_| true);
            if let Some(why) = looks {
                self.look = Some((now, why));
                return;
            }
            let (store, tx, task) = (self.store.clone(), self.tx.clone(), self.task.id);
            let q = Duration::from_millis(self.cfg.screen.quiet_ms);
            std::thread::spawn(move || {
                store.settle(Instant::now() - q, Settle { first: q, quiet: q, max: q * 6 }, || false);
                let _ = tx.send(Ev::ScreenWaited(task));
            });
        }
        // a request without any output for too long gets a twin; whichever answers first counts
        let hedge = Duration::from_millis(self.cfg.model.hedge_ms);
        // one that can be heard thinking is not late
        let (ponders, heard) = (self.cfg.provider.ponders(), self.vision.lenient());
        let late = self.flights.values_mut().filter(|f| !f.quick && !f.think && !ponders && !f.looks() && !f.got && !f.hedged && if heard { f.heard_of } else { f.t0 }.elapsed() > hedge).map(|f| f.hedged = true).count();
        if late > 0 && self.acting.is_none() {
            self.ask("hedge");
        }

        if self.session.as_ref().is_some_and(|s| s.up) {
            // a line that was lost or is too old is made anew before it is needed
            if let Some(l) = self.line().filter(|l| l.number().is_none()) {
                l.open();
            }
            if let Some(why) = self.vision.auth.plan().and_then(|p| p.stopped()) {
                // never on to an API key by itself: that would cost money the user has not agreed to
                self.close_session(&why);
            } else if self.ledger.exhausted() {
                self.close_session("达到费用上限");
            } else if calm && !waiting && self.cfg.session.away_s > 0 && self.away() > Duration::from_secs(self.cfg.session.away_s) {
                // silence alone says nothing: the user may be reading or working
                self.close_session("长时间无活动");
            }
        }
        self.show_bar();
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
