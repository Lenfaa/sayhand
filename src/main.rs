mod action;
mod agent;
mod annotate;
mod annotate_demo;
mod annotate_window;
mod audio;
mod auth;
mod bench;
mod capture;
mod chatgpt;
mod config;
mod console_input;
mod conversation;
mod crops;
mod displays;
mod executor;
mod frame;
mod frame_history;
mod input;
mod input_hook;
mod key;
mod keys;
mod ledger;
mod level_meter;
mod listener;
mod live_rtc;
mod log;
mod overlay;
mod phrases;
mod pointer_lease;
mod prompts;
mod sim;
mod track;
mod transcriber;
mod ui;
mod vision;
mod wincrypt;

use agent::{Agent, Ev, Hearing, Opts, Parts};
use anyhow::{Context, Result, bail};
use auth::Auth;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use windows::Win32::System::Console::*;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};

const HELP: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"), " — 语音控制 Windows 桌面

用法：", env!("CARGO_PKG_NAME"), " <命令> [选项]

  run              运行；默认只记录动作，不操作鼠标键盘
  login [--new]    用 ChatGPT 账号登录，供 auth = \"chatgpt\" 使用；--new 更换账号
  logout           退出登录并删除本机凭据
  models           列出 ChatGPT 订阅可用的模型
  check            检查设置、key、麦克风和显示器，不联网
  restore          恢复默认设置和提示词，当前文件移到 backup-<时间>/
  prompt           输出发给模型的提示词和工具定义
  mic              测量各麦克风的音量，不保存、不联网
  cursor           演示光标叠加层
  annotate-demo    演示屏幕标注；--png <目录> 输出为图片
  bench <targets.json> <图片目录> [--limit <n>]    测量点击命中率和延迟，产生费用

通用选项：
  --config <文件>      设置文件，默认为程序目录下的 settings.toml；prompts/ 和 .env 在同一目录
  --provider <名称>    覆盖 [model] provider
  --auth <方式>        覆盖 auth：api_key | chatgpt

run 的选项：
  --execute            执行鼠标键盘操作
  --start              启动后立即开始会话
  --mic <名称>         麦克风名称的一部分

测试选项（不能与 --execute 同用）：
  --sim <文件>         用模拟桌面代替真实屏幕，如 testdata/sim/sim.json
  --state <名称>       模拟桌面的初始画面
  --wav <文件>         用 PCM16 WAV 代替麦克风
  --say <文字>         模拟终端输入，可重复；仅限未使用 Live 时
  --touch-at <时间>    模拟用户点击，如 9000:600,750;16000:80,20（毫秒:x,y）
  --shots <目录>       保存模拟桌面的每个画面
  --early-audio        连接建立前就开始播放 WAV
  --once <秒>          完成后退出，最长运行时间");

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        let i = self.rest.iter().position(|a| a == name);
        i.map(|i| self.rest.remove(i)).is_some()
    }
    fn value(&mut self, name: &str) -> Result<Option<String>> {
        let Some(i) = self.rest.iter().position(|a| a == name) else { return Ok(None) };
        self.rest.remove(i);
        if i >= self.rest.len() {
            bail!("{name} 缺少参数");
        }
        Ok(Some(self.rest.remove(i)))
    }
    fn done(self) -> Result<()> {
        if self.rest.is_empty() { Ok(()) } else { bail!("未知参数：{}", self.rest.join(" ")) }
    }
}

/// Selecting text in the console would freeze our output, and with it the whole program.
fn disable_quick_edit() {
    unsafe {
        if let Ok(h) = GetStdHandle(STD_INPUT_HANDLE) {
            let mut m = CONSOLE_MODE::default();
            if GetConsoleMode(h, &mut m).is_ok() {
                let _ = SetConsoleMode(h, (m & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS);
            }
        }
    }
}

/// "9000" or "9000:600,750": when the pretend user clicks, and where.
fn touch_at(s: &str) -> Result<(Duration, Option<(i32, i32)>)> {
    let (t, at) = s.split_once(':').map_or((s, None), |(t, p)| (t, Some(p)));
    let at = at.map(|p| p.split_once(',').context("--touch-at 的位置格式为 x,y")).transpose()?;
    Ok((Duration::from_millis(t.parse()?), at.map(|(x, y)| anyhow::Ok((x.parse()?, y.parse()?))).transpose()?))
}

fn auth_mode(s: &str) -> Result<config::AuthMode> {
    Ok(match s {
        "api_key" => config::AuthMode::ApiKey,
        "chatgpt" => config::AuthMode::Chatgpt,
        _ => bail!("--auth 可用：api_key、chatgpt"),
    })
}

/// Only draws; the real pointer is left alone.
fn cursor(cfg: &config::Config) -> Result<()> {
    use overlay::Pointer;
    let all = displays::list();
    let o = overlay::Overlay::start(Default::default(), cfg.mouse.size, Duration::from_secs_f64(cfg.mouse.rest_s))?;
    // a round on every display, so that the way from one to the other is shown too
    for speed in [config::Speed::Deliberate, config::Speed::Balanced, config::Speed::Fast] {
        println!("{speed:?}");
        for d in &all {
            let (x, y, w, h) = (d.x, d.y, d.w as i32, d.h as i32);
            let bar = |text: &str| overlay::Bar { text: text.into(), stop: true, screen: [x, y, w, h], scale: d.scale as f32 / 100.0 };
            o.bar(Some(bar(if speed == config::Speed::Fast { "比较显卡价格" } else { "执行中" })));
            let stops = [(x + w / 4, y + h / 3), (x + w * 3 / 4, y + h / 3), (x + w * 3 / 5, y + h * 3 / 4)];
            let mut from = overlay::way_in(stops[0], [x, y, x + w, y + h]);
            for to in stops {
                let (pts, dur) = executor::path(from, to, speed);
                for p in &pts {
                    o.at(p.0, p.1);
                    std::thread::sleep(dur / pts.len() as u32);
                }
                o.press();
                std::thread::sleep(Duration::from_millis(450));
                from = to;
            }
        }
        o.bar(None);
        o.leave();
        std::thread::sleep(Duration::from_millis(1200));
    }
    Ok(())
}

/// The model at work, in one line.
fn describe(b: &config::Provider) -> String {
    let tier = if b.tier.is_empty() { String::new() } else { format!(", tier {}", b.tier) };
    format!("{} / {}（effort {}{tier}）", b.label(), b.model, b.effort)
}

/// What the requests to the model are authorised with. On the plan: only with a model the account really has.
async fn authorize(cfg: &config::Config) -> Result<Auth> {
    let b = &cfg.provider;
    if b.auth == config::AuthMode::ApiKey {
        return Ok(Auth::Key(cfg.key(&b.key_env)?));
    }
    let p = chatgpt::Plan::open()?;
    println!("使用 ChatGPT 订阅，用量：{}", chatgpt::USAGE);
    match p.models().await {
        Ok(all) if !all.iter().any(|(id, _)| *id == b.model) => {
            bail!("订阅中没有模型 {}，可用：{}", b.model, all.into_iter().map(|m| m.0).collect::<Vec<_>>().join("、"));
        }
        Ok(_) => {}
        Err(e) if p.stopped().is_some() => return Err(e),
        // the list is only asked for to say early what is wrong
        Err(e) => println!("{e:#}"),
    }
    Ok(Auth::Plan(p))
}

async fn models(p: &Arc<chatgpt::Plan>, cfg: &config::Config) -> Result<()> {
    for (id, name) in p.models().await? {
        println!("{} {id}  {name}", if id == cfg.provider.model { "*" } else { " " });
    }
    println!("用量和上限：{}", chatgpt::USAGE);
    Ok(())
}

/// How the user's words get to the model. Only the keys that are needed are asked for.
fn hearing(cfg: &config::Config, http: &reqwest::Client) -> Result<Hearing> {
    if let Some(live) = cfg.duplex() {
        let key = cfg.key(&live.key_env).with_context(|| format!("{} 需要 API key，ChatGPT 订阅不包含语音接口；也可以将 [provider.{}] live 设为 \"\"", live.model, cfg.provider.name))?;
        return Ok(Hearing::Always { live, key, http: http.clone() });
    }
    let to = cfg.transcriber().map_err(anyhow::Error::msg)?;
    Ok(Hearing::Held(match cfg.key(&to.key_env) {
        Ok(k) => Some(Arc::new(transcriber::Transcriber::new(to, k)?)),
        Err(e) => {
            println!("语音转写不可用（{}），仅支持文字输入：{e:#}", to.api.name());
            None
        }
    }))
}

fn check(cfg: &config::Config) -> Result<()> {
    let key = |name: &str| format!("{name} {}", if cfg.key(name).is_ok() { "已设置" } else { "未设置" });
    let b = &cfg.provider;
    let credentials = if b.auth == config::AuthMode::Chatgpt { chatgpt::status() } else { key(&b.key_env) };
    println!("模型：{}，{}，{credentials}", describe(b), b.url);
    match (cfg.duplex(), cfg.transcriber()) {
        (Some(l), _) => println!("语音：{}（{}），{}，{}", l.model, if l.watch { "音频和屏幕" } else { "仅音频" }, l.url, key(&l.key_env)),
        (None, Ok(t)) => println!("语音：按住 {}，{} {}，{}，{}", keys::pretty(&cfg.hotkeys.talk), t.api.name(), t.model, t.url, key(&t.key_env)),
        (None, Err(e)) => println!("语音：{e}"),
    }
    match audio::find_mic(&cfg.audio.microphone) {
        Ok((_, m)) => println!("麦克风：{m}"),
        Err(e) => println!("麦克风：{e:#}"),
    }
    for (_, m) in audio::mics() {
        println!("  可用：{m}");
    }
    let all = displays::list();
    for (i, d) in all.iter().enumerate() {
        println!("{}：{}x{}，({}, {})，{}%", displays::name_zh(&all, i), d.w, d.h, d.x, d.y, d.scale);
    }
    println!("快捷键：开始/结束 {}，确认 {}，停止 Esc Esc", keys::pretty(&cfg.hotkeys.toggle), keys::pretty(&cfg.hotkeys.confirm));
    println!("日志：{}，保留 {} 天，上限 {} MB", cfg.log.dir, cfg.log.keep_days, cfg.log.max_total_mb);
    price_hint(cfg);
    Ok(())
}

/// Without a price the costs at the bottom of the terminal would be wrong.
fn price_hint(cfg: &config::Config) {
    let b = &cfg.provider;
    if b.price.input <= 0.0 && ledger::known(&b.model).is_none() {
        println!("{} 的价格未知，费用按最高价估算；可在 [provider.{}] 设置 price", b.model, b.name);
    }
}

fn mic(cfg: &config::Config) -> Result<()> {
    let names: Vec<_> = audio::mics().into_iter().map(|m| m.1.name).collect();
    if names.is_empty() {
        bail!("未找到麦克风");
    }
    for (i, n) in names.iter().enumerate() {
        println!("{}. {n}", i + 1);
    }
    println!("\n请对着麦克风说话，最长 30 秒");
    let log = log::Log::start(&cfg.log)?;
    let found = audio::measure(Duration::from_secs(6), Duration::from_secs(30), |all| {
        ui::live(all.iter().enumerate().map(|(i, h)| format!("{} {}  ", i + 1, level_meter::meter(h.now))).collect());
    });
    ui::live(String::new());
    let mut best: Option<&audio::Heard> = None;
    for (i, h) in found.iter().enumerate() {
        let db = level_meter::db(h.loudest);
        let word = match (&h.error, h.loudest) {
            (Some(e), _) => format!("错误，{e}"),
            _ if h.samples == 0 => "没有数据".into(),
            (_, l) if l < level_meter::SILENT => "静音".into(),
            (_, l) if l < level_meter::VOICE => format!("仅底噪，最大 {db} dB"),
            _ => format!("有声音，最大 {db} dB"),
        };
        println!("{}. {}{}：{word}", i + 1, h.info.name, if h.info.default { "（Windows 默认）" } else { "" });
        log.ev("mic_test", serde_json::json!({"name": h.info.name, "default": h.info.default, "samples": h.samples, "loudest_db": db, "error": h.error}));
        if h.loudest >= level_meter::VOICE && best.is_none_or(|b| h.loudest > b.loudest) {
            best = Some(h);
        }
    }
    match best {
        Some(h) => println!("\n[audio] microphone = \"{}\"", h.info.name),
        None => println!("\n未检测到语音"),
    }
    Ok(())
}

async fn run(mut cfg: config::Config, prompts: prompts::Prompts, mut args: Args) -> Result<()> {
    let execute = args.flag("--execute");
    let (wav, sim_file, state) = (args.value("--wav")?, args.value("--sim")?, args.value("--state")?);
    let early_audio = args.flag("--early-audio");
    if let Some(m) = args.value("--mic")? {
        cfg.audio.microphone = m;
    }
    let once = args.value("--once")?.map(|s| s.parse::<u64>()).transpose()?.map(Duration::from_secs);
    let touch = args.value("--touch-at")?.map_or(Ok(vec![]), |s| s.split(';').map(touch_at).collect::<Result<Vec<_>>>())?.into();
    let shots = args.value("--shots")?;
    let mut say = std::collections::VecDeque::new();
    while let Some(s) = args.value("--say")? {
        say.push_back(s);
    }
    if !say.is_empty() && cfg.duplex().is_some() {
        bail!("--say 需要将 live 设为 \"\"");
    }
    let autostart = args.flag("--start") || wav.is_some() || !say.is_empty();
    args.done()?;
    if execute && (wav.is_some() || sim_file.is_some() || !say.is_empty()) {
        bail!("--execute 不能与 --wav、--sim、--say 同用");
    }
    let (toggle, confirm) = (keys::Combo::parse(&cfg.hotkeys.toggle)?, keys::Combo::parse(&cfg.hotkeys.confirm)?);
    if toggle.main().is_none() || confirm.main().is_none() || toggle.same(&confirm) {
        bail!("[hotkeys] toggle 和 confirm 需各含一个非修饰键，且不能相同");
    }
    let talk = keys::Combo::parse(&cfg.hotkeys.talk)?;
    if talk.same(&toggle) || talk.same(&confirm) {
        bail!("[hotkeys] talk 不能与 toggle、confirm 相同");
    }

    let dir = PathBuf::from(&cfg.log.dir);
    let log = log::Log::start(&cfg.log)?;
    let auth = authorize(&cfg).await?;
    let testing = wav.is_some() || sim_file.is_some();
    let ledger = ledger::Ledger::open(&dir.join("costs.jsonl"), if testing { cfg.budget.for_tests() } else { cfg.budget.clone() }, cfg.provider.price.clone())?.on_plan(auth.plan().is_some());
    let http = vision::client()?;
    let hearing = hearing(&cfg, &http)?;
    // only a key that is good for something is taken away from the other programs
    let talk = matches!(hearing, Hearing::Held(Some(_))).then_some(talk);
    let whole = matches!(hearing, Hearing::Held(_));
    let store = Arc::new(frame::FrameStore::default());
    let sim = sim_file.map(|f| sim::Sim::load(Path::new(&f), state.as_deref(), store.clone(), log.clone())).transpose()?;
    // the console this runs in is in front right now; it is never a reason to look at its display
    let view = Arc::new(match &sim {
        Some(s) => displays::View::new(s.displays(), 0),
        None => displays::View::new(displays::list(), input::real_foreground()),
    });
    if let Some(s) = &sim {
        s.watch(view.clone(), shots.map(PathBuf::from));
    }
    let screens = view.displays().len() > 1;
    let responses = cfg.provider.at("responses");
    let line = Some(match cfg.provider.api {
        config::Api::OpenAi => conversation::Line::new(&responses, auth.clone(), log.clone()),
        config::Api::DeepSeek => conversation::Line::telling_all(&responses, auth.clone(), log.clone(), http.clone()),
    });
    let elevated = input::we_are_elevated() && sim.is_none();
    let case = prompts::Case { screens, small: cfg.provider.small_height > 0, parts: cfg.provider.api == config::Api::DeepSeek, ask_first: cfg.session.ask_first, elevated, whole };
    let vision = Arc::new(vision::Vision { http, auth, provider: cfg.provider.clone(), quality: cfg.screen.jpeg_quality, prompts: Arc::new(prompts), case, line });
    let generation = Arc::new(AtomicU64::new(1));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    let body: Box<dyn input::InputSink> =
        if execute { Box::new(input::RealInput::default()) } else { Box::new(input::DryInput { sim: sim.clone() }) };
    let ms = Duration::from_millis;
    let stop = overlay::StopButton::default();
    let tip = if sim.is_some() {
        overlay::Tip::default()
    } else {
        let rest = Duration::from_secs_f64(cfg.mouse.rest_s);
        overlay::Overlay::start(stop.clone(), cfg.mouse.size, rest).map(|o| overlay::Tip::new(o, rest)).unwrap_or_else(|e| {
            println!("光标叠加层不可用：{e:#}");
            overlay::Tip::default()
        })
    };
    // our own marks are no change of the screen
    let ours = |store: &Arc<frame::FrameStore>| {
        let store = store.clone();
        move |areas: &[annotate::Rf]| {
            let r = |a: &annotate::Rf| frame::Rect { x0: a[0].floor() as i32, y0: a[1].floor() as i32, x1: a[2].ceil() as i32, y1: a[3].ceil() as i32 };
            store.set_ours(&areas.iter().map(r).collect::<Vec<_>>())
        }
    };
    let paint = sim.clone();
    let make = move || -> Result<Box<dyn annotate::Painter>> {
        Ok(match paint {
            Some(s) => Box::new(sim::SimPainter::new(s)?),
            None => Box::new(annotate_window::Canvas::new()?),
        })
    };
    let ink = annotate::Ink::start(make, ours(&store), tip.clone()).unwrap_or_else(|e| {
        println!("屏幕标注不可用：{e:#}");
        annotate::Ink::unseen(ours(&store))
    });
    let lease = Arc::new(pointer_lease::Lease::default());
    let next = Arc::new(executor::Next::default());
    let executor = executor::Executor {
        body,
        tip: tip.clone(),
        marks: ink.watch.clone(),
        lease: lease.clone(),
        still: ms(cfg.mouse.still_ms),
        patience: ms(cfg.mouse.patience_ms),
        store: store.clone(),
        speed: cfg.mouse.speed,
        settle: frame::Settle { first: ms(cfg.screen.first_change_ms), quiet: ms(cfg.screen.quiet_ms), max: ms(cfg.screen.max_settle_ms) },
        generation: generation.clone(),
        reserved: [&toggle, &confirm].into_iter().chain(&talk).cloned().collect(),
        aimed: None,
        practice: !execute && sim.is_none(),
        last_press: std::time::Instant::now(),
        hurried: false,
        rested: false,
        drifted: false,
        next: next.clone(),
        follows: false,
        grip: executor::Grip::default(),
        search: false,
    };
    let (jobs, jobs_rx) = std::sync::mpsc::channel();
    let htx = tx.clone();
    let executor = std::thread::spawn(move || executor.run(jobs_rx, move |o| drop(htx.send(Ev::Executed(o)))));

    if sim.is_none() {
        let gtx = tx.clone();
        let core = input_hook::Core::new(toggle, confirm, lease, ink.watch.clone(), stop).talking_with(talk);
        input_hook::start(core, generation.clone(), move |g| drop(gtx.send(Ev::Guard(g))))?;
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        println!("模型：{}", describe(&cfg.provider));
        price_hint(&cfg);
        match &hearing {
            Hearing::Always { live, .. } => println!("语音：{}（{}）", live.model, if live.watch { "音频和屏幕持续传输" } else { "音频持续传输" }),
            Hearing::Held(Some(s)) => println!("语音：按住 {}，{}；也可在终端输入", keys::pretty(&cfg.hotkeys.talk), s.name()),
            Hearing::Held(None) => println!("语音：不可用，请在终端输入"),
        }
        println!("模式：{}", if execute { "执行" } else { "仅记录" });
        if execute && !input::we_are_elevated() {
            println!("权限：非管理员，无法操作以管理员身份运行的窗口");
        }
        if !cfg.session.ask_first {
            println!("ask_first = false：发送、删除、付款等步骤不再确认");
        }
        println!("快捷键：{} 开始/结束，Esc Esc 停止，Ctrl+C 退出；用户的点击、滚轮和键盘输入会暂停执行", keys::pretty(&cfg.hotkeys.toggle));
    }
    let source = wav.map_or_else(|| audio::Source::Mic(cfg.audio.microphone.clone()), |w| audio::Source::Wav(w.into()));
    let mut mic = String::new();
    if matches!(source, audio::Source::Mic(_)) {
        // a wrong name should fail now, not after the hotkey; but whoever can type gets along without a microphone
        match audio::find_mic(&cfg.audio.microphone) {
            Ok((_, m)) => {
                mic = m.to_string();
                println!("麦克风：{mic}");
            }
            Err(e) if whole => println!("麦克风：{e:#}，仅支持文字输入"),
            Err(e) => return Err(e),
        }
    }
    let shown: Vec<_> = view.displays().iter().map(|d| format!("{}x{} at {},{} {}%", d.w, d.h, d.x, d.y, d.scale)).collect();
    log.ev("start", serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "provider": cfg.provider.name, "model": cfg.provider.model, "tier": cfg.provider.tier, "effort": cfg.provider.effort, "whole": whole, "execute": execute, "autostart": autostart, "elevated": input::we_are_elevated(), "displays": shown}));
    if sim.is_none() && screens {
        println!("显示器：{}，跟随前台窗口", view.displays().len());
    }
    let front = sim.clone();
    let pages = frame_history::Pages::start(store.clone(), move || front.as_ref().map_or_else(input::real_front_title, |s| s.state()));
    let opts = Opts { source, sim, execute, early_audio, once, autostart, mic, touch, say };
    let typing = tx.clone();
    let _terminal = whole.then(|| console_input::start(move |t| drop(typing.send(Ev::Typed(t)))));
    let number = generation.clone();
    // the job channel closes at the end, whatever that is; the executor releases every key before its thread ends
    executor::until_let_go(Agent::new(Parts { cfg, view, log, ledger, vision, store, pages, generation, next, tip, jobs, tx, ink, opts, hearing }).run(rx), number, executor).await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args { rest: std::env::args().skip(1).collect() };
    if args.rest.is_empty() || args.flag("--help") || args.flag("-h") {
        println!("{HELP}");
        return Ok(());
    }
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    disable_quick_edit();
    // the files the user edits are beside the program, or beside the settings that were named
    let own = args.value("--config")?.map(PathBuf::from);
    let home = own.as_ref().map_or_else(prompts::Home::of_the_program, |p| Ok(prompts::Home(p.parent().unwrap_or(Path::new("")).into())))?;
    if args.rest.first().is_some_and(|a| a == "restore") {
        println!("已恢复默认设置，原文件在 {}", home.restore()?.display());
        return Ok(());
    }
    if own.is_none() {
        for f in home.prepare()? {
            println!("已创建 {f}");
        }
    }
    let (provider, auth) = (args.value("--provider")?, args.value("--auth")?.map(|a| auth_mode(&a)).transpose()?);
    let cfg = config::Config::load(own.as_deref().unwrap_or(&home.settings()), provider.as_deref(), auth)?.beside(&home.0);
    if own.is_none() {
        for f in home.prepare_for(&cfg.provider.name, cfg.provider.api)? {
            println!("已创建 {f}");
        }
    }
    let prompts = home.prompts(&cfg.provider.name, cfg.provider.api)?;
    if args.rest.is_empty() {
        bail!("缺少命令，用 --help 查看用法");
    }
    match args.rest.remove(0).as_str() {
        "run" => run(cfg, prompts, args).await,
        "login" => {
            let new = args.flag("--new");
            args.done()?;
            models(&chatgpt::login(new).await?, &cfg).await
        }
        "logout" => chatgpt::logout().await,
        "models" => models(&chatgpt::Plan::open()?, &cfg).await,
        "check" => check(&cfg),
        "mic" => mic(&cfg),
        "cursor" => cursor(&cfg),
        "annotate-demo" => {
            let png = args.value("--png")?;
            args.done()?;
            match png {
                Some(dir) => annotate_demo::pictures(&dir),
                None => annotate_demo::on_screen(),
            }
        }
        "prompt" => {
            let case = prompts::Case { screens: displays::list().len() > 1, small: cfg.provider.small_height > 0, parts: cfg.provider.api == config::Api::DeepSeek, ask_first: cfg.session.ask_first, elevated: input::we_are_elevated(), whole: cfg.duplex().is_none() };
            println!("{:#}", vision::fixed_part(&prompts, case));
            Ok(())
        }
        "bench" => {
            let limit = args.value("--limit")?.map(|s| s.parse()).transpose()?;
            let meta = args.rest.first().context("缺少 targets.json")?.clone();
            let dir = args.rest.get(1).context("缺少图片目录")?.clone();
            {
                let auth = authorize(&cfg).await?;
                bench::run(cfg, auth, prompts, Path::new(&meta), Path::new(&dir), limit).await
            }
        }
        other => bail!("未知命令 {other}，用 --help 查看用法"),
    }
}
