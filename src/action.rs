//! What the model may ask for, and how to read it while its arguments are still streaming in.
use crate::annotate::{self, Look, Stay};
use crate::prompts::{Case, Prompts};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WaitFor {
    User,
    /// The user does the next step by hand.
    Step,
    Screen,
}

/// What `draw` can draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pen {
    Circle,
    Box,
    Arrow,
    Line,
}

impl Pen {
    fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "circle" => Self::Circle,
            "box" => Self::Box,
            "arrow" => Self::Arrow,
            "line" => Self::Line,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        ["circle", "box", "arrow", "line"][self as usize]
    }
}

/// Points are pixels of the screenshot the model saw.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Click { x: i32, y: i32 },
    DoubleClick { x: i32, y: i32 },
    RightClick { x: i32, y: i32 },
    Move { x: i32, y: i32 },
    /// Press at the first point, carry it to the second one and let go there.
    Drag { x: i32, y: i32, to: (i32, i32) },
    /// Keys, or a mouse button at the place where the pointer is; down until `Release`, also while the model looks and thinks.
    Hold { keys: String },
    Release,
    Scroll { x: i32, y: i32, down: bool, notches: i32 },
    Type { text: String },
    Hotkey { keys: String },
    /// win, name, enter as one step; the executor checks the screen in between.
    OpenApp { name: String },
    /// Between two steps of one answer: the next one comes this long after the one before.
    Pause { ms: u64 },
    Wait { on: WaitFor },
    AskConfirm { what: String },
    /// Look at another display; 1 is the primary one.
    SwitchDisplay { screen: i32 },
    /// See earlier screens again.
    LookBack { pages: Vec<i32> },
    /// See the screen sharply once; or only the part between two corners, as large as it can be shown.
    LookCloser { part: Option<[i32; 4]> },
    /// What the user reads at the top of the screen while this task goes on; None: nothing in particular.
    Task { name: Option<String> },
    /// Written down for later, when old screenshots are gone.
    TakeNote { text: String },
    /// Words for the user, who cannot hear us: an answer, a result, or why something cannot be done.
    /// `near`: where on the screen to write it, otherwise in a free place. `finished`: nothing else is left to do after it.
    Reply { near: Option<(i32, i32)>, look: Look, stay: Stay, text: String, finished: bool },
    /// A mark on the screen, with words inside or on it if `text` is not empty. One with the same id is replaced.
    Draw { id: String, pen: Pen, look: Look, stay: Stay, text: String, points: Vec<(i32, i32)> },
    /// Text with its top left corner at a point. `with`: the mark it explains.
    Label { id: String, x: i32, y: i32, with: Option<String>, look: Look, stay: Stay, text: String },
    /// Rewrite one line of a label or an answer, counted from 1.
    EditText { id: String, line: i32, text: String },
    /// Carry a mark until its top left corner is at a point.
    MoveMark { id: String, x: i32, y: i32 },
    /// One mark, or "all". `only`: the user asked for nothing else.
    Erase { id: String, only: bool },
    Restyle { id: String, look: Look },
    /// Put a text back that is gone, because the user asks what it said.
    ShowAgain { id: String },
    Done,
}

/// Functions that only draw or write over the screen; the programs below notice nothing.
const MARKS: [&str; 8] = ["reply", "draw", "label", "edit_text", "move_mark", "erase", "restyle", "show_again"];

pub fn draws(name: &str) -> bool {
    MARKS.contains(&name)
}

/// Nothing after one of these can count: what to do then depends on the user, on another picture, or there is nothing left to do.
pub fn ends_the_answer(name: &str) -> bool {
    ["wait", "ask_confirm", "switch_display", "look_back", "look_closer", "done"].contains(&name)
}

/// Neither done to the computer nor drawn on the screen: they may stand anywhere in an answer.
pub fn aside(name: &str) -> bool {
    ["task", "take_note"].contains(&name)
}

/// The function that takes a list of steps. Asked for one function call for each step, the model gives one step an answer, however much it is told
/// that it could give more; asked for a list, it writes them all down.
pub const ACT: &str = "act";
const STEPS: [&str; 15] =
    ["click", "double_click", "right_click", "move", "drag", "hold", "release", "scroll", "type_text", "hotkey", "open_app", "pause", "wait", "task", "take_note"];

/// One of the steps `act` takes.
pub fn is_step(name: &str) -> bool {
    STEPS.contains(&name)
}

/// How each step is written, for a model that has written one that cannot be read.
const WRITTEN: [&str; 15] = [
    r#"{"do":"click","x":700,"y":80}"#,
    r#"{"do":"double_click","x":60,"y":120}"#,
    r#"{"do":"right_click","x":700,"y":80}"#,
    r#"{"do":"move","x":700,"y":80}"#,
    r#"{"do":"drag","x":200,"y":300,"to_x":600,"to_y":300}"#,
    r#"{"do":"hold","keys":"ctrl"}"#,
    r#"{"do":"release"}"#,
    r#"{"do":"scroll","x":700,"y":500,"direction":"down","notches":5}"#,
    r#"{"do":"type_text","text":"你好"}"#,
    r#"{"do":"hotkey","keys":"ctrl+l"}"#,
    r#"{"do":"open_app","name":"记事本"}"#,
    r#"{"do":"pause","ms":300}"#,
    r#"{"do":"wait"}"#,
    r#"{"do":"task","name":"比较价格"}"#,
    r#"{"do":"take_note","text":"第一家 30 元"}"#,
];

/// What to tell the model about a step the program could not read: `name` is what it called it. `tools`: the functions it was offered.
pub fn how_to_write(name: &str, tools: &Value) -> String {
    if let Some(i) = STEPS.iter().position(|s| *s == name) {
        return format!("something in it is missing or of the wrong kind; this one is written like {}", WRITTEN[i]);
    }
    let function = tools.as_array().into_iter().flatten().find(|f| f["name"] == name && name != ACT);
    if let Some(p) = function.map(|f| &f["parameters"]["properties"]) {
        let fields: Vec<_> = p.as_object().into_iter().flatten().map(|(k, v)| if v["type"].is_string() { format!("{k} ({})", v["type"].as_str().unwrap_or("")) } else { k.clone() }).collect();
        return format!("something in it is missing or of the wrong kind; {name} needs {}", fields.join(", "));
    }
    let what = if name.is_empty() || name == ACT { "every step has to begin with \"do\" and its kind" } else { "there is no such step" };
    format!("{what}. These are all there are, by example: {}. Pressing keys is always hotkey. A click with a key held down is three steps: hold, click, release", WRITTEN.join(" "))
}

/// Longer waits are for `wait`, which looks at the screen meanwhile.
const LONGEST_PAUSE: u64 = 60_000;

impl Action {
    /// Build the action once every field it needs is complete; `note` may still be on its way.
    pub fn from_fields(name: &str, f: &Map<String, Value>) -> Option<Self> {
        let n = |k: &str| f.get(k)?.as_f64().map(|v| v.round() as i32);
        let s = |k: &str| f.get(k)?.as_str().map(str::to_string);
        let look = |plate: &str| Some(Look::named(&s("color")?, &s(plate)?, &s("size").unwrap_or_default()));
        let stay = || s("stay").map(|n| Stay::from_name(&n));
        // null means none
        let maybe = |k: &str| f.get(k).map(|v| v.as_str().filter(|v| !v.is_empty()).map(str::to_string));
        let points = || {
            let pair = |p: &Value| Some((p.get(0)?.as_f64()?.round() as i32, p.get(1)?.as_f64()?.round() as i32));
            f.get("points")?.as_array()?.iter().map(pair).collect::<Option<Vec<_>>>()
        };
        Some(match name {
            "click" => Self::Click { x: n("x")?, y: n("y")? },
            "double_click" => Self::DoubleClick { x: n("x")?, y: n("y")? },
            "right_click" => Self::RightClick { x: n("x")?, y: n("y")? },
            "move" => Self::Move { x: n("x")?, y: n("y")? },
            "drag" => Self::Drag { x: n("x")?, y: n("y")?, to: (n("to_x")?, n("to_y")?) },
            "hold" => Self::Hold { keys: s("keys")? },
            "release" => Self::Release,
            "scroll" => {
                Self::Scroll { x: n("x")?, y: n("y")?, down: s("direction")? == "down", notches: n("notches")?.clamp(1, 30) }
            }
            "type_text" => Self::Type { text: s("text")? },
            "hotkey" => Self::Hotkey { keys: s("keys")? },
            "open_app" => Self::OpenApp { name: s("name")? },
            "pause" => Self::Pause { ms: (n("ms")?.max(0) as u64).min(LONGEST_PAUSE) },
            // as the last step of a list it is always the next picture that is awaited
            "wait" if f.contains_key("do") => Self::Wait { on: WaitFor::Screen },
            "wait" => Self::Wait { on: match s("for")?.as_str() {
                "screen" => WaitFor::Screen,
                "step" => WaitFor::Step,
                _ => WaitFor::User,
            } },
            "ask_confirm" => Self::AskConfirm { what: s("what")? },
            "switch_display" => Self::SwitchDisplay { screen: n("screen")? },
            "look_back" => Self::LookBack { pages: f.get("pages")?.as_array()?.iter().map(|v| v.as_i64().map(|v| v as i32)).collect::<Option<_>>()? },
            "look_closer" => {
                let corners = ["x", "y", "to_x", "to_y"].map(n);
                let part = corners.iter().all(Option::is_some).then(|| corners.map(|v| v.unwrap_or_default()));
                Self::LookCloser { part: if corners.iter().any(Option::is_some) { Some(part?) } else { None } }
            }
            "task" => Self::Task { name: maybe("name")? },
            "take_note" => Self::TakeNote { text: s("text")? },
            "reply" => {
                Self::Reply { near: n("x").zip(n("y")), look: look("plate")?, stay: stay()?, text: s("text")?, finished: f.get("finished")?.as_bool()? }
            }
            "draw" => Self::Draw {
                id: s("id")?,
                pen: Pen::from_name(&s("shape")?)?,
                look: look("fill")?,
                stay: stay()?,
                text: maybe("text")?.unwrap_or_default(),
                points: points()?,
            },
            "label" => Self::Label { id: s("id")?, x: n("x")?, y: n("y")?, with: maybe("with")?, look: look("plate")?, stay: stay()?, text: s("text")? },
            "edit_text" => Self::EditText { id: s("id")?, line: n("line")?, text: s("text")? },
            "move_mark" => Self::MoveMark { id: s("id")?, x: n("x")?, y: n("y")? },
            "erase" => Self::Erase { id: s("id")?, only: f.get("only").and_then(Value::as_bool).unwrap_or(false) },
            "restyle" => Self::Restyle { id: s("id")?, look: look("plate")? },
            "show_again" => Self::ShowAgain { id: s("id")? },
            "done" => Self::Done,
            _ => return None,
        })
    }

    /// Another name for the same thing that a model without strict functions writes now and then. Everything else is told to it instead of
    /// being guessed.
    pub fn mended(name: &str, f: &Map<String, Value>) -> Option<Self> {
        let keys = ["keys", "key"].iter().find_map(|k| f.get(*k)?.as_str());
        (matches!(name, "press" | "press_key") && !f.contains_key("x")).then(|| keys.map(|k| Self::Hotkey { keys: k.into() }))?
    }

    /// A mark or an answer whose points or text are still on their way: enough is there to start drawing or writing it.
    pub fn growing(name: &str, f: &Fields) -> Option<Self> {
        if !matches!(name, "draw" | "label" | "reply") {
            return None;
        }
        let mut all = f.closed.clone();
        let (k, v) = f.open.clone()?;
        if v.as_str() == Some("") {
            return None;
        }
        all.insert(k, v);
        all.entry("finished").or_insert(json!(false));
        Self::from_fields(name, &all).filter(|a| !matches!(a, Self::Draw { points, .. } if points.len() < 2))
    }

    /// The name of its function.
    pub fn name(&self) -> String {
        self.describe().split('(').next().unwrap_or("").into()
    }

    /// Only draws or writes over the screen.
    pub fn is_mark(&self) -> bool {
        draws(&self.name())
    }

    /// Presses a mouse button at a point.
    pub fn presses(&self) -> bool {
        matches!(self, Self::Click { .. } | Self::DoubleClick { .. } | Self::RightClick { .. } | Self::Drag { .. })
    }

    /// Done with mouse or keyboard, or time that has to go by before the next step or the next picture.
    pub fn by_hand(&self) -> bool {
        self.point().is_some()
            || matches!(self, Self::Type { .. } | Self::Hotkey { .. } | Self::OpenApp { .. } | Self::Pause { .. } | Self::Wait { on: WaitFor::Screen } | Self::Hold { .. } | Self::Release)
    }

    /// Where the pointer has to go first.
    pub fn point(&self) -> Option<(i32, i32)> {
        match *self {
            Self::Click { x, y } | Self::DoubleClick { x, y } | Self::RightClick { x, y } | Self::Move { x, y } | Self::Scroll { x, y, .. } | Self::Drag { x, y, .. } => {
                Some((x, y))
            }
            _ => None,
        }
    }

    /// The same step with its points put somewhere else.
    pub fn with_points(mut self, put: impl Fn((i32, i32)) -> (i32, i32)) -> Self {
        if let Self::Click { x, y } | Self::DoubleClick { x, y } | Self::RightClick { x, y } | Self::Move { x, y } | Self::Scroll { x, y, .. } | Self::Drag { x, y, .. } =
            &mut self
        {
            (*x, *y) = put((*x, *y));
        }
        if let Self::Drag { to, .. } = &mut self {
            *to = put(*to);
        }
        self
    }

    /// How long a mark is meant to stay, for the log.
    pub fn stays(&self) -> Option<&'static str> {
        match self {
            Self::Reply { stay, .. } | Self::Label { stay, .. } | Self::Draw { stay, .. } => Some(stay.name()),
            _ => None,
        }
    }

    /// Text the user said or typed, which must not reach the log file unless asked for.
    pub fn private(&self) -> bool {
        matches!(
            self,
            Self::Type { .. }
                | Self::AskConfirm { .. }
                | Self::Reply { .. }
                | Self::Draw { .. }
                | Self::Label { .. }
                | Self::EditText { .. }
                | Self::Task { .. }
                | Self::TakeNote { .. }
        )
    }

    /// What the user reads.
    pub fn label(&self) -> String {
        match self {
            Self::Click { x, y } => format!("点击 ({x}, {y})"),
            Self::DoubleClick { x, y } => format!("双击 ({x}, {y})"),
            Self::RightClick { x, y } => format!("右键点击 ({x}, {y})"),
            Self::Move { x, y } => format!("移到 ({x}, {y})"),
            Self::Drag { x, y, to } => format!("从 ({x}, {y}) 拖到 ({}, {})", to.0, to.1),
            Self::Hold { keys } => match keys.as_str() {
                "mouse_left" => "按住鼠标左键".into(),
                "mouse_right" => "按住鼠标右键".into(),
                "mouse_middle" => "按住鼠标中键".into(),
                _ => format!("按住 {keys}"),
            },
            Self::Release => "松开".into(),
            Self::Scroll { down, notches, .. } => format!("向{}滚动 {notches} 格", if *down { "下" } else { "上" }),
            Self::Type { text } => format!("输入“{text}”"),
            Self::Hotkey { keys } => format!("按 {keys}"),
            Self::OpenApp { name } => format!("打开程序“{name}”"),
            Self::Pause { ms } => format!("暂停 {} 秒", *ms as f64 / 1000.0),
            Self::Wait { on: WaitFor::Screen } => "等画面停稳".into(),
            Self::Wait { .. } => "等待".into(),
            Self::AskConfirm { what } => format!("请求确认：{what}"),
            Self::SwitchDisplay { screen } => format!("切换到屏幕 {screen}"),
            Self::LookBack { .. } => "查看之前的画面".into(),
            Self::LookCloser { part: None } => "请求清晰截图".into(),
            Self::LookCloser { .. } => "放大局部".into(),
            Self::Task { name } => name.as_ref().map_or("隐藏任务名".into(), |n| format!("任务“{n}”")),
            Self::TakeNote { text } => format!("记下：{text}"),
            Self::Reply { text, .. } => format!("回复：{text}"),
            Self::Draw { pen, text, .. } => {
                let what = ["画圈", "画框", "画箭头", "画线"][*pen as usize];
                if text.is_empty() { what.into() } else { format!("{what}“{}”", text.replace('\n', " / ")) }
            }
            Self::Label { text, .. } => format!("标注“{}”", text.replace('\n', " / ")),
            Self::EditText { line, text, .. } if text.is_empty() => format!("去掉第 {line} 行字"),
            Self::EditText { line, text, .. } => format!("把第 {line} 行改成“{text}”"),
            Self::MoveMark { .. } => "移动标注".into(),
            Self::Erase { id, .. } if id == "all" => "清除全部标注".into(),
            Self::Erase { .. } => "清除标注".into(),
            Self::Restyle { .. } => "修改标注样式".into(),
            Self::ShowAgain { .. } => "重新显示".into(),
            Self::Done => "完成".into(),
        }
    }

    /// One-line form for the task log the model reads.
    pub fn describe(&self) -> String {
        match self {
            Self::Click { x, y } => format!("click({x}, {y})"),
            Self::DoubleClick { x, y } => format!("double_click({x}, {y})"),
            Self::RightClick { x, y } => format!("right_click({x}, {y})"),
            Self::Move { x, y } => format!("move({x}, {y})"),
            Self::Drag { x, y, to } => format!("drag({x}, {y} -> {}, {})", to.0, to.1),
            Self::Hold { keys } => format!("hold({keys})"),
            Self::Release => "release".into(),
            Self::Scroll { x, y, down, notches } => format!("scroll({x}, {y}, {}, {notches})", if *down { "down" } else { "up" }),
            Self::Type { text } => format!("type_text({text:?})"),
            Self::Hotkey { keys } => format!("hotkey({keys})"),
            Self::OpenApp { name } => format!("open_app({name:?})"),
            Self::Pause { ms } => format!("pause({ms})"),
            Self::Wait { on } => format!("wait({on:?})"),
            Self::AskConfirm { what } => format!("ask_confirm({what:?})"),
            Self::SwitchDisplay { screen } => format!("switch_display({screen})"),
            Self::LookBack { pages } => format!("look_back({})", pages.iter().map(i32::to_string).collect::<Vec<_>>().join(", ")),
            Self::LookCloser { part: None } => "look_closer".into(),
            Self::LookCloser { part: Some([x, y, a, b]) } => format!("look_closer({x}, {y} to {a}, {b})"),
            Self::Task { name } => name.as_ref().map_or("task(null)".into(), |n| format!("task({n:?})")),
            Self::TakeNote { text } => format!("take_note({text:?})"),
            Self::Reply { text, finished, .. } => format!("reply({text:?}, finished={finished})"),
            Self::Draw { id, pen, text, points, .. } => {
                let points: Vec<String> = points.iter().map(|(x, y)| format!("({x}, {y})")).collect();
                let text = if text.is_empty() { String::new() } else { format!("{text:?}, ") };
                format!("draw({id:?}, {}, {text}{})", pen.name(), points.join(" "))
            }
            Self::Label { id, x, y, text, .. } => format!("label({id:?}, {x}, {y}, {text:?})"),
            Self::EditText { id, line, text } => format!("edit_text({id:?}, line {line}, {text:?})"),
            Self::MoveMark { id, x, y } => format!("move_mark({id:?}, {x}, {y})"),
            Self::Erase { id, .. } => format!("erase({id:?})"),
            Self::Restyle { id, .. } => format!("restyle({id:?})"),
            Self::ShowAgain { id } => format!("show_again({id:?})"),
            Self::Done => "done".into(),
        }
    }
}

/// What is known of a JSON object that is still being written.
#[derive(Debug, Default)]
pub struct Fields {
    /// Fields whose values are complete.
    pub closed: Map<String, Value>,
    /// The field being written now: the text so far, or the complete items of a list.
    pub open: Option<(String, Value)>,
}

/// End (exclusive) of the string starting at the quote `i`, if it is closed.
fn string_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// End (exclusive) of the value starting at `i`, if it is complete. A number is complete only once something follows it.
fn value_end(b: &[u8], i: usize) -> Option<usize> {
    match *b.get(i)? {
        b'"' => string_end(b, i),
        b'[' | b'{' => {
            let (mut depth, mut j) = (0, i);
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = string_end(b, j)?;
                        continue;
                    }
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' if depth == 1 => return Some(j + 1),
                    b']' | b'}' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => b[i..].iter().position(|c| matches!(c, b',' | b']' | b'}')).map(|p| i + p),
    }
}

/// The readable part of a value that is not complete yet: text up to here, or the list items that are complete.
fn so_far(s: &str) -> Option<Value> {
    match s.as_bytes().first()? {
        b'"' => {
            // an escape may be cut in the middle, and one emoji can take two of them
            let mut end = s.len();
            for _ in 0..3 {
                if let Ok(v) = serde_json::from_str::<String>(&format!("{}\"", &s[..end])) {
                    return Some(Value::String(v));
                }
                end = s[..end].rfind('\\')?;
            }
            None
        }
        b'[' => {
            let (b, mut i, mut items) = (s.as_bytes(), 1, vec![]);
            loop {
                while i < b.len() && (b[i] == b',' || b[i].is_ascii_whitespace()) {
                    i += 1;
                }
                let Some(end) = value_end(b, i) else { return Some(Value::Array(items)) };
                items.push(serde_json::from_str(s[i..end].trim()).ok()?);
                i = end;
            }
        }
        _ => None,
    }
}

/// Read a JSON object that may end anywhere.
pub fn fields(s: &str) -> Fields {
    let (b, mut i, mut out) = (s.as_bytes(), 0, Fields::default());
    loop {
        while i < b.len() && b[i] != b'"' {
            i += 1;
        }
        let Some(k_end) = (i < b.len()).then(|| string_end(b, i)).flatten() else { return out };
        let Ok(key) = serde_json::from_str::<String>(&s[i..k_end]) else { return out };
        i = k_end;
        while i < b.len() && (b[i] == b':' || b[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= b.len() {
            return out;
        }
        let Some(end) = value_end(b, i) else {
            out.open = so_far(&s[i..]).map(|v| (key, v));
            return out;
        };
        let Ok(v) = serde_json::from_str(s[i..end].trim()) else { return out };
        out.closed.insert(key, v);
        i = end;
    }
}

/// What each function is for is written in tools.toml. For marks and answers the points or the text come last, so drawing and writing can
/// start while they arrive.
pub fn tools(p: &Prompts, case: Case) -> Value {
    let int = json!({"type": "integer"});
    let string = json!({"type": "string"});
    let maybe = json!({"type": ["integer", "null"]});
    let color = json!({"type": "string", "enum": annotate::COLORS});
    let plate = json!({"type": "string", "enum": annotate::PLATES});
    let size = json!({"type": "string", "enum": annotate::SIZES});
    let stay = json!({"type": "string", "enum": annotate::STAYS, "description": p.tool("stay")});
    let mark = json!({"type": "string", "description": p.tool("mark_id")});
    let xy = json!({"x": int, "y": int});
    let f = |name: &str, props: Value| {
        let required: Vec<_> = props.as_object().unwrap().keys().cloned().collect();
        json!({"type": "function", "name": name, "description": p.tool(name), "strict": true,
            "parameters": {"type": "object", "properties": props, "required": required, "additionalProperties": false}})
    };
    let steps: Vec<Value> = STEPS.iter().map(|&name| {
        let fields = match name {
            "scroll" => json!({"x": int, "y": int, "direction": {"type": "string", "enum": ["up", "down"]}, "notches": int}),
            "drag" => json!({"x": int, "y": int, "to_x": int, "to_y": int}),
            "type_text" | "take_note" => json!({"text": string}),
            "hotkey" | "hold" => json!({"keys": string}),
            "open_app" => json!({"name": string}),
            "task" => json!({"name": {"type": ["string", "null"]}}),
            "pause" => json!({"ms": int}),
            "release" | "wait" => json!({}),
            _ => xy.clone(),
        };
        // what kind of step it is comes first, so that it can be begun while the next ones are still on their way
        let mut props = Map::from_iter([("do".to_string(), json!({"type": "string", "enum": [name]}))]);
        props.extend(fields.as_object().expect("object").clone());
        let required: Vec<_> = props.keys().cloned().collect();
        // the function `wait` can wait for more than the step can
        let about = p.tool(if name == "wait" { "act_wait" } else { name });
        json!({"type": "object", "description": about, "properties": props, "required": required, "additionalProperties": false})
    }).collect();
    let mut all = vec![f(ACT, json!({"steps": {"type": "array", "items": {"anyOf": steps}}}))];
    if case.parts {
        all.push(f("look_closer", json!({"x": int, "y": int, "to_x": int, "to_y": int})));
    } else if case.small {
        all.push(f("look_closer", json!({})));
    }
    all.extend([
        f("draw", json!({"id": mark, "shape": {"type": "string", "enum": ["line", "arrow", "circle", "box"]},
            "text": {"type": ["string", "null"], "description": p.tool("draw_text")},
            "color": color, "fill": plate, "stay": stay,
            "points": {"type": "array", "items": {"type": "array", "items": int}, "description": p.tool("draw_points")}})),
        f("label", json!({"id": mark, "x": int, "y": int,
            "with": {"type": ["string", "null"], "description": p.tool("label_with")},
            "size": size, "color": color, "plate": plate, "stay": stay,
            "text": {"type": "string", "description": p.tool("label_text")}})),
        f("edit_text", json!({"id": mark, "line": int, "text": string})),
        f("move_mark", json!({"id": mark, "x": int, "y": int})),
        f("restyle", json!({"id": mark, "size": size, "color": color, "plate": plate})),
        f("erase", json!({"id": mark})),
        f("wait", json!({"for": {"type": "string", "enum": ["user", "step", "screen"]}})),
    ]);
    if case.screens {
        all.push(f("switch_display", json!({"screen": int})));
    }
    all.push(f("look_back", json!({"pages": {"type": "array", "items": int}})));
    if case.ask_first {
        all.push(f("ask_confirm", json!({"what": string})));
    }
    all.push(f("reply", json!({"x": maybe, "y": maybe, "size": size, "color": color, "plate": plate, "stay": stay,
        "text": {"type": "string", "description": p.tool("reply_text")}, "finished": {"type": "boolean"}})));
    all.push(f("done", json!({})));
    json!(all)
}

/// The steps of a list that is still arriving: the text of each, and whether it is complete.
pub fn steps(args: &str) -> Vec<(&str, bool)> {
    let (b, mut out) = (args.as_bytes(), vec![]);
    let Some(mut i) = args.find('[') else { return out };
    while let Some(start) = b[i..].iter().position(|&c| c == b'{').map(|p| i + p) {
        match value_end(b, start) {
            Some(end) => {
                out.push((&args[start..end], true));
                i = end;
            }
            None => {
                out.push((&args[start..], false));
                break;
            }
        }
    }
    out
}

/// The functions a request without a screenshot may use. `marks`: something of ours is on the screen and can be wiped.
/// `past`: something was, and can be shown again.
pub fn quick_tools(p: &Prompts, marks: bool, past: bool) -> Value {
    let f = |name: &str, props: Value| {
        let required: Vec<_> = props.as_object().unwrap().keys().cloned().collect();
        json!({"type": "function", "name": name, "description": p.tool(&format!("quick_{name}")), "strict": true,
            "parameters": {"type": "object", "properties": props, "required": required, "additionalProperties": false}})
    };
    let mut all = vec![f("open_app", json!({"name": {"type": "string", "description": p.tool("quick_open_app_name")}}))];
    if marks {
        all.push(f("erase", json!({"id": {"type": "string", "description": p.tool("quick_erase_id")},
            "only": {"type": "boolean", "description": p.tool("quick_erase_only")}})));
    }
    if past {
        all.push(f("show_again", json!({"id": {"type": "string", "description": p.tool("quick_show_again_id")}})));
    }
    all.push(f("wait", json!({"for": {"type": "string", "enum": ["user"]}})));
    json!(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_arguments() {
        let f = |s| Value::Object(fields(s).closed);
        assert_eq!(f(r#"{"x": 12"#), json!({}), "the number may still grow");
        assert_eq!(f(r#"{"x": 12, "y": 3"#), json!({"x": 12}));
        assert_eq!(f(r#"{"x":12,"y":340,"no"#), json!({"x": 12, "y": 340}));
        assert_eq!(f(r#"{"text":"a\"b"#), json!({}));
        assert_eq!(f(r#"{"text":"a\"b\\","note":"开始"#), json!({"text": "a\"b\\"}));
        assert_eq!(f(r#"{"text":"记事本","note":"开始菜单"}"#), json!({"text": "记事本", "note": "开始菜单"}));
        assert_eq!(f(""), json!({}));
        assert_eq!(f(r#"{"text":"a\"#), json!({}), "cut inside an escape");
    }

    #[test]
    fn step_starts_before_its_last_bracket() {
        let f = fields(r#"{"x":12,"y":340}"#).closed;
        assert_eq!(Action::from_fields("click", &f), Some(Action::Click { x: 12, y: 340 }));
        assert_eq!(Action::from_fields("click", &fields(r#"{"x":12,"y":34"#).closed), None, "the number may still grow");
        assert_eq!(Action::from_fields("scroll", &f), None);
        assert_eq!(Action::from_fields("format_disk", &f), None);
    }

    #[test]
    fn dragging_and_holding() {
        let f = |name: &str, s: &str| Action::from_fields(name, &fields(s).closed);
        let d = f("drag", r#"{"x":1,"y":2,"to_x":30,"to_y":40}"#).unwrap();
        assert_eq!((d.point(), d.presses(), d.by_hand(), d.describe()), (Some((1, 2)), true, true, "drag(1, 2 -> 30, 40)".into()));
        assert_eq!(d.with_points(|(x, y)| (x * 2, y * 2)), Action::Drag { x: 2, y: 4, to: (60, 80) });
        assert_eq!(f("drag", r#"{"x":1,"y":2,"to_x":30"#), None, "not before it is known where to");
        let h = f("hold", r#"{"keys":"shift"}"#).unwrap();
        assert!(h.by_hand() && h.point().is_none() && h.label() == "按住 shift" && f("release", "{}") == Some(Action::Release));
        assert_eq!(f("hold", r#"{"keys":"mouse_left"}"#).unwrap().label(), "按住鼠标左键");
        assert_eq!(f("wait", r#"{"for":"step"}"#), Some(Action::Wait { on: WaitFor::Step }));
    }

    #[test]
    fn names_and_notes() {
        let f = |name: &str, s: &str| Action::from_fields(name, &fields(s).closed).unwrap();
        let a = f("task", r#"{"name":"查申请方法"}"#);
        assert!(a.private() && !a.by_hand() && !a.is_mark() && aside(&a.name()) && a.describe() == "task(\"查申请方法\")");
        assert_eq!(f("task", r#"{"name":null}"#), Action::Task { name: None });
        assert!(aside(&f("take_note", r#"{"text":"官网没有写"}"#).name()) && !aside("click"));
        assert!(ends_the_answer(&f("look_closer", "{}").name()), "what comes next depends on that picture");
    }

    #[test]
    fn a_list_of_steps_is_read_as_it_arrives() {
        let all = r#"{"steps":[{"do":"click","x":1,"y":2},{"do":"type_text","text":"a}]{\"[b"}, {"do":"pause","ms":30}]}"#;
        let whole = [r#"{"do":"click","x":1,"y":2}"#, r#"{"do":"type_text","text":"a}]{\"[b"}"#, r#"{"do":"pause","ms":30}"#];
        assert_eq!(steps(all), whole.map(|s| (s, true)));
        for n in 0..all.len() {
            let part = steps(&all[..n]);
            assert!(part.iter().enumerate().all(|(i, (s, done))| if *done { *s == whole[i] } else { whole[i].starts_with(s) && i + 1 == part.len() }), "{part:?}");
        }
        assert!(steps("").is_empty() && steps(r#"{"steps":[]}"#).is_empty());
    }

    #[test]
    fn a_reply_needs_its_whole_text() {
        let head = r#"{"x":null,"y":null,"size":"auto","color":"auto","plate":"auto","stay":"long","text":"最便宜的是 SD"#;
        assert_eq!(Action::from_fields("reply", &fields(head).closed), None);
        let r = Action::from_fields("reply", &fields(&format!("{head}XL\",\"finished\":true}}")).closed).unwrap();
        assert_eq!(r, Action::Reply { near: None, look: Look::default(), stay: Stay::Long, text: "最便宜的是 SDXL".into(), finished: true });
        assert!(r.private(), "the answer may contain what is on the user's screen");
        assert_eq!(r.label(), "回复：最便宜的是 SDXL");
    }

    #[test]
    fn lists_are_read_item_by_item() {
        let open = |s| fields(s).open.map(|(k, v)| (k, v.to_string()));
        assert_eq!(open(r#"{"id":"c1","points":[[10,2"#), Some(("points".into(), "[]".into())));
        assert_eq!(open(r#"{"id":"c1","points":[[10, 20], [30"#), Some(("points".into(), "[[10,20]]".into())));
        assert_eq!(open(r#"{"points":[[10,20],[30,40]"#), Some(("points".into(), "[[10,20],[30,40]]".into())));
        let whole = fields(r#"{"points":[[10,20],[30,40]],"note":"x"}"#);
        assert_eq!(whole.closed["points"], json!([[10, 20], [30, 40]]));
        assert_eq!(whole.closed["note"], "x", "what follows a list is read too");
        assert!(whole.open.is_none());
        assert_eq!(fields(r#"{"a":[],"b":{"c":"]}"},"d":1}"#).closed.len(), 3, "brackets inside strings do not count");
    }

    #[test]
    fn text_is_read_while_it_arrives() {
        let open = |s| fields(s).open.map(|(_, v)| v.as_str().unwrap().to_string());
        assert_eq!(open(r#"{"text":"最便"#).as_deref(), Some("最便"));
        assert_eq!(open(r#"{"text":"a\nb\"#).as_deref(), Some("a\nb"), "cut inside an escape");
        assert_eq!(open(r#"{"text":"a\\\"#).as_deref(), Some("a\\"));
        assert_eq!(open(r#"{"text":"好\ud83d\ude0"#).as_deref(), Some("好"), "half an emoji");
        assert_eq!(open(r#"{"text":"好\ud83d\ude00"#).as_deref(), Some("好😀"));
        assert_eq!(open(r#"{"x":12"#), None, "a number may still grow");
    }

    #[test]
    fn marks_start_before_their_arguments_are_complete() {
        let grow = |n: &str, s: &str| Action::growing(n, &fields(s));
        let head = r#"{"id":"u1","shape":"line","text":null,"color":"red","fill":"auto","stay":"keep","points":[[1,2],[3,4]"#;
        assert_eq!(grow("draw", &head[..head.len() - 1]), None, "one point is nothing to draw");
        let look = Look { color: annotate::color("red"), ..Look::default() };
        let draw = |points: Vec<(i32, i32)>| Action::Draw { id: "u1".into(), pen: Pen::Line, look, stay: Stay::Keep, text: String::new(), points };
        assert_eq!(grow("draw", head), Some(draw(vec![(1, 2), (3, 4)])));
        assert_eq!(Action::from_fields("draw", &fields(&format!("{head},[5,6]]}}")).closed), Some(draw(vec![(1, 2), (3, 4), (5, 6)])));
        let style = r#""size":"large","color":"auto","plate":"none","stay":"short","text":"#;
        let l = grow("label", &format!(r#"{{"id":"t1","x":5,"y":6,"with":"c1",{style}"点这"#));
        assert!(matches!(l, Some(Action::Label { x: 5, text, with, look, .. }) if text == "点这" && with.as_deref() == Some("c1") && look.plate == Some(None)));
        assert_eq!(grow("label", &format!(r#"{{"id":"t1","x":5,"y":6,"with":null,{style}""#)), None, "no letter yet");
        let r = grow("reply", &format!(r#"{{"x":null,"y":null,{style}"最"#));
        assert!(matches!(r, Some(Action::Reply { near: None, text, finished: false, .. }) if text == "最"));
        assert!(matches!(grow("reply", &format!(r#"{{"x":7,"y":8,{style}"最"#)), Some(Action::Reply { near: Some((7, 8)), .. })));
        assert_eq!(grow("type_text", r#"{"text":"abc"#), None, "typing needs the whole text");
        assert_eq!(grow("click", r#"{"x":1,"y":2,"note":"a"#), None);
        assert_eq!(Action::from_fields("draw", &fields(r#"{"id":"a","shape":"spiral","text":null,"color":"auto","fill":"auto","stay":"keep","points":[]}"#).closed), None);
    }

    #[test]
    fn marks_describe_themselves() {
        let f = |name: &str, s: &str| Action::from_fields(name, &fields(s).closed).unwrap();
        let draw = |text: &str| format!(r#"{{"id":"c1","shape":"box","text":{text},"color":"red","fill":"auto","stay":"keep","points":[[1,2],[3,4]]}}"#);
        let a = f("draw", &draw("null"));
        assert_eq!((a.describe().as_str(), a.label().as_str()), ("draw(\"c1\", box, (1, 2) (3, 4))", "画框"));
        assert!(a.is_mark() && a.point().is_none(), "the pointer does not go there");
        let a = f("draw", &draw("\"模型\""));
        assert_eq!((a.describe().as_str(), a.label().as_str()), ("draw(\"c1\", box, \"模型\", (1, 2) (3, 4))", "画框“模型”"));
        let e = f("edit_text", r#"{"id":"r1","line":2,"text":"改好了"}"#);
        assert_eq!(e.describe(), "edit_text(\"r1\", line 2, \"改好了\")");
        assert!(e.is_mark() && e.private() && a.private(), "text on the screen stays out of the log file");
        assert_eq!(f("erase", r#"{"id":"all"}"#), Action::Erase { id: "all".into(), only: false });
        assert_eq!(f("erase", r#"{"id":"all","only":true}"#).label(), "清除全部标注");
        assert!(f("restyle", r#"{"id":"all","size":"large","color":"red","plate":"auto"}"#).is_mark());
        let m = f("move_mark", r#"{"id":"r1","x":5,"y":6}"#);
        assert!(m.is_mark() && m.point().is_none() && m.describe() == "move_mark(\"r1\", 5, 6)", "not a step of the mouse");
        assert!(!Action::Done.is_mark() && !Action::Move { x: 1, y: 1 }.presses());
    }

    #[test]
    fn tool_schemas_are_strict() {
        let p = &Prompts::default();
        let case = |on: bool| Case { screens: on, small: on, parts: false, ask_first: on, elevated: false, whole: false };
        let names = |on| tools(p, case(on)).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert!(!names(false).contains(&"switch_display".into()), "nothing to switch with one display");
        assert!(!names(false).contains(&"ask_confirm".into()), "switched off by the user");
        assert_eq!(names(true).len(), names(false).len() + 3);
        assert_eq!(names(true).last().unwrap(), "done");
        for n in ["reply", "draw", "label", "edit_text", "move_mark", "erase", "restyle"] {
            assert!(names(false).contains(&n.into()), "{n}");
        }
        let quick = |m, r| quick_tools(p, m, r).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(quick(false, false), ["open_app", "wait"], "nothing to wipe and nothing to repeat");
        assert_eq!(quick(true, true), ["open_app", "erase", "show_again", "wait"]);
        fn described(v: &Value) {
            match v {
                Value::Object(o) => {
                    assert!(o.get("description").is_none_or(|d| !d.as_str().is_some_and(str::is_empty)), "{v}");
                    o.values().for_each(described);
                }
                Value::Array(a) => a.iter().for_each(described),
                _ => {}
            }
        }
        for t in tools(p, case(true)).as_array().unwrap().iter().chain(quick_tools(p, true, true).as_array().unwrap()) {
            let p = &t["parameters"];
            assert_eq!(p["required"].as_array().unwrap().len(), p["properties"].as_object().unwrap().len(), "{}", t["name"]);
            assert_eq!(t["strict"], true);
            described(t);
        }
        let all = tools(p, case(true));
        assert_eq!(all[0]["name"], ACT);
        let kinds = all[0]["parameters"]["properties"]["steps"]["items"]["anyOf"].as_array().unwrap();
        assert_eq!(kinds.iter().map(|k| k["properties"]["do"]["enum"][0].as_str().unwrap()).collect::<Vec<_>>(), STEPS);
        assert_eq!(kinds[0]["required"], json!(["do", "x", "y"]), "nothing that the executor would not need");
        let both: Vec<_> = names(true).into_iter().filter(|n| STEPS.contains(&n.as_str())).collect();
        assert_eq!(both, ["wait"], "one way to say it, but waiting comes after some steps or by itself, and then also for the user");
        // the part that takes longest comes last
        for (name, last) in [("draw", "points"), ("label", "text"), ("edit_text", "text")] {
            let all = tools(p, case(false));
            let t = all.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(t["parameters"]["required"].as_array().unwrap().last().unwrap(), last);
        }
    }
}
