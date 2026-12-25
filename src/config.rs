use crate::key::Key;
use crate::prompts::{LIVE, read_text};
use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

macro_rules! section {
    ($name:ident { $($f:ident : $t:ty = $d:expr),* $(,)? }) => {
        #[derive(Clone, Debug, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name { $(pub $f: $t),* }
        impl Default for $name { fn default() -> Self { Self { $($f: $d),* } } }
    };
}

/// A section whose lines may all be missing: what is not there is taken from somewhere else.
macro_rules! lines {
    ($name:ident { $($f:ident : $t:ty),* $(,)? }) => {
        #[derive(Clone, Debug, Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name { $(pub $f: Option<$t>),* }
    };
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Deliberate,
    Balanced,
    Fast,
}

section!(Hotkeys { toggle: String = "ctrl+alt+shift+f9".into(), confirm: String = "ctrl+alt+shift+enter".into(), talk: String = "f8".into() });
section!(Audio { microphone: String = String::new() });
section!(Mouse { size: u32 = 20, rest_s: f64 = 4.0, speed: Speed = Speed::Balanced, still_ms: u64 = 50, patience_ms: u64 = 2000 });
section!(Model { provider: String = OPENAI.into(), session: bool = true, quick: bool = true, max_parallel: usize = 3, hedge_ms: u64 = 2500 });

// USD per 1M tokens of a model the program does not know; all 0: its own table counts.
section!(Price { input: f64 = 0.0, cached: f64 = 0.0, written: f64 = 0.0, output: f64 = 0.0 });

/// The built-in providers. A custom one names the one whose protocol it speaks.
pub const OPENAI: &str = "openai";
pub const DEEPSEEK: &str = "deepseek";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Api {
    /// Remembers the conversation as long as the connection lives.
    OpenAi,
    /// Remembers nothing: every question brings the whole conversation along.
    DeepSeek,
}

impl Api {
    pub fn named(name: &str) -> Option<Self> {
        [(OPENAI, Self::OpenAi), (DEEPSEEK, Self::DeepSeek)].into_iter().find(|(n, _)| n.eq_ignore_ascii_case(name.trim())).map(|(_, a)| a)
    }

    pub fn name(self) -> &'static str {
        if self == Self::OpenAi { OPENAI } else { DEEPSEEK }
    }
}

/// What pays for the requests to the model.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    ApiKey,
    /// The user's ChatGPT plan, through Sign in with ChatGPT.
    Chatgpt,
}

/// The only address a ChatGPT token may be sent to.
pub const OPENAI_URL: &str = "https://api.openai.com/v1";

lines!(ProviderLines {
    api: String,
    auth: AuthMode,
    model: String,
    effort: String,
    think: String,
    tier: String,
    small_height: u32,
    halves: bool,
    show_press: bool,
    keep_tokens: u64,
    url: String,
    key_env: String,
    live: String,
    transcribe: String,
    price: Price,
});

/// The model that looks at the screen and works the mouse and the keyboard, and what goes with it.
#[derive(Clone, Debug)]
pub struct Provider {
    pub name: String,
    pub api: Api,
    pub auth: AuthMode,
    pub model: String,
    pub effort: String,
    pub think: String,
    /// Empty: there is nothing to choose.
    pub tier: String,
    pub small_height: u32,
    /// Both halves of the screen go along with every picture, larger.
    pub halves: bool,
    /// After a click that changed nothing on the screen, the place goes along with the next picture, enlarged.
    pub show_press: bool,
    pub keep_tokens: u64,
    pub url: String,
    /// The environment variable the key is in.
    pub key_env: String,
    /// The model that listens while the executor is at work. Empty: push to talk.
    pub live: String,
    /// Who writes down what is said while the key is held.
    pub transcribe: String,
    pub price: Price,
}

/// Where a part of an API is, whether the address was written with a slash at its end or not.
pub fn at(url: &str, path: &str) -> String {
    format!("{}/{path}", url.trim_end_matches('/'))
}

impl Provider {
    /// As the program is delivered.
    fn of(api: Api) -> Self {
        let s = String::from;
        match api {
            Api::OpenAi => Self {
                name: s(OPENAI), api, auth: AuthMode::ApiKey, model: s("gpt-6.1-terra"), effort: s("none"), think: s("medium"), tier: s("fast"), small_height: 600, halves: false, show_press: false, keep_tokens: 32_000,
                url: s(OPENAI_URL), key_env: s("OPENAI_API_KEY"), live: s("gpt-live-1.2"), transcribe: s(OPENAI), price: Price::default(),
            },
            Api::DeepSeek => Self {
                name: s(DEEPSEEK), api, auth: AuthMode::ApiKey, model: s("deepseek-flash"), effort: s("low"), think: s("high"), tier: String::new(), small_height: 0, halves: false, show_press: true, keep_tokens: 18_000,
                url: s("https://api.deepseek.com"), key_env: s("DEEPSEEK_API_KEY"), live: String::new(), transcribe: s(DEEPSEEK), price: Price::default(),
            },
        }
    }

    pub fn at(&self, path: &str) -> String {
        at(&self.url, path)
    }

    /// For the user: which provider, and what pays for it.
    pub fn label(&self) -> String {
        if self.auth == AuthMode::Chatgpt { format!("{} (ChatGPT plan)", self.name) } else { self.name.clone() }
    }

    /// It thinks before every answer, long enough that nothing is heard of it for a while.
    pub fn ponders(&self) -> bool {
        !matches!(self.effort.as_str(), "" | "none" | "minimal" | "low")
    }
}

impl Default for Provider {
    fn default() -> Self {
        Self::of(Api::OpenAi)
    }
}

section!(LiveLines { watch: bool = true, decide: String = "gpt-6-luna".into(), gate: f64 = 0.6, act_gate: f64 = 0.3, ask_every_ms: u64 = 1000, pause_ms: u64 = 700, url: Option<String> = None, key_env: Option<String> = None });

/// How the model that listens is reached, and what it does.
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub model: String,
    pub watch: bool,
    pub decide: String,
    pub url: String,
    pub key_env: String,
}

lines!(TranscribeLines { model: String, url: String, key_env: String, languages: Vec<String>, keywords: Vec<String>, usd_per_hour: f64 });

/// Turns speech into text, a whole recording at a time.
#[derive(Clone, Debug)]
pub struct Transcribe {
    pub api: Api,
    pub model: String,
    pub url: String,
    pub key_env: String,
    /// What is likely to be spoken; empty: it finds out by itself.
    pub languages: Vec<String>,
    /// Names it should know how to write.
    pub keywords: Vec<String>,
    pub usd_per_hour: f64,
}

section!(Budget { daily_usd: f64 = 0.0, total_usd: f64 = 0.0 });

impl Budget {
    /// The user's own runs only count. Runs with test material, which nobody may be watching, stop at 3 USD a day unless the config names a limit.
    pub fn for_tests(&self) -> Self {
        if self.daily_usd > 0.0 || self.total_usd > 0.0 { self.clone() } else { Self { daily_usd: 3.0, total_usd: 0.0 } }
    }
}
section!(Screen { stop_button: bool = true, fps: u32 = 30, jpeg_quality: u8 = 85, quiet_ms: u64 = 150, first_change_ms: u64 = 350, max_settle_ms: u64 = 1500 });
section!(Session { ask_first: bool = true, away_s: u64 = 1800, task_clear_s: u64 = 45, wait_screen_s: u64 = 600, check_steps: usize = 40 });
section!(Log { dir: String = "logs".into(), text: bool = false, keep_days: u64 = 14, max_total_mb: u64 = 200 });

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub hotkeys: Hotkeys,
    pub audio: Audio,
    pub mouse: Mouse,
    pub model: Model,
    /// Everything that is written down about providers, by their names.
    #[serde(rename = "provider")]
    providers: BTreeMap<String, ProviderLines>,
    /// The one that is used.
    #[serde(skip)]
    pub provider: Provider,
    pub live: LiveLines,
    transcribe: BTreeMap<String, TranscribeLines>,
    pub budget: Budget,
    pub screen: Screen,
    pub session: Session,
    pub log: Log,
    /// The .env file that may hold keys.
    #[serde(skip)]
    pub env_file: std::path::PathBuf,
}

impl Config {
    /// Files and folders named in the settings, seen from the folder these are in.
    pub fn beside(mut self, dir: &Path) -> Self {
        self.log.dir = dir.join(&self.log.dir).to_string_lossy().into_owned();
        self.env_file = dir.join(".env");
        self
    }

    /// The key in this variable.
    pub fn key(&self, name: &str) -> Result<Key> {
        Key::load(name, &self.env_file)
    }

    /// `provider`, `auth`: what the command line says, whatever is in the file.
    pub fn load(path: &Path, provider: Option<&str>, auth: Option<AuthMode>) -> Result<Self> {
        let text = read_text(path)?;
        let c = toml::from_str(&text).map_err(|e| e.to_string()).and_then(|mut c: Self| {
            if let Some(p) = provider {
                c.model.provider = p.into();
            }
            c.settle(auth)
        });
        c.or_else(|e| bail!("{}\n{}", path.display(), e.trim_end()))
    }

    /// Find the provider that is wanted, and look whether it all can work.
    fn settle(mut self, auth: Option<AuthMode>) -> Result<Self, String> {
        self.provider = self.named(&self.model.provider)?;
        self.provider.auth = auth.unwrap_or(self.provider.auth);
        self.check()?;
        Ok(self)
    }

    /// What is written down about this provider, completed by what the program is delivered with.
    fn named(&self, name: &str) -> Result<Provider, String> {
        let name = name.trim();
        let found = self.providers.iter().find(|(n, _)| n.trim().eq_ignore_ascii_case(name));
        let Some(api) = found.and_then(|(_, l)| l.api.as_deref()).map_or_else(|| Api::named(name), Api::named) else {
            return Err(match found {
                None => {
                    let mut all: Vec<_> = [OPENAI, DEEPSEEK].map(String::from).into_iter().chain(self.providers.keys().cloned()).collect();
                    all.sort();
                    all.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
                    format!("[model] provider = \"{name}\" 未定义，可用：{}", all.join("、"))
                }
                Some((n, _)) => format!("[provider.{n}] api 应为 {OPENAI} 或 {DEEPSEEK}"),
            });
        };
        let (base, l) = (Provider::of(api), found.map(|f| f.1.clone()).unwrap_or_default());
        let own = Api::named(name).is_none();
        if own && (name.eq_ignore_ascii_case(LIVE) || name.is_empty() || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|', '.'])) {
            return Err(format!("[provider.{name}]：名称不能用作文件夹名（对应 prompts/<name>/）"));
        }
        Ok(Provider {
            name: if own { found.map_or(name, |f| f.0).trim().into() } else { api.name().into() },
            api,
            auth: l.auth.unwrap_or(base.auth),
            model: l.model.unwrap_or(base.model),
            effort: l.effort.unwrap_or(base.effort),
            think: l.think.unwrap_or(base.think),
            tier: l.tier.unwrap_or(base.tier),
            small_height: l.small_height.unwrap_or(base.small_height),
            halves: l.halves.unwrap_or(base.halves),
            show_press: l.show_press.unwrap_or(base.show_press),
            keep_tokens: l.keep_tokens.unwrap_or(base.keep_tokens),
            url: l.url.unwrap_or(base.url),
            key_env: l.key_env.unwrap_or(base.key_env),
            live: l.live.unwrap_or(base.live).trim().into(),
            transcribe: l.transcribe.unwrap_or(base.transcribe),
            price: l.price.unwrap_or(base.price),
        })
    }

    /// The always-on speech model, if there is to be one. It is OpenAI's, whoever the provider is.
    pub fn duplex(&self) -> Option<Live> {
        let l = &self.live;
        let home = if self.provider.api == Api::OpenAi { self.provider.clone() } else { self.named(OPENAI).unwrap_or_default() };
        (!self.provider.live.is_empty()).then(|| Live {
            model: self.provider.live.clone(),
            watch: l.watch,
            decide: l.decide.clone(),
            url: l.url.clone().unwrap_or(home.url),
            key_env: l.key_env.clone().unwrap_or(home.key_env),
        })
    }

    /// Who writes down what is said while the key is held. The address and the key are those of the provider from the same maker, unless others
    /// are written down.
    pub fn transcriber(&self) -> Result<Transcribe, String> {
        let name = self.provider.transcribe.trim();
        let api = Api::named(name).ok_or_else(|| format!("[provider.{}] transcribe = \"{name}\" 不支持，可用：{OPENAI}、{DEEPSEEK}", self.provider.name))?;
        let l = self.transcribe.iter().find(|(n, _)| n.trim().eq_ignore_ascii_case(name)).map(|(_, l)| l.clone()).unwrap_or_default();
        let home = if self.provider.api == api { self.provider.clone() } else { self.named(api.name())? };
        let (model, usd) = if api == Api::OpenAi { ("gpt-transcribe", 0.27) } else { ("asr", 0.058) };
        Ok(Transcribe {
            api,
            model: l.model.unwrap_or(model.into()),
            url: l.url.unwrap_or(home.url),
            key_env: l.key_env.unwrap_or(home.key_env),
            languages: l.languages.unwrap_or_default(),
            keywords: l.keywords.unwrap_or_default(),
            usd_per_hour: l.usd_per_hour.unwrap_or(usd),
        })
    }

    /// What can be read, but cannot work.
    fn check(&self) -> Result<(), String> {
        let (b, live, transcriber) = (&self.provider, self.duplex(), self.transcriber()?);
        let section = format!("[provider.{}]", b.name);
        if let Some(n) = self.transcribe.keys().find(|n| Api::named(n).is_none()) {
            return Err(format!("[transcribe.{n}] 不支持，可用：{OPENAI}、{DEEPSEEK}"));
        }
        for (place, url) in [(section.as_str(), &b.url), ("[live]", live.as_ref().map_or(&b.url, |l| &l.url)), ("[transcribe]", &transcriber.url)] {
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(format!("{place} url 应以 https:// 或 http:// 开头，当前为 \"{url}\""));
            }
        }
        if b.model.trim().is_empty() {
            return Err(format!("{section} model 不能为空"));
        }
        if b.auth == AuthMode::Chatgpt && (b.api != Api::OpenAi || b.url.trim_end_matches('/') != OPENAI_URL) {
            return Err(format!("{section} auth = \"chatgpt\" 只能用于 {OPENAI}，且 url 必须是 {OPENAI_URL}"));
        }
        for (place, key) in [(section.as_str(), &b.key_env), ("[live]", live.as_ref().map_or(&b.key_env, |l| &l.key_env)), ("[transcribe]", &transcriber.key_env)] {
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || key.starts_with("sk") {
                return Err(format!("{place} key_env 应为环境变量名，例如 \"{}\"，不能是 key 本身", Provider::of(b.api).key_env));
            }
        }
        if b.api == Api::DeepSeek && !b.tier.is_empty() {
            return Err(format!("{section} tier 只用于 {OPENAI}"));
        }
        if b.api == Api::OpenAi && (b.halves || b.show_press) {
            return Err(format!("{section} halves 和 show_press 只用于 {DEEPSEEK}"));
        }
        if !(12..=64).contains(&self.mouse.size) {
            return Err(format!("[mouse] size 取值范围为 12–64，当前为 {}", self.mouse.size));
        }
        if !(0.0..=3600.0).contains(&self.mouse.rest_s) {
            return Err(format!("[mouse] rest_s 取值范围为 0–3600，当前为 {}", self.mouse.rest_s));
        }
        if !(1..=100).contains(&self.screen.jpeg_quality) {
            return Err(format!("[screen] jpeg_quality 取值范围为 1–100，当前为 {}", self.screen.jpeg_quality));
        }
        if !(1..=60).contains(&self.screen.fps) {
            return Err(format!("[screen] fps 取值范围为 1–60，当前为 {}", self.screen.fps));
        }
        if b.small_height != 0 && !(300..=1080).contains(&b.small_height) {
            return Err(format!("{section} small_height 应为 0 或 300–1080，当前为 {}", b.small_height));
        }
        for (name, v) in [("gate", self.live.gate), ("act_gate", self.live.act_gate)] {
            if !(0.0..=1.0).contains(&v) {
                return Err(format!("[live] {name} 取值范围为 0–1，当前为 {v}"));
            }
        }
        if self.live.ask_every_ms != 0 && !(500..=60_000).contains(&self.live.ask_every_ms) {
            return Err(format!("[live] ask_every_ms 应为 0 或 500–60000，当前为 {}", self.live.ask_every_ms));
        }
        if !(200..=10_000).contains(&self.live.pause_ms) {
            return Err(format!("[live] pause_ms 取值范围为 200–10000，当前为 {}", self.live.pause_ms));
        }
        if self.model.max_parallel == 0 {
            return Err("[model] max_parallel 至少为 1".into());
        }
        let k = &self.hotkeys;
        for (name, combo) in [("toggle", &k.toggle), ("confirm", &k.confirm), ("talk", &k.talk)] {
            crate::keys::Combo::parse(combo).map_err(|_| format!("[hotkeys] {name} = \"{combo}\" 含有未知按键，格式如 \"ctrl+alt+shift+f9\""))?;
        }
        let talk = crate::keys::Combo::parse(&k.talk).expect("just read");
        // Ctrl or Alt would be down while the executor goes on with its work, and turn what it types into shortcuts
        if talk.keys.len() != 1 || !crate::keys::spare(talk.keys[0]) {
            return Err(format!("[hotkeys] talk = \"{}\" 不可用：需为不产生输入的单个键，例如 \"f8\"、\"insert\"、\"pause\"", k.talk));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|e| e.to_string())?.settle(None)
    }

    /// What the file says is what counts without it: for each provider, for its listener and for whoever writes down speech.
    #[test]
    fn example_file_matches_defaults() {
        let text = include_str!("../defaults/settings.toml");
        for provider in [OPENAI, DEEPSEEK] {
            let mut file: Config = toml::from_str(text).unwrap();
            file.model.provider = provider.into();
            let file = file.settle(None).unwrap();
            let bare = read(&format!("[model]\nprovider = \"{provider}\"")).unwrap();
            let all = |c: &Config| format!("{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}", c.provider, c.duplex(), (c.live.gate, c.live.act_gate, c.live.ask_every_ms, c.live.pause_ms), c.model, c.hotkeys, c.mouse, c.screen, c.session, c.audio, (&c.budget, &c.log));
            assert_eq!(all(&file), all(&bare));
            let (mut a, b) = (file.transcriber().unwrap(), bare.transcriber().unwrap());
            if provider == OPENAI {
                assert_eq!(std::mem::take(&mut a.languages), ["zh", "en"], "a hint in the file");
            }
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        assert_eq!(format!("{:?}", read("").unwrap().provider), format!("{:?}", Config::default().provider));
    }

    #[test]
    fn one_line_changes_the_provider_and_everything_that_goes_with_it() {
        let c = read("[model]\nprovider = \"deepseek\"").unwrap();
        assert_eq!((c.provider.name.as_str(), c.provider.model.as_str(), c.provider.at("responses").as_str()), ("deepseek", "deepseek-flash", "https://api.deepseek.com/responses"));
        let s = c.transcriber().unwrap();
        assert!(c.duplex().is_none() && s.api == Api::DeepSeek);
        let keys = [&c.provider.key_env, &s.key_env, &c.provider.url, &s.url];
        assert!(keys.iter().all(|k| !k.to_lowercase().contains("openai")), "nothing of OpenAI is needed: {keys:?}");
        // and what was written down for it counts
        let c = read("[model]\nprovider = \"deepseek\"\n[provider.deepseek]\neffort = \"low\"\nurl = \"http://127.0.0.1:1/\"\n[provider.openai]\nmodel = \"other\"").unwrap();
        assert_eq!((c.provider.effort.as_str(), c.provider.model.as_str(), c.transcriber().unwrap().url.as_str()), ("low", "deepseek-flash", "http://127.0.0.1:1/"));
        // the two can be mixed
        let c = read("[model]\nprovider = \"deepseek\"\n[provider.deepseek]\nlive = \"gpt-live-1.2\"\ntranscribe = \"openai\"").unwrap();
        let (l, s) = (c.duplex().unwrap(), c.transcriber().unwrap());
        assert_eq!((l.key_env.as_str(), s.key_env.as_str(), s.api, c.provider.key_env.as_str()), ("OPENAI_API_KEY", "OPENAI_API_KEY", Api::OpenAi, "DEEPSEEK_API_KEY"));
        // one address for everything of a maker
        let c = read("[provider.openai]\nurl = \"https://proxy/v1\"").unwrap();
        assert_eq!((c.duplex().unwrap().url.as_str(), c.transcriber().unwrap().url.as_str()), ("https://proxy/v1", "https://proxy/v1"));
        assert!(read("[provider.openai]\nlive = \"\"").unwrap().duplex().is_none());
    }

    #[test]
    fn a_custom_provider() {
        let luna = "[model]\nprovider = \"cheap\"\n[provider.\"cheap\"]\napi = \"openai\"\nmodel = \"gpt-6-luna\"\n";
        let c = read(luna).unwrap();
        assert_eq!((c.provider.name.as_str(), c.provider.api, c.provider.model.as_str(), c.provider.small_height), ("cheap", Api::OpenAi, "gpt-6-luna", 600));
        assert!(read(&luna.replace("api = \"openai\"\n", "")).unwrap_err().contains("api 应为"));
        assert!(read("[model]\nprovider = \"Claude\"").unwrap_err().contains("deepseek、openai"));
        assert!(read(&luna.replace("cheap", "a/b")).unwrap_err().contains("prompts/"));
    }

    #[test]
    fn only_test_runs_have_a_limit_of_their_own() {
        let b = Budget::default();
        assert_eq!((b.daily_usd, b.total_usd), (0.0, 0.0));
        assert_eq!(b.for_tests().daily_usd, 3.0);
        assert_eq!(Budget { daily_usd: 0.0, total_usd: 10.0 }.for_tests().daily_usd, 0.0, "a named limit stays as it is");
    }

    #[test]
    fn typos_are_rejected() {
        assert!(toml::from_str::<Config>("[mouse]\nspede = \"fast\"").is_err());
    }

    #[test]
    fn mistakes_name_the_file_and_the_line() {
        let path = std::env::temp_dir().join(format!("sayhand-settings-{}.toml", std::process::id()));
        let wrong = |text: &str| {
            std::fs::write(&path, text).unwrap();
            let e = format!("{:#}", Config::load(&path, None, None).unwrap_err());
            assert!(e.contains("sayhand-settings-"), "{e}");
            e
        };
        for (text, part) in [
            ("[mouse]\nspede = \"fast\"", "line 2"),
            ("[mouse]\nspeed = \"quick\"", "balanced"),
            ("[modle]\nprovider = \"a\"", "modle"),
            ("[provider.openai]\nmodel = \"a\"\nmodel = \"b\"", "duplicate"),
            ("[provider.openai]\nmodel = \"\"", "model"),
            ("[provider.openai]\nauth = \"plan\"", "chatgpt"),
            ("[provider.openai]\nauth = \"chatgpt\"\nurl = \"https://proxy/v1\"", OPENAI_URL),
            ("[model]\nprovider = \"deepseek\"\n[provider.deepseek]\nauth = \"chatgpt\"", "auth"),
            ("[provider.openai]\nurl = \"api.openai.com\"", "https://"),
            ("[provider.openai]\nkey_env = \"sk-abc\"", "key_env"),
            ("[model]\nprovider = \"deepseek\"\n[provider.deepseek]\ntier = \"fast\"", "tier"),
            ("[transcribe.other]\nmodel = \"a\"", "other"),
            ("[mouse]\nsize = 500", "12–64"),
            ("[hotkeys]\ntoggle = \"ctrl+banana\"", "banana"),
        ] {
            assert!(wrong(text).contains(part), "{text}");
        }
        for key in ["a", "space", "enter", "ctrl", "esc", "ctrl+f8"] {
            assert!(wrong(&format!("[hotkeys]\ntalk = \"{key}\"")).contains("talk"), "{key}");
        }
        // whole numbers may be written where fractions are possible
        std::fs::write(&path, "\u{feff}[mouse]\r\nrest_s = 2\r\n[budget]\r\ndaily_usd = 0\r\n[hotkeys]\r\ntalk = \"pause\"").unwrap();
        assert_eq!(Config::load(&path, None, None).unwrap().mouse.rest_s, 2.0);
        assert_eq!(Config::load(&path, Some("DeepSeek"), None).unwrap().provider.name, "deepseek");
        assert_eq!(Config::load(&path, None, Some(AuthMode::Chatgpt)).unwrap().provider.auth, AuthMode::Chatgpt);
        assert!(Config::load(&path, Some("deepseek"), Some(AuthMode::Chatgpt)).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
