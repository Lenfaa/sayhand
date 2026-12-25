//! Sign in with ChatGPT: requests to the model count against the user's own plan instead of an API key. See
//! https://developers.openai.com/siwc for the flow (OAuth with PKCE, dynamic registration, a loopback redirect).
//! The access token lasts an hour and is renewed here. Tokens are kept in memory and in one file encrypted with DPAPI.
//! No type here has Debug, so none can end up in a log by accident.
use crate::wincrypt;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const REVOKE: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
const KEYS: &str = "https://auth.openai.com/.well-known/jwks.json";
const RESOURCE: &str = "https://api.openai.com/v1";
const MODELS: &str = "https://api.openai.com/v1/models";
/// The permission that makes requests count against the plan.
const DIRECT: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Stands in for our id until the first sign-in has given us one.
const NEWCOMER: &str = "dynamic_agent_client";
/// Shown in the browser and in ChatGPT's settings. OpenAI asks for the real name of the program, always the same one.
const APP: &str = env!("CARGO_PKG_NAME");
const BACK: &str = "/auth/callback";
/// Where the user sees how much of the plan is used, and sets a limit for this program.
pub const USAGE: &str = "https://chatgpt.com/settings/usage";
const LOGIN: &str = concat!("请运行 ", env!("CARGO_PKG_NAME"), " login");
/// Renew in the background when less than this is left, and wait for the new token when less than the second one is.
const SOON: i64 = 600;
const LAST: i64 = 30;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Everything there is to remember about one sign-in.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// Names this PC to OpenAI. Made once, before the first sign-in.
    host: String,
    /// The id OpenAI gave this program at the first sign-in. Kept after signing out, so that it is not registered twice.
    client: String,
    subject: String,
    email: String,
    scopes: Vec<String>,
    access: String,
    refresh: String,
    /// When the access token ends, and from when on it may be renewed (seconds since 1970).
    until: i64,
    renew_from: i64,
}

impl Saved {
    fn left(&self) -> i64 {
        if self.access.is_empty() { 0 } else { self.until - now() }
    }

    fn sign_out(&mut self) {
        (self.access, self.refresh, self.until, self.renew_from) = Default::default();
    }

    /// Take over what the token endpoint answered. Nothing is changed if something is missing.
    fn take(&mut self, v: &Value) -> Result<()> {
        let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
        let (Some(access), Some(refresh), Some(secs)) = (s("access_token"), s("refresh_token"), v["expires_in"].as_i64().filter(|n| *n > 0)) else {
            bail!("登录服务返回的内容不完整");
        };
        if !s("token_type").is_some_and(|t| t.eq_ignore_ascii_case("bearer")) {
            bail!("登录服务返回了未知的凭据类型");
        }
        if let Some(list) = s("scope") {
            self.scopes = list.split_whitespace().map(Into::into).collect();
        }
        let from = &v["earliest_refresh_at"];
        self.renew_from = from.as_i64().or_else(|| Some(chrono::DateTime::parse_from_rfc3339(from.as_str()?).ok()?.timestamp())).unwrap_or(0);
        (self.access, self.refresh, self.until) = (access.into(), refresh.into(), now() + secs);
        Ok(())
    }
}

/// The encrypted file, in the user's own folder.
#[derive(Clone)]
struct Store(PathBuf);

impl Store {
    fn usual() -> Result<Self> {
        let home = std::env::var_os("USERPROFILE").context("缺少 USERPROFILE")?;
        Ok(Self(PathBuf::from(home).join(concat!(".", env!("CARGO_PKG_NAME"))).join("chatgpt.dat")))
    }

    fn load(&self) -> Result<Option<Saved>> {
        match std::fs::read(&self.0) {
            Ok(b) => Ok(Some(serde_json::from_slice(&wincrypt::unseal(&b)?).map_err(|_| anyhow!("登录信息已损坏：{}", self.0.display()))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("无法读取 {}", self.0.display())),
        }
    }

    /// In one go: after a crash there is the old file or the new one, never half of it.
    fn save(&self, s: &Saved) -> Result<()> {
        let dir = self.0.parent().context("没有文件夹")?;
        std::fs::create_dir_all(dir)?;
        let part = self.0.with_extension("part");
        std::fs::write(&part, wincrypt::seal(&serde_json::to_vec(s)?)?)?;
        std::fs::rename(&part, &self.0).with_context(|| format!("无法写入 {}", self.0.display()))
    }

    /// Only one program at a time may renew: every renewal makes the token before it useless.
    async fn lock(&self) -> Result<File> {
        std::fs::create_dir_all(self.0.parent().context("没有文件夹")?)?;
        let path = self.0.with_extension("lock");
        for _ in 0..400 {
            if let Ok(f) = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(&path) {
                return Ok(f);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("登录信息被另一个进程占用")
    }
}

/// What went wrong, in the words of the server. Its answers come in several shapes.
struct Trouble {
    code: String,
    param: String,
    text: String,
}

fn trouble(v: &Value) -> Trouble {
    let e = if v["error"].is_object() { &v["error"] } else { v };
    let first = |keys: &[&str]| keys.iter().find_map(|k| e[k].as_str()).unwrap_or("").to_string();
    Trouble { code: first(&["code", "error", "type"]), param: first(&["param"]), text: first(&["message", "error_description", "detail"]) }
}

/// Errors after which asking again is of no use until the user has done something.
fn final_word(code: &str) -> Option<String> {
    Some(match code {
        "subscription_sharing_usage_limit_exceeded" => format!("ChatGPT 订阅额度已用完，或达到为本程序设置的上限：{USAGE}"),
        "subscription_sharing_user_not_eligible" => "该 ChatGPT 账号或工作区不支持在第三方程序中使用订阅".into(),
        "chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context" => {
            format!("登录时未授权使用订阅，{LOGIN} 并在网页上同意")
        }
        _ => return None,
    })
}

/// The sign-in is over, a new one is needed.
fn signed_out(code: &str) -> bool {
    matches!(
        code,
        "invalid_grant" | "invalid_refresh_token" | "token_expired" | "refresh_token_expired" | "refresh_token_invalidated" | "refresh_token_reused"
    )
}

fn http() -> Result<Client> {
    // a redirect could carry a token to another place
    Ok(Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(8)).timeout(Duration::from_secs(20)).build()?)
}

fn bearer(token: &str) -> Result<HeaderValue> {
    let mut v = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| anyhow!("凭据含有无效字符"))?;
    v.set_sensitive(true);
    Ok(v)
}

pub struct Plan {
    http: Client,
    store: Store,
    /// Where a new token comes from; another place only in tests.
    renew_at: String,
    saved: Mutex<Saved>,
    /// Held while a new token is fetched; when that was tried last.
    renewing: tokio::sync::Mutex<Option<Instant>>,
    /// Why no more requests are sent.
    stop: Mutex<Option<String>>,
    /// The server did not want to hear about a faster tier.
    plain: AtomicBool,
}

impl Plan {
    /// The sign-in that is there already. Does not go online.
    pub fn open() -> Result<Arc<Self>> {
        let store = Store::usual()?;
        let saved = store.load()?.filter(|s| !s.refresh.is_empty()).with_context(|| format!("未登录 ChatGPT，{LOGIN}"))?;
        if !saved.scopes.iter().any(|s| s == DIRECT) {
            bail!("登录时未授权使用订阅，{LOGIN} 并在网页上同意");
        }
        Self::with(store, saved)
    }

    fn with(store: Store, saved: Saved) -> Result<Arc<Self>> {
        let (renewing, stop) = (tokio::sync::Mutex::new(None), Mutex::new(None));
        Ok(Arc::new(Self { http: http()?, renew_at: TOKEN.into(), store, saved: Mutex::new(saved), renewing, stop, plain: AtomicBool::new(false) }))
    }

    /// The header for the next request. Renews the token early and in the background, so that no request has to wait for it.
    pub async fn bearer(self: &Arc<Self>) -> Result<HeaderValue> {
        let (left, from) = {
            let s = self.saved.lock().unwrap();
            (s.left(), s.renew_from)
        };
        if left < LAST {
            self.renew("").await?;
        } else if left < SOON && now() >= from {
            let me = self.clone();
            tokio::spawn(async move {
                // the old token still works, and the next request tries again
                let _ = me.renew_quietly().await;
            });
        }
        bearer(&self.saved.lock().unwrap().access)
    }

    async fn renew_quietly(&self) -> Result<()> {
        let Ok(mut last) = self.renewing.try_lock() else { return Ok(()) };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return Ok(());
        }
        *last = Some(Instant::now());
        self.fetch("", SOON).await
    }

    /// `bad`: a token the server has refused, however long it should still be valid.
    async fn renew(&self, bad: &str) -> Result<()> {
        let mut last = self.renewing.lock().await;
        *last = Some(Instant::now());
        self.fetch(bad, LAST).await
    }

    /// `enough`: with more seconds than this left there is nothing to do.
    async fn fetch(&self, bad: &str, enough: i64) -> Result<()> {
        let good = |s: &Saved| s.left() >= enough && s.access != bad;
        if good(&self.saved.lock().unwrap()) {
            return Ok(()); // somebody was faster
        }
        let _alone = self.store.lock().await?;
        let mut s = self.store.load()?.with_context(|| format!("登录信息不存在，{LOGIN}"))?;
        if !good(&s) {
            if s.refresh.is_empty() {
                bail!("已退出登录，{LOGIN}");
            }
            let form = [("grant_type", "refresh_token"), ("client_id", &s.client), ("refresh_token", &s.refresh), ("resource", RESOURCE)];
            let (st, v) = post(&self.http, &self.renew_at, &form).await?;
            if !st.is_success() {
                let t = trouble(&v);
                if signed_out(&t.code) {
                    s.sign_out();
                    self.store.save(&s)?;
                    *self.saved.lock().unwrap() = s;
                    let why = format!("ChatGPT 登录已失效（{}），{LOGIN}", t.code);
                    self.halt(why.clone());
                    bail!(why);
                }
                bail!("凭据续期失败：HTTP {st} {}", t.code);
            }
            s.take(&v)?;
            // saved before anything else can go wrong: the old one is used up
            self.store.save(&s)?;
        }
        *self.saved.lock().unwrap() = s;
        Ok(())
    }

    fn halt(&self, why: String) {
        self.stop.lock().unwrap().get_or_insert(why);
    }

    /// Why no more requests are sent, if so.
    pub fn stopped(&self) -> Option<String> {
        self.stop.lock().unwrap().clone()
    }

    /// The user starts anew, perhaps after changing a limit.
    pub fn go(&self) {
        *self.stop.lock().unwrap() = None;
    }

    /// The same request in the form the plan takes: no plain text as input, functions only in a group, `priority` for the fast tier.
    /// Err: nothing more is to be sent, and why.
    pub fn fit(&self, body: &mut Value) -> Result<()> {
        if let Some(why) = self.stopped() {
            bail!(why);
        }
        let b = body.as_object_mut().context("请求格式错误")?;
        if let Some(text) = b["input"].as_str() {
            b["input"] = json!([{"role": "user", "content": text}]);
        }
        let all = b["tools"].take();
        b["tools"] = json!([{"type": "namespace", "name": "pc", "description": "Everything you can do on the user's PC.", "tools": all}]);
        let fast = b.remove("service_tier").is_some_and(|t| t == "fast" || t == "priority");
        if fast && !self.plain.load(Relaxed) {
            b.insert("service_tier".into(), json!("priority"));
        }
        Ok(())
    }

    /// The server did not take this token. Get another one.
    pub async fn renew_refused(&self, used: &HeaderValue) -> Result<()> {
        self.renew(used.to_str().unwrap_or("").trim_start_matches("Bearer ")).await
    }

    /// An error that came on an open connection. Err if nothing more should be sent.
    pub fn told(&self, error: &Value) -> Result<()> {
        let t = trouble(error);
        if t.param.contains("service_tier") {
            self.plain.store(true, Relaxed);
        }
        self.hear(&t.code)
    }

    /// The server refused a request. Ok(true): it was put right, send it again. Err: what to tell the user.
    pub async fn refused(&self, status: StatusCode, answer: &str, body: &mut Value, used: &HeaderValue, renewed: &mut bool) -> Result<bool> {
        let t = trouble(&serde_json::from_str(answer).unwrap_or(Value::Null));
        self.hear(&t.code)?;
        if status == StatusCode::BAD_REQUEST && t.param.contains("service_tier") {
            self.plain.store(true, Relaxed);
            return Ok(body.as_object_mut().is_some_and(|b| b.remove("service_tier").is_some()));
        }
        if status == StatusCode::UNAUTHORIZED {
            if std::mem::replace(renewed, true) {
                let why = format!("ChatGPT 登录被拒绝（{}），{LOGIN}", if t.code.is_empty() { "401" } else { &t.code });
                self.halt(why.clone());
                bail!(why);
            }
            self.renew_refused(used).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// An error code from the server. Err if nothing more should be sent.
    fn hear(&self, code: &str) -> Result<()> {
        let Some(why) = final_word(code) else { return Ok(()) };
        self.halt(why.clone());
        bail!(why)
    }

    /// Names of the models this account may use, as (id, name for people).
    pub async fn models(self: &Arc<Self>) -> Result<Vec<(String, String)>> {
        let resp = self.http.get(MODELS).header(AUTHORIZATION, self.bearer().await?).send().await.context("无法获取模型列表")?;
        let st = resp.status();
        let v: Value = serde_json::from_str(&resp.text().await.unwrap_or_default()).unwrap_or(Value::Null);
        if !st.is_success() {
            let t = trouble(&v);
            bail!("无法获取模型列表：HTTP {st} {} {}", t.code, self.redact(&t.text));
        }
        listed(&v)
    }

    pub fn redact(&self, s: &str) -> String {
        let s = s.replace(&*format!("Bearer {}", self.saved.lock().unwrap().access), "[token]");
        regex::Regex::new(r"eyJ[A-Za-z0-9_\-.]{16,}").unwrap().replace_all(&s, "[token]").into_owned()
    }
}

fn listed(v: &Value) -> Result<Vec<(String, String)>> {
    let all = v["models"].as_array().context("模型列表格式未知")?;
    let shown = all.iter().filter(|m| m["visibility"] == "list");
    Ok(shown.filter_map(|m| Some((m["slug"].as_str()?.into(), m["display_name"].as_str().unwrap_or("").into()))).collect())
}

async fn post(http: &Client, url: &str, form: &[(&str, &str)]) -> Result<(StatusCode, Value)> {
    let body = Url::parse_with_params("http://x/", form)?.query().unwrap_or("").to_string();
    let r = http.post(url).header("content-type", "application/x-www-form-urlencoded").header("accept", "application/json").body(body).send();
    // the error of a request may name its address, never its body
    let r = r.await.context("无法连接登录服务")?;
    let st = r.status();
    Ok((st, serde_json::from_str(&r.text().await.unwrap_or_default()).unwrap_or(Value::Null)))
}

// ---- signing in ----

/// Fresh for every attempt, so that an answer from the browser fits only the question asked just now.
struct Attempt {
    state: String,
    nonce: String,
    verifier: String,
}

impl Attempt {
    fn new() -> Self {
        let r = || B64.encode(wincrypt::random::<32>());
        Self { state: r(), nonce: r(), verifier: r() }
    }

    fn url(&self, s: &Saved, redirect: &str) -> Result<Url> {
        let challenge = B64.encode(wincrypt::sha256(self.verifier.as_bytes()));
        let new = s.client.is_empty();
        let mut q = vec![
            ("client_id", if new { NEWCOMER } else { &s.client }),
            ("response_type", "code"),
            ("redirect_uri", redirect),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("state", &self.state),
            ("nonce", &self.nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
            ("ext_agent_host_id", &s.host),
        ];
        if new {
            q.push(("agent_name_hint", APP));
        } else if !s.scopes.iter().any(|x| x == DIRECT) {
            // the plan was not allowed last time, so ask again
            q.push(("prompt", "consent"));
        }
        Ok(Url::parse_with_params(AUTHORIZE, &q)?)
    }
}

/// What the browser brought back.
#[derive(Debug, PartialEq)]
enum Back {
    /// Not meant for us, or not from this attempt.
    No(&'static str),
    Failed(String),
    Code { code: String, client: String },
}

fn come_back(head: &str, port: u16, state: &str, client: &str) -> Back {
    let host = format!("127.0.0.1:{port}");
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let named = lines.filter_map(|l| l.split_once(':')).any(|(k, v)| k.eq_ignore_ascii_case("host") && v.trim() == host);
    let Ok(url) = Url::parse(&format!("http://{host}{target}")) else { return Back::No("无效的请求") };
    if method != "GET" || !named || !target.starts_with('/') || url.path() != BACK {
        return Back::No("此地址只接收登录结果");
    }
    let all = |k: &str| url.query_pairs().filter(|(n, _)| n == k).map(|(_, v)| v.into_owned()).collect::<Vec<_>>();
    let one = |k: &str| all(k).pop().filter(|_| all(k).len() == 1).unwrap_or_default();
    if one("state") != state {
        return Back::No("不是本次登录的结果");
    }
    if !all("iss").is_empty() && one("iss") != ISSUER {
        return Back::Failed("登录结果的来源不符".into());
    }
    if let Some(e) = all("error").pop() {
        let e: String = e.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(60).collect();
        return Back::Failed(if e == "access_denied" { "授权被拒绝".into() } else { format!("登录失败：{e}") });
    }
    let (code, given) = (one("code"), one("client_id"));
    let id = if given.is_empty() { client.to_string() } else { given };
    let plain = !id.is_empty() && id.len() <= 200 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if code.is_empty() || !plain || id == NEWCOMER || !client.is_empty() && client != id {
        return Back::Failed("登录结果不完整".into());
    }
    Back::Code { code, client: id }
}

async fn answer(mut c: TcpStream, port: u16, state: &str, client: &str) -> Back {
    let mut buf = vec![];
    let read = async {
        while buf.len() < 16_384 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            if c.read_buf(&mut buf).await.unwrap_or(0) == 0 {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
    let back = come_back(&String::from_utf8_lossy(&buf), port, state, client);
    let (status, say) = match &back {
        Back::No(why) => ("404 Not Found", *why),
        Back::Failed(why) => ("200 OK", why.as_str()),
        Back::Code { .. } => ("200 OK", "登录成功，可以关闭此页面。"),
    };
    // the code is taken out of the address bar, and so out of the browser's history
    let script = "history.replaceState(null,'','/')";
    let hash = base64::engine::general_purpose::STANDARD.encode(wincrypt::sha256(script.as_bytes()));
    let page = format!("<!doctype html><meta charset=utf-8><title>{APP}</title><body style='font:18px system-ui;margin:18vh auto;max-width:32rem'>{say}<script>{script}</script>");
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'sha256-{hash}'\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let _ = c.write_all((head + &page).as_bytes()).await;
    let _ = c.shutdown().await;
    back
}

/// Wait for the browser. It may open more connections than it needs, so each is served by itself.
async fn wait_for_browser(listener: TcpListener, state: String, client: String) -> Result<(String, String)> {
    let port = listener.local_addr()?.port();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    loop {
        tokio::select! {
            c = listener.accept() => {
                let Ok((c, _)) = c else { continue };
                let (tx, state, client) = (tx.clone(), state.clone(), client.clone());
                tokio::spawn(async move { drop(tx.send(answer(c, port, &state, &client).await)) });
            }
            Some(b) = rx.recv() => match b {
                Back::No(_) => {}
                Back::Failed(why) => bail!(why),
                Back::Code { code, client } => return Ok((code, client)),
            }
        }
    }
}

/// Who signed in: checks the signature and that the token was made for us, just now, by OpenAI.
fn identity(token: &str, keys: &Value, client: &str, nonce: &str, now: i64) -> Result<Value> {
    let parts: Vec<&str> = token.split('.').collect();
    let [head, body, sig] = parts[..] else { bail!("格式错误") };
    let part = |s: &str| anyhow::Ok(serde_json::from_slice::<Value>(&B64.decode(s)?)?);
    let (h, v) = (part(head)?, part(body)?);
    if h["alg"] != "RS256" {
        bail!("签名算法不符");
    }
    let key = keys["keys"].as_array().into_iter().flatten().find(|k| k["kid"] == h["kid"] && k["kty"] == "RSA").context("没有对应的公钥")?;
    let n = |k: &str| B64.decode(key[k].as_str().unwrap_or(""));
    if !wincrypt::rs256(&n("n")?, &n("e")?, format!("{head}.{body}").as_bytes(), &B64.decode(sig)?) {
        bail!("签名无效");
    }
    let ours = match &v["aud"] {
        Value::Array(a) => a.iter().any(|x| x == client) && (a.len() == 1 || v["azp"] == client),
        a => a == client,
    };
    if v["iss"] != ISSUER || !ours || !v["azp"].is_null() && v["azp"] != client {
        bail!("受众不符");
    }
    if v["nonce"] != nonce || v["exp"].as_i64().is_none_or(|t| t + 5 < now) || v["iat"].as_i64().is_none_or(|t| t - 300 > now) {
        bail!("不是本次登录的结果");
    }
    if v["sub"].as_str().is_none_or(str::is_empty) {
        bail!("缺少账号");
    }
    Ok(v)
}

fn uuid() -> String {
    let mut b = wincrypt::random::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Sign in with the user's browser. `fresh`: another account, registered anew.
pub async fn login(fresh: bool) -> Result<Arc<Plan>> {
    let store = Store::usual()?;
    let mut s = store.load()?.unwrap_or_default();
    if s.host.is_empty() {
        s.host = format!("urn:uuid:{}", uuid());
    }
    store.save(&s)?;
    if fresh {
        s = Saved { host: s.host, ..Default::default() };
    }
    let (http, attempt) = (http()?, Attempt::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.context("无法监听本地端口")?;
    let redirect = format!("http://127.0.0.1:{}{BACK}", listener.local_addr()?.port());
    let url = attempt.url(&s, &redirect)?;
    // OpenAI's terms ask for this before the first data are handled
    println!("登录后，对话文字和屏幕截图会从本机直接发送给 OpenAI，计入你的 ChatGPT 订阅。{APP} 没有服务器，只在本机加密保存登录凭据和账号邮箱；{APP} logout 退出登录。隐私说明见 README。");
    println!("在浏览器中登录 ChatGPT，并授权 {APP} 使用订阅。浏览器没有自动打开时，手动访问：\n{url}\n");
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url.as_str()]).spawn();
    let wait = wait_for_browser(listener, attempt.state.clone(), s.client.clone());
    let (code, client) = tokio::time::timeout(Duration::from_secs(900), wait).await.context("等待登录超时")??;

    let _alone = store.lock().await?;
    if s.client.is_empty() {
        // kept even if the rest fails, so that the next try does not register another program
        s.client = client;
        store.save(&s)?;
    }
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", &s.client),
        ("code", &code),
        ("code_verifier", &attempt.verifier),
        ("redirect_uri", &redirect),
        ("resource", RESOURCE),
    ];
    let (st, v) = post(&http, TOKEN, &form).await?;
    if !st.is_success() {
        bail!("换取凭据失败：HTTP {st} {}", trouble(&v).code);
    }
    let keys: Value = serde_json::from_str(&http.get(KEYS).send().await.context("无法获取登录服务的公钥")?.text().await?).context("公钥格式未知")?;
    let who = identity(v["id_token"].as_str().unwrap_or(""), &keys, &s.client, &attempt.nonce, now()).context("登录结果校验失败")?;
    let subject = who["sub"].as_str().unwrap_or("");
    if !s.subject.is_empty() && s.subject != subject {
        bail!("登录的是另一个账号，原登录保持不变。更换账号请运行 {APP} login --new");
    }
    (s.subject, s.email) = (subject.into(), who["email"].as_str().unwrap_or("").into());
    s.scopes.clear();
    let taken = s.take(&v);
    store.save(&s)?;
    if !s.scopes.iter().any(|x| x == DIRECT) {
        bail!("未授权使用订阅，{LOGIN} 并在网页上同意");
    }
    taken?;
    println!("已登录：{}", if s.email.is_empty() { "ChatGPT" } else { &s.email });
    Plan::with(store, s)
}

/// End the sign-in here and at OpenAI.
pub async fn logout() -> Result<()> {
    let store = Store::usual()?;
    let _alone = store.lock().await?;
    let Some(mut s) = store.load()?.filter(|s| !s.refresh.is_empty()) else {
        println!("未登录");
        return Ok(());
    };
    let form = [("token", s.refresh.as_str()), ("token_type_hint", "refresh_token"), ("client_id", s.client.as_str())];
    let told = matches!(post(&http()?, REVOKE, &form).await, Ok((st, _)) if st.is_success());
    s.sign_out();
    store.save(&s)?;
    println!("已退出，本机凭据已删除。");
    if !told {
        println!("OpenAI 未确认撤销，可在 ChatGPT 设置中移除 {APP}。");
    }
    Ok(())
}

/// One line for `check`; does not go online.
pub fn status() -> String {
    match Plan::open() {
        Ok(_) => "已登录".into(),
        Err(e) => format!("{e:#}"),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small web server on this machine. `f` gets each request (head and body) and says what to answer.
    pub async fn server(f: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let f = Arc::new(f);
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let f = f.clone();
                tokio::spawn(async move {
                    let mut b = vec![];
                    loop {
                        let t = String::from_utf8_lossy(&b).into_owned();
                        if let Some((head, body)) = t.split_once("\r\n\r\n") {
                            let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse::<usize>().ok());
                            if body.len() >= len.unwrap_or(0) {
                                let (st, a) = f(&t);
                                let r = format!("HTTP/1.1 {st} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{a}", a.len());
                                let _ = c.write_all(r.as_bytes()).await;
                                let _ = c.shutdown().await;
                                return;
                            }
                        }
                        if c.read_buf(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    /// A sign-in with this many seconds left, kept in a folder of its own.
    pub fn signed_in(name: &str, left: i64, renew_at: &str) -> (Arc<Plan>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sayhand-plan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Saved { client: "oaiapp_1".into(), access: "old".into(), refresh: "r1".into(), until: now() + left, scopes: vec![DIRECT.into()], ..Default::default() };
        let store = Store(dir.join("chatgpt.dat"));
        store.save(&s).unwrap();
        (again(&dir, renew_at), dir)
    }

    /// A second program with the same sign-in.
    fn again(dir: &std::path::Path, renew_at: &str) -> Arc<Plan> {
        let store = Store(dir.join("chatgpt.dat"));
        let s = store.load().unwrap().unwrap();
        let mut p = Plan::with(store, s).unwrap();
        Arc::get_mut(&mut p).unwrap().renew_at = renew_at.into();
        p
    }

    fn token(p: &Plan) -> String {
        p.saved.lock().unwrap().access.clone()
    }

    #[tokio::test]
    async fn two_programs_share_one_renewal() {
        let asked = Arc::new(Mutex::new(vec![]));
        let a = asked.clone();
        let url = server(move |r| {
            a.lock().unwrap().push(r.split_once("\r\n\r\n").unwrap().1.to_string());
            std::thread::sleep(Duration::from_millis(100));
            (200, json!({"access_token": "new", "refresh_token": "r2", "token_type": "Bearer", "expires_in": 3600}).to_string())
        })
        .await;
        let (p, dir) = signed_in("share", 5, &url);
        let q = again(&dir, &url);
        let (x, y, z) = tokio::join!(p.bearer(), q.bearer(), p.bearer());
        assert!([x, y, z].into_iter().all(|h| h.unwrap() == "Bearer new"));
        assert_eq!(asked.lock().unwrap().len(), 1, "a refresh token works only once");
        assert!(asked.lock().unwrap()[0].contains("grant_type=refresh_token&client_id=oaiapp_1&refresh_token=r1&resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
        let s = p.store.load().unwrap().unwrap();
        assert_eq!((s.access.as_str(), s.refresh.as_str(), s.scopes[0].as_str()), ("new", "r2", DIRECT));
        let raw = std::fs::read(&p.store.0).unwrap();
        assert!(!raw.windows(4).any(|w| w == b"open"), "nothing readable in the file");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_token_that_ends_soon_is_renewed_without_waiting() {
        let url = server(|_| {
            std::thread::sleep(Duration::from_millis(300));
            (200, json!({"access_token": "new", "refresh_token": "r2", "token_type": "Bearer", "expires_in": 3600}).to_string())
        })
        .await;
        let (p, dir) = signed_in("soon", 300, &url);
        let t = Instant::now();
        assert_eq!(p.bearer().await.unwrap(), "Bearer old");
        assert!(t.elapsed() < Duration::from_millis(200));
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if token(&p) == "new" {
                break;
            }
        }
        assert_eq!(p.bearer().await.unwrap(), "Bearer new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_dead_sign_in_is_forgotten_but_a_failing_server_is_not_held_against_it() {
        let url = server(|_| (503, "busy".into())).await;
        let (p, dir) = signed_in("dead", 5, &url);
        assert!(p.bearer().await.is_err());
        assert_eq!(p.store.load().unwrap().unwrap().refresh, "r1", "kept for later");
        assert!(p.stopped().is_none());
        let url = server(|_| (400, json!({"error": "refresh_token_reused"}).to_string())).await;
        let p = again(&dir, &url);
        assert!(p.bearer().await.is_err());
        assert!(p.stopped().unwrap().contains("login"));
        let s = p.store.load().unwrap().unwrap();
        assert_eq!((s.refresh.as_str(), s.client.as_str()), ("", "oaiapp_1"), "the registration stays");
        std::fs::remove_dir_all(dir).unwrap();
    }

    const JWT: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6WyJvYWlhcHBfMSJdLCJzdWIiOiJ1c2VyLTEiLCJlbWFpbCI6ImFAZXhhbXBsZS5jb20iLCJub25jZSI6Im4xIiwiaWF0IjoxMDAwMDAwLCJleHAiOjEwMDM2MDB9.S4Geg4ei8fH9-X_E9eDpsaKWrsYfMdB273I2Y0ZZbzbGoyBaBFu9hef6Rmkwd_jIoi4vM1UzFasop527dnD1ZQKpRFVpfy-NuPgRWmMTsSnzNWfCAML3noIl7cGopeVnlYZoudzcRfd37XeP5rS2-RRwXJq_bxlgILJhWdkuqPRTWBUDx7q5va785jG4sg5ovgavPRS9jn2zVwkrdWKTwwcZNoYlh6-HAR3myhQ8tQzVJ2ZY8t4ARj-csX1EHjCHeYYRehs3kBHa66leNB-PzfM_sKSAMlDF9LwSFAfKJuXeVF52a7OBafW0c2xP8C2PpbXDHU3XxN-XU5nP4YSOog";
    const N: &str = "t4NqILb41XP8uaJEUyzbdHjETi6bfKcOJreXHcF1RczzI9U1Wsn1AjJXu7b26ciUSvdFMt-yVuNYuvylQuyZKURDzb80_lA98kGvIVuAJ3K5PblOu8mAjg8LB8XJ0i5bqg6iXsQSAnw-w7yBCFdSd1ydgdF63hyjtN5TidjcgVgNl_xFWiz7fXE-t_bxqmmMCzOVXhb2bds_QwQR2g8vAX3qn6YzFCNxU0u-eUgwkcMlp2IwnFVXSt6eg0qjKHFFBEy_yx-zSLMzRdLnSBAL6dlF9mXoD8_xTQSXw2IH6HM16KSqLaPuRV-mI12v3vgXTe0jfTTh4kE0SBzfI5WoRw";

    #[test]
    fn only_a_signed_identity_from_this_attempt_counts() {
        let keys = json!({"keys": [{"kid": "other", "kty": "RSA", "n": "AQAB", "e": "AQAB"}, {"kid": "k1", "kty": "RSA", "alg": "RS256", "n": N, "e": "AQAB"}]});
        let ok = |t: &str, client: &str, nonce: &str, now: i64| identity(t, &keys, client, nonce, now);
        assert_eq!(ok(JWT, "oaiapp_1", "n1", 1000010).unwrap()["sub"], "user-1");
        assert!(ok(JWT, "oaiapp_2", "n1", 1000010).is_err(), "made for another program");
        assert!(ok(JWT, "oaiapp_1", "n2", 1000010).is_err(), "from another attempt");
        assert!(ok(JWT, "oaiapp_1", "n1", 1009999).is_err(), "too old");
        let parts: Vec<&str> = JWT.split('.').collect();
        let forged = B64.encode(String::from_utf8(B64.decode(parts[1]).unwrap()).unwrap().replace("user-1", "user-2"));
        assert!(ok(&format!("{}.{forged}.{}", parts[0], parts[2]), "oaiapp_1", "n1", 1000010).is_err(), "changed after signing");
        let none = B64.encode(r#"{"alg":"none","kid":"k1"}"#);
        assert!(ok(&format!("{none}.{}.", parts[1]), "oaiapp_1", "n1", 1000010).is_err(), "not signed at all");
        assert!(identity(JWT, &json!({"keys": []}), "oaiapp_1", "n1", 1000010).is_err());
    }

    #[test]
    fn the_browser_is_sent_with_what_the_guide_asks_for() {
        let a = Attempt { state: "s".into(), nonce: "n".into(), verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into() };
        let q = |s: &Saved| a.url(s, "http://127.0.0.1:5000/auth/callback").unwrap().query_pairs().into_owned().collect::<std::collections::HashMap<_, _>>();
        let mut s = Saved { host: format!("urn:uuid:{}", uuid()), ..Default::default() };
        let first = q(&s);
        // the example from RFC 7636
        assert_eq!(first["code_challenge"], "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!((first["client_id"].as_str(), first["agent_name_hint"].as_str()), (NEWCOMER, APP));
        assert_eq!((first["ext_agent_host_id"].as_str(), first["redirect_uri"].as_str()), (s.host.as_str(), "http://127.0.0.1:5000/auth/callback"));
        assert!(first["scope"].contains(DIRECT) && !APP.to_lowercase().contains("openai"));
        s.client = "oaiapp_1".into();
        let second = q(&s);
        assert!(second["client_id"] == "oaiapp_1" && !second.contains_key("agent_name_hint") && second["prompt"] == "consent");
        s.scopes = vec![DIRECT.into()];
        assert!(!q(&s).contains_key("prompt"));
        assert!(uuid().len() == 36 && uuid().as_bytes()[14] == b'4' && uuid() != uuid());
    }

    #[test]
    fn only_the_right_answer_from_the_browser_is_taken() {
        let at = |target: &str, host: &str| format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let good = "/auth/callback?code=c1&state=s1&client_id=oaiapp_1&scope=openid";
        let here = "127.0.0.1:5000";
        let back = |target: &str, client: &str| come_back(&at(target, here), 5000, "s1", client);
        let code = |id: &str| Back::Code { code: "c1".into(), client: id.into() };
        assert_eq!(back(good, ""), code("oaiapp_1"));
        assert_eq!(back("/auth/callback?code=c1&state=s1", "oaiapp_9"), code("oaiapp_9"), "a known program is not told its id again");
        assert!(matches!(back(good, "oaiapp_9"), Back::Failed(_)), "another program's id");
        assert!(matches!(back("/auth/callback?code=c1&state=s1", ""), Back::Failed(_)), "no id at the first sign-in");
        assert!(matches!(back("/auth/callback?code=c1&state=s1&client_id=dynamic_agent_client", ""), Back::Failed(_)));
        assert!(matches!(back("/auth/callback?code=c1&state=s2&client_id=oaiapp_1", ""), Back::No(_)), "another attempt");
        assert!(matches!(back("/auth/callback?code=c1&state=s1&state=s2&client_id=oaiapp_1", ""), Back::No(_)));
        assert!(matches!(back("/favicon.ico", ""), Back::No(_)));
        assert!(matches!(come_back(&at(good, "evil.example"), 5000, "s1", ""), Back::No(_)), "asked for under another name");
        assert_eq!(back("/auth/callback?error=access_denied&state=s1", ""), Back::Failed("授权被拒绝".into()));
        assert!(matches!(come_back("", 5000, "s1", ""), Back::No(_)));
    }

    #[tokio::test]
    async fn an_idle_connection_does_not_keep_the_real_answer_waiting() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let wait = tokio::spawn(wait_for_browser(l, "s1".into(), String::new()));
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let ask = |path: &str| reqwest::get(format!("http://127.0.0.1:{port}{path}"));
        assert_eq!(ask("/favicon.ico").await.unwrap().status(), 404);
        let page = ask("/auth/callback?code=c1&state=s1&client_id=oaiapp_1").await.unwrap().text().await.unwrap();
        assert!(page.contains("登录成功") && !page.contains("c1"));
        assert_eq!(wait.await.unwrap().unwrap(), ("c1".into(), "oaiapp_1".into()));
    }

    #[test]
    fn answers_of_the_server_are_understood_in_every_shape() {
        let c = |v: Value| trouble(&v).code;
        assert_eq!(c(json!({"error": {"code": "a", "type": "b"}})), "a");
        assert_eq!(c(json!({"error": "invalid_grant", "error_description": "x"})), "invalid_grant");
        assert_eq!(trouble(&json!({"detail": "no route"})).text, "no route");
        assert_eq!(c(Value::Null), "");
        let m = json!({"models": [{"slug": "gpt-6.1-terra", "display_name": "Terra", "visibility": "list"}, {"slug": "x", "display_name": "X", "visibility": "hide"}]});
        assert_eq!(listed(&m).unwrap(), [("gpt-6.1-terra".to_string(), "Terra".to_string())]);
        assert!(listed(&json!({"data": []})).is_err());
    }

    #[test]
    fn incomplete_answers_change_nothing() {
        let mut s = Saved { access: "a".into(), refresh: "r".into(), ..Default::default() };
        assert!(s.take(&json!({"access_token": "b", "token_type": "Bearer", "expires_in": 3600})).is_err());
        assert_eq!((s.access.as_str(), s.refresh.as_str()), ("a", "r"));
        let at = "2026-12-22T10:00:00Z";
        s.take(&json!({"access_token": "b", "refresh_token": "q", "token_type": "bearer", "expires_in": 3600, "earliest_refresh_at": at})).unwrap();
        assert_eq!(s.renew_from, chrono::DateTime::parse_from_rfc3339(at).unwrap().timestamp());
        assert!(s.left() > 3590);
    }
}
