//! Everything the models are told, and the files it comes from. All of it can be edited: the files are read at startup, missing ones are
//! written again, and an unreadable one is reported with its line.
use crate::config::Api;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SETTINGS: &str = "settings.toml";
const PROMPTS: &str = "prompts";
const ORIGINALS: &str = "defaults";

/// The folder with what the model that listens is told. Every provider has one of its own name.
pub const LIVE: &str = "live";

type Text = (&'static str, &'static str);

macro_rules! originals {
    ($folder:literal: $($name:literal),*) => { [$(($name, include_str!(concat!("../defaults/prompts/", $folder, "/", $name)))),*] };
}

const FOR_OPENAI: [Text; 4] = originals!["openai": "system.md", "quick.md", "tools.toml", "notes.toml"];
const FOR_DEEPSEEK: [Text; 4] = originals!["deepseek": "system.md", "quick.md", "tools.toml", "notes.toml"];
const FOR_LIVE: [Text; 3] = originals!["live": "watch.md", "listen.md", "questions.toml"];
const SETTINGS_TEXT: &str = include_str!("../defaults/settings.toml");

/// Parts of the prompts that are sent only in certain cases, by the names they have in the files.
const SMALL: &str = "small_image";
const ASK_FIRST: &str = "ask_first";
const NOT_ADMIN: &str = "not_admin";
const MARKS_NOW: &str = "has_marks";
const MARKS_PAST: &str = "had_marks";
const STREAMED: &str = "streaming";
const WHOLE: &str = "push_to_talk";

/// What a provider of this make is delivered with.
fn texts_for(api: Api) -> &'static [Text] {
    if api == Api::OpenAi { &FOR_OPENAI } else { &FOR_DEEPSEEK }
}

/// One of ours, as it was delivered.
fn original(all: &[Text], name: &str) -> &'static str {
    all.iter().find(|t| t.0 == name).expect("one of ours").1
}

/// What this run is like. Some things are told and offered only in certain cases.
#[derive(Clone, Copy, Debug, Default)]
pub struct Case {
    /// More than one display: the model may switch between them.
    pub screens: bool,
    /// The screenshots are small as a rule.
    pub small: bool,
    /// The model can have a part of the screen enlarged.
    pub parts: bool,
    /// The user wants to be asked before what cannot be undone.
    pub ask_first: bool,
    /// This program runs as administrator.
    pub elevated: bool,
    /// Words come only when the user is through with a sentence, for nothing listens all the time.
    pub whole: bool,
}

/// Texts by name, from one TOML file.
#[derive(Clone, Debug, PartialEq)]
struct Named(BTreeMap<String, String>);

#[derive(Clone, Debug, PartialEq)]
pub struct Prompts {
    main: String,
    quick: String,
    watch: String,
    listen: String,
    tools: Named,
    notes: Named,
    questions: Named,
}

/// Without the lines that are only for the reader, and without the gaps they leave.
fn plain(text: &str) -> String {
    let mut out = String::new();
    for l in text.trim_start_matches('\u{feff}').lines().map(str::trim_end).filter(|l| !l.trim_start().starts_with("//")) {
        if !l.is_empty() || !(out.is_empty() || out.ends_with("\n\n")) {
            out += l;
            out.push('\n');
        }
    }
    out.trim_end().into()
}

/// "{{name}}" or "{{/name}}" on a line of its own: the name, and whether it is the end.
fn marker(line: &str) -> Option<(&str, bool)> {
    let name = line.trim().strip_prefix("{{")?.strip_suffix("}}")?.trim();
    Some(name.strip_prefix('/').map_or((name, false), |n| (n.trim(), true)))
}

/// Each part has to be one the program knows, and has to end.
fn check_parts(file: &str, text: &str, known: &[&str]) -> Result<()> {
    let mut open: Option<(&str, usize)> = None;
    for (n, l) in text.lines().enumerate().map(|(i, l)| (i + 1, l)).filter(|(_, l)| !l.trim_start().starts_with("//")) {
        match (marker(l), open) {
            (None, _) => {}
            (Some((name, _)), _) if !known.contains(&name) => bail!("{file}:{n}：未知标记 {{{{{name}}}}}，可用：{}", known.join("、")),
            (Some((name, false)), None) => open = Some((name, n)),
            (Some((name, false)), Some((o, at))) => bail!("{file}:{n}：{{{{{name}}}}} 之前缺少 {{{{/{o}}}}}（第 {at} 行开始）"),
            (Some((name, true)), Some((o, _))) if o == name => open = None,
            (Some((name, true)), _) => bail!("{file}:{n}：{{{{/{name}}}}} 没有对应的 {{{{{name}}}}}"),
        }
    }
    match open {
        Some((name, at)) => bail!("{file}:{at}：{{{{{name}}}}} 缺少 {{{{/{name}}}}}"),
        None => Ok(()),
    }
}

/// The text with those of its parts that apply.
fn pick(text: &str, applies: &[(&str, bool)]) -> String {
    let (mut out, mut hidden) = (String::new(), false);
    for l in text.lines() {
        match marker(l) {
            Some((_, true)) => hidden = false,
            Some((name, false)) => hidden = !applies.iter().any(|(n, on)| *n == name && *on),
            None if !hidden && !(l.is_empty() && out.ends_with("\n\n")) => {
                out += l;
                out.push('\n');
            }
            None => {}
        }
    }
    out.trim_end().into()
}

impl Named {
    /// `original`: names every line there can be, and counts for those that are missing.
    fn read(file: &str, text: &str, original: &str) -> Result<Self> {
        let all: BTreeMap<String, String> = toml::from_str(text).with_context(|| file.to_string())?;
        let mut out: BTreeMap<String, String> = toml::from_str(original).expect("the original is right");
        for (k, v) in all {
            let Some(old) = out.get_mut(&k) else { bail!("{file}：未知键 {k}，可用：{}", out.keys().cloned().collect::<Vec<_>>().join("、")) };
            *old = v;
        }
        Ok(Self(out))
    }

    fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", |s| s.as_str())
    }
}

impl Default for Prompts {
    fn default() -> Self {
        Self::of(Api::OpenAi)
    }
}

impl Prompts {
    /// As delivered for providers of this make.
    pub fn of(api: Api) -> Self {
        Self::read(api.name(), api, |_, _| Ok(None)).expect("the originals are right")
    }

    /// `text`: what the user has in a file of a folder, if there is one.
    fn read(provider: &str, api: Api, text: impl Fn(&str, &str) -> Result<Option<String>>) -> Result<Self> {
        let get = |folder: &str, all: &[Text], name: &str| anyhow::Ok(text(folder, name)?.unwrap_or_else(|| original(all, name).into()));
        let prompt = |folder: &str, all: &[Text], name: &str, parts: &[&str]| -> Result<String> {
            let (t, file) = (get(folder, all, name)?, format!("{folder}/{name}"));
            check_parts(&file, &t, parts)?;
            let t = plain(&t);
            if t.is_empty() { bail!("{file} 没有内容（// 开头的行是注释）") }
            Ok(t)
        };
        let named = |folder: &str, all: &[Text], name: &str| Named::read(&format!("{folder}/{name}"), &get(folder, all, name)?, original(all, name));
        let own = texts_for(api);
        Ok(Self {
            main: prompt(provider, own, "system.md", &[SMALL, ASK_FIRST, NOT_ADMIN, STREAMED, WHOLE])?,
            quick: prompt(provider, own, "quick.md", &[MARKS_NOW, MARKS_PAST, STREAMED, WHOLE])?,
            watch: prompt(LIVE, &FOR_LIVE, "watch.md", &[])?,
            listen: prompt(LIVE, &FOR_LIVE, "listen.md", &[])?,
            tools: named(provider, own, "tools.toml")?,
            notes: named(provider, own, "notes.toml")?,
            questions: named(LIVE, &FOR_LIVE, "questions.toml")?,
        })
    }

    pub fn main(&self, c: Case) -> String {
        pick(&self.main, &[(SMALL, c.small), (ASK_FIRST, c.ask_first), (NOT_ADMIN, !c.elevated), (STREAMED, !c.whole), (WHOLE, c.whole)])
    }

    /// `marks`: something of ours is on the screen. `past`: something was.
    pub fn quick(&self, marks: bool, past: bool, whole: bool) -> String {
        pick(&self.quick, &[(MARKS_NOW, marks), (MARKS_PAST, past), (STREAMED, !whole), (WHOLE, whole)])
    }

    /// For Live. `sees`: it gets the screen as well.
    pub fn live(&self, sees: bool) -> &str {
        if sees { &self.watch } else { &self.listen }
    }

    /// What Live is asked about what it has just heard.
    pub fn question(&self, name: &str) -> &str {
        self.questions.get(name)
    }

    /// What the model reads about one of its functions, or about a field of one.
    pub fn tool(&self, name: &str) -> &str {
        self.tools.get(name)
    }

    /// Words for a certain situation. `values`: what to put in for the names in braces.
    pub fn note(&self, name: &str, values: &[(&str, u64)]) -> String {
        values.iter().fold(self.notes.get(name).to_string(), |s, (k, v)| s.replace(&format!("{{{k}}}"), &v.to_string()))
    }
}

/// The folder with the user's files.
pub struct Home(pub PathBuf);

impl Home {
    /// The one the program lies in.
    pub fn of_the_program() -> Result<Self> {
        let exe = std::env::current_exe().context("无法确定程序所在目录")?;
        Ok(Self(exe.parent().context("无法确定程序所在目录")?.into()))
    }

    pub fn settings(&self) -> PathBuf {
        self.0.join(SETTINGS)
    }

    /// Write files that are missing, and the unedited defaults beside them. Returns what was written.
    pub fn prepare(&self) -> Result<Vec<String>> {
        let mut back = self.put(SETTINGS, SETTINGS_TEXT)?;
        for (folder, all) in [(Api::OpenAi.name(), &FOR_OPENAI[..]), (Api::DeepSeek.name(), &FOR_DEEPSEEK), (LIVE, &FOR_LIVE)] {
            back.extend(self.put_all(folder, all)?);
        }
        Ok(back)
    }

    /// A provider the user has named gets a folder of its own.
    pub fn prepare_for(&self, provider: &str, api: Api) -> Result<Vec<String>> {
        self.put_all(provider, texts_for(api))
    }

    fn put_all(&self, folder: &str, all: &[Text]) -> Result<Vec<String>> {
        let each: Result<Vec<_>> = all.iter().map(|(name, text)| self.put(&format!("{PROMPTS}/{folder}/{name}"), text)).collect();
        Ok(each?.concat())
    }

    fn put(&self, name: &str, text: &str) -> Result<Vec<String>> {
        let write = |path: PathBuf| -> Result<()> {
            std::fs::create_dir_all(path.parent().expect("a file in a folder"))?;
            // so that every editor finds out how the letters are written
            std::fs::write(&path, format!("\u{feff}{}", text.replace("\r\n", "\n").replace('\n', "\r\n"))).with_context(|| format!("无法写入 {}", path.display()))
        };
        write(self.0.join(ORIGINALS).join(name))?;
        let own = self.0.join(name);
        if own.exists() {
            return Ok(vec![]);
        }
        write(own)?;
        Ok(vec![name.into()])
    }

    /// Move the edited files to a backup folder and write the defaults again. Returns that folder.
    pub fn restore(&self) -> Result<PathBuf> {
        let aside = self.0.join(format!("backup-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
        std::fs::create_dir_all(&aside)?;
        for name in [SETTINGS, PROMPTS] {
            let own = self.0.join(name);
            if own.exists() {
                std::fs::rename(&own, aside.join(name)).with_context(|| format!("无法移动 {}", own.display()))?;
            }
        }
        self.prepare()?;
        Ok(aside)
    }

    /// What this provider is told. Files that are missing are taken as they were delivered.
    pub fn prompts(&self, provider: &str, api: Api) -> Result<Prompts> {
        let dir = self.0.join(PROMPTS);
        let r = Prompts::read(provider, api, |folder, name| {
            let path = dir.join(folder).join(name);
            path.exists().then(|| read_text(&path)).transpose()
        });
        r.with_context(|| dir.display().to_string())
    }
}

/// A text file as an editor on Windows may have saved it.
pub fn read_text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("无法读取 {}", path.display()))?;
    let text = String::from_utf8(bytes).ok().with_context(|| format!("{} 不是 UTF-8 编码", path.display()))?;
    Ok(text.trim_start_matches('\u{feff}').replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Case = Case { screens: true, small: true, parts: false, ask_first: true, elevated: false, whole: false };

    fn folder(name: &str) -> Home {
        let dir = std::env::temp_dir().join(format!("sayhand-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Home(dir)
    }

    #[test]
    fn parts_are_sent_only_when_they_apply() {
        let p = Prompts::default();
        let none = p.main(Case { elevated: true, ..Case::default() });
        let all = p.main(ALL);
        assert!(!none.contains("ask_confirm") && !none.contains("look_closer") && !none.contains("管理员"));
        assert!(all.contains("ask_confirm") && all.contains("look_closer") && all.contains("管理员"));
        for t in [&none, &all, &p.quick(true, false, false), &p.quick(true, false, true), &p.live(true).to_string(), &p.live(false).to_string()] {
            assert!(!t.contains("{{") && !t.contains("//") && !t.contains("\n\n\n"), "{t}");
        }
        assert!(!p.quick(false, false, false).contains("erase") && p.quick(true, false, false).contains("erase"));
        assert!(!p.quick(true, false, true).contains("show_again") && p.quick(false, true, true).contains("show_again"));
        assert_eq!(p.note("waiting", &[("seconds", 12)]), "你已经等屏幕 12 秒了。");
        assert!(p.question("live_actionable").contains("clearly asked"));
    }

    /// Nobody who sends only whole sentences is told about halves of them, and the other way round.
    #[test]
    fn what_is_said_about_listening_fits_the_mode() {
        for api in [Api::OpenAi, Api::DeepSeek] {
            let p = Prompts::of(api);
            let (streamed, whole) = (p.main(ALL), p.main(Case { whole: true, ..ALL }));
            for t in [&streamed, &p.quick(true, true, false)] {
                assert!(t.contains("实时听写") && t.contains("不用等") && !t.contains("说完了"), "{t}");
            }
            for t in [&whole, &p.quick(true, true, true)] {
                assert!(t.contains("说完了") && !["实时听写", "没说完", "0.6 秒", "另一位助手"].iter().any(|w| t.contains(w)), "{t}");
            }
        }
    }

    /// DeepSeek writes names that do not exist now and then, so it gets to see how each step is written. What it copies has to be right.
    #[test]
    fn every_example_can_be_carried_out() {
        use crate::action::{Action, WaitFor, fields, steps};
        let p = Prompts::of(Api::DeepSeek);
        let t = p.main(Case { parts: true, whole: true, ..ALL });
        let (mut kinds, mut all) = (std::collections::BTreeSet::new(), 0);
        for (i, _) in t.match_indices("{\"do\":") {
            // the first complete object from here on
            let list = format!("[{}", &t[i..]);
            let (one, whole) = steps(&list)[0];
            let f = fields(one).closed;
            let name = f["do"].as_str().unwrap().to_string();
            assert!(whole && Action::from_fields(&name, &f).is_some(), "{one}");
            kinds.insert(name);
            all += 1;
        }
        kinds.extend(["double_click", "right_click", "move"].into_iter().filter(|n| t.contains(n)).map(String::from));
        assert_eq!((kinds.len(), all > 20), (15, true), "{kinds:?}");
        assert!(kinds.iter().all(|k| p.tool("act").contains(k.as_str())));
        assert!(t.contains("look_closer") && Action::from_fields("wait", &fields(r#"{"do":"wait"}"#).closed) == Some(Action::Wait { on: WaitFor::Screen }));
        let other = Prompts::default().main(ALL);
        assert!(!other.contains("红圈") && !other.contains("\"do\""), "the other provider keeps its own words");
    }

    /// Wording that was removed on purpose and must not creep back in.
    #[test]
    fn the_prompt_describes_and_does_not_forbid() {
        for (t, most) in [(Prompts::default().main(ALL), 3200), (Prompts::of(Api::DeepSeek).main(Case { whole: true, ..ALL }), 4400)] {
            for gone in ["绝不", "一律", "千万", "禁止", "dxdiag", "最多两次", "不要打开"] {
                assert!(!t.contains(gone), "{gone}");
            }
            assert!(t.chars().count() < most, "{}", t.chars().count());
        }
    }

    #[test]
    fn files_are_put_there_and_what_the_user_wrote_is_kept() {
        let h = folder("home");
        assert_eq!(h.prepare().unwrap().len(), 12);
        let read = |b: &str| h.prompts(b, Api::named(b).unwrap()).unwrap();
        assert_eq!((read("openai"), read("deepseek")), (Prompts::default(), Prompts::of(Api::DeepSeek)), "as they are delivered, line ends and all");
        let main = h.0.join(PROMPTS).join("deepseek").join("system.md");
        std::fs::write(&main, "// 说明\n你是小助手。\r\n{{small_image}}\n看不清就放大。\n{{/small_image}}\n").unwrap();
        assert!(h.prepare().unwrap().is_empty());
        let p = read("deepseek");
        assert_eq!((p.main(Case::default()), p.main(ALL)), ("你是小助手。".into(), "你是小助手。\n看不清就放大。".into()));
        assert_eq!(read("openai"), Prompts::default(), "each provider has its own");
        assert!(std::fs::read_to_string(h.0.join("defaults").join(PROMPTS).join("deepseek").join("system.md")).unwrap().contains("你坐在用户旁边"), "the original stays beside it");
        // one of them deleted: it comes back
        std::fs::remove_file(&main).unwrap();
        assert_eq!(h.prepare().unwrap(), ["prompts/deepseek/system.md"]);
        // a custom provider
        assert_eq!(h.prepare_for("cheap", Api::OpenAi).unwrap().len(), 4);
        assert!(h.prepare_for("cheap", Api::OpenAi).unwrap().is_empty() && h.prompts("cheap", Api::OpenAi).unwrap() == Prompts::default());
        // and all of them at once, with the old ones put aside
        std::fs::write(&main, "edited").unwrap();
        let aside = h.restore().unwrap();
        assert_eq!(std::fs::read_to_string(aside.join(PROMPTS).join("deepseek").join("system.md")).unwrap(), "edited");
        assert_eq!(read("deepseek"), Prompts::of(Api::DeepSeek));
        std::fs::remove_dir_all(&h.0).unwrap();
    }

    #[test]
    fn mistakes_name_the_file_and_the_line() {
        let h = folder("wrong");
        h.prepare().unwrap();
        let wrong = |name: &str, text: &str| {
            let path = h.0.join(PROMPTS).join(name);
            std::fs::write(&path, text).unwrap();
            let e = format!("{:#}", h.prompts("deepseek", Api::DeepSeek).unwrap_err());
            std::fs::remove_file(&path).unwrap();
            assert!(e.contains(name), "{e}");
            e
        };
        assert!(wrong("deepseek/system.md", "a\n{{large_image}}\nb\n{{/large_image}}").contains(":2"));
        assert!(wrong("deepseek/system.md", "a\n{{small_image}}\nb").contains("{{/small_image}}"));
        assert!(wrong("deepseek/system.md", "a\n{{/small_image}}").contains(":2"));
        assert!(wrong("deepseek/quick.md", "// nothing left\n").contains("//"));
        assert!(wrong("deepseek/tools.toml", "clik = \"a\"").contains("clik"));
        assert!(wrong("deepseek/tools.toml", "click = \"a\"\ndrag = b\n").contains("line 2"));
        assert!(wrong("deepseek/notes.toml", "think = 5").contains("string"));
        assert!(wrong("live/questions.toml", "live_who = \"a\"").contains("live_who"));
        std::fs::write(h.0.join(PROMPTS).join("deepseek").join("notes.toml"), [0xC4, 0xE3]).unwrap();
        assert!(format!("{:#}", h.prompts("deepseek", Api::DeepSeek).unwrap_err()).contains("UTF-8"));
        std::fs::remove_dir_all(&h.0).unwrap();
    }
}
