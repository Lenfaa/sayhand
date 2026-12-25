//! Every API call is written to costs.jsonl; spending stops at the configured limits, if there are any.
use crate::config::{Budget, Price};
use anyhow::Result;
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Live by the minute: only listening, and also watching. A session that watches costs at least 15 seconds.
pub const LIVE_PER_MIN: f64 = 0.05;
pub const WATCH_PER_MIN: f64 = 0.07;
pub const WATCH_LEAST_S: f64 = 15.0;

/// USD per 1M tokens, standard tier: input, cached input, cache write, output. None: the program does not know this model.
pub fn known(model: &str) -> Option<[f64; 4]> {
    known_at(model, Utc::now())
}

fn known_at(model: &str, now: DateTime<Utc>) -> Option<[f64; 4]> {
    Some(match model {
        m if m.contains("deepseek") => {
            let p = if m.contains("pro") { [0.66, 0.022, 0.66, 1.98] } else { [0.15, 0.003, 0.15, 0.6] };
            p.map(|v| if deepseek_is_busy(now) { 2.0 * v } else { v })
        }
        m if m.contains("terra") => [1.0, 0.05, 1.25, 5.0],
        m if m.contains("luna") => [0.1, 0.01, 0.125, 0.5],
        m if m.contains("sol") => [8.0, 0.4, 10.0, 40.0],
        _ => return None,
    })
}

/// DeepSeek takes twice as much from 01:00 to 04:00 and from 06:00 to 10:00 UTC on working days. On public holidays in China it does not,
/// which nobody here knows: then this says too much.
pub fn deepseek_is_busy(t: DateTime<Utc>) -> bool {
    t.weekday().num_days_from_monday() < 5 && matches!(t.hour(), 1..4 | 6..10)
}

/// What the user wrote down counts first. A model nobody knows the price of is counted as the dearest one.
fn price(model: &str, own: &Price) -> [f64; 4] {
    if own.input > 0.0 || own.output > 0.0 {
        return [own.input, own.cached, own.written, own.output];
    }
    known(model).unwrap_or([8.0, 0.4, 10.0, 40.0])
}

fn tier_factor(tier: &str) -> f64 {
    if matches!(tier, "fast" | "priority") { 2.0 } else { 1.0 }
}

pub fn token_cost(model: &str, own: &Price, tier: &str, usage: &Value) -> f64 {
    let n = |v: &Value| v.as_f64().unwrap_or(0.0);
    let d = &usage["input_tokens_details"];
    let (cached, write) = (n(&d["cached_tokens"]), n(&d["cache_write_tokens"]));
    let p = price(model, own);
    let plain = n(&usage["input_tokens"]) - cached - write;
    (plain * p[0] + cached * p[1] + write * p[2] + n(&usage["output_tokens"]) * p[3]) / 1e6 * tier_factor(tier)
}

/// About 3700 input tokens with a screenshot, 500 without; used until the real usage arrives.
pub fn estimate(model: &str, own: &Price, tier: &str, images: usize) -> f64 {
    let p = price(model, own);
    ((500.0 + 3200.0 * images as f64) * p[0] + 40.0 * p[3]) / 1e6 * tier_factor(tier)
}

/// What questions to the model are booked as.
const MODEL: &str = "model";

struct Inner {
    file: File,
    total: f64,
    today: f64,
    day: String,
    held: f64,
    run: f64,
    /// Of this run, by what it was for.
    by: HashMap<String, f64>,
    /// What this run's requests on the ChatGPT plan would have cost with an API key.
    worth: f64,
}

#[derive(Clone)]
pub struct Ledger {
    inner: Arc<Mutex<Inner>>,
    budget: Budget,
    price: Price,
    /// Requests to the model are paid by the ChatGPT plan.
    plan: bool,
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// From this size on the days that are over are summed up.
const LARGE: u64 = 1 << 20;

/// Replace the entries of each past day by one line with their sum. The totals the limits rely on stay the same. Left alone while another
/// process has the ledger open.
fn sum_up(path: &Path, today: &str) -> Result<()> {
    const SHARE_READ: u32 = 1;
    let mut text = String::new();
    let mut file = OpenOptions::new().read(true).share_mode(SHARE_READ).open(path)?;
    file.read_to_string(&mut text)?;
    let (mut days, mut rest) = (std::collections::BTreeMap::<String, (f64, u64)>::new(), String::new());
    for l in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        let day = v["at"].as_str().and_then(|a| a.get(..10)).unwrap_or("").to_string();
        if day.as_str() >= today {
            rest += l;
            rest.push('\n');
        } else {
            let d = days.entry(day).or_default();
            *d = (d.0 + v["usd"].as_f64().unwrap_or(0.0), d.1 + v["entries"].as_u64().unwrap_or(1));
        }
    }
    let sums: String = days.iter().map(|(day, (usd, n))| format!("{}\n", json!({"at": day, "kind": "day", "usd": usd, "entries": n}))).collect();
    let part = path.with_extension("part");
    std::fs::write(&part, sums + &rest)?;
    drop(file);
    // in one go: after a crash there is the old file or the new one
    Ok(std::fs::rename(&part, path)?)
}

impl Ledger {
    pub fn open(path: &Path, budget: Budget, price: Price) -> Result<Self> {
        let day = today();
        if path.metadata().is_ok_and(|m| m.len() > LARGE) {
            // it only takes more space if this does not work
            let _ = sum_up(path, &day);
        }
        let (mut total, mut spent_today) = (0.0, 0.0);
        if let Ok(s) = std::fs::read_to_string(path) {
            for v in s.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
                let usd = v["usd"].as_f64().unwrap_or(0.0);
                total += usd;
                if v["at"].as_str().is_some_and(|a| a.starts_with(&day)) {
                    spent_today += usd;
                }
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let inner = Inner { file, total, today: spent_today, day, held: 0.0, run: 0.0, by: HashMap::new(), worth: 0.0 };
        Ok(Self { inner: Arc::new(Mutex::new(inner)), budget, price, plan: false })
    }

    pub fn on_plan(mut self, plan: bool) -> Self {
        self.plan = plan;
        self
    }

    pub fn charge(&self, kind: &str, usd: f64, info: Value) {
        let mut i = self.inner.lock().unwrap();
        let day = today();
        if i.day != day {
            i.day = day;
            i.today = 0.0;
        }
        i.total += usd;
        i.today += usd;
        i.run += usd;
        i.worth += info["worth"].as_f64().unwrap_or(0.0);
        *i.by.entry(kind.into()).or_default() += usd;
        let at = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
        let _ = writeln!(i.file, "{}", json!({"at": at, "kind": kind, "usd": usd, "info": info}));
    }

    /// Reserve money for a request that is about to start. None means a limit is reached.
    pub fn hold(&self, model: &str, tier: &str, images: usize) -> Option<Hold> {
        let est = if self.plan { 0.0 } else { estimate(model, &self.price, tier, images) };
        let mut i = self.inner.lock().unwrap();
        let over = |limit: f64, spent: f64| limit > 0.0 && spent + i.held + est > limit;
        if over(self.budget.daily_usd, i.today) || over(self.budget.total_usd, i.total) {
            return None;
        }
        i.held += est;
        drop(i);
        Some(Hold { ledger: self.clone(), est, settled: false, kind: MODEL })
    }

    pub fn exhausted(&self) -> bool {
        let i = self.inner.lock().unwrap();
        let b = &self.budget;
        (b.daily_usd > 0.0 && i.today >= b.daily_usd) || (b.total_usd > 0.0 && i.total >= b.total_usd)
    }

    /// What the model has cost in this run.
    pub fn model(&self) -> f64 {
        self.inner.lock().unwrap().by.get(MODEL).copied().unwrap_or(0.0)
    }

    /// What the plan has paid for in this run, at API prices.
    pub fn worth(&self) -> f64 {
        self.inner.lock().unwrap().worth
    }

    /// (this run, today, whole ledger)
    pub fn spent(&self) -> (f64, f64, f64) {
        let i = self.inner.lock().unwrap();
        (i.run, i.today, i.total)
    }
}

/// Dropping an unsettled hold (request cancelled midway) books the estimate, so cancelled calls are never free.
pub struct Hold {
    ledger: Ledger,
    est: f64,
    settled: bool,
    kind: &'static str,
}

impl Hold {
    pub fn settle(mut self, usd: f64, info: Value) {
        self.settled = true;
        self.ledger.inner.lock().unwrap().held -= self.est;
        self.ledger.charge(self.kind, usd, info);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if !self.settled {
            self.ledger.inner.lock().unwrap().held -= self.est;
            self.ledger.charge(self.kind, self.est, json!({"cancelled": true, "estimated": true}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_formula() {
        let u = json!({"input_tokens": 3000, "output_tokens": 100,
            "input_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 0}});
        let std = token_cost("gpt-6.1-terra", &Price::default(), "default", &u);
        assert!((std - (2000.0 + 50.0 + 500.0) / 1e6).abs() < 1e-12);
        assert!((token_cost("gpt-6.1-terra", &Price::default(), "fast", &u) - 2.0 * std).abs() < 1e-12);
        let own = Price { input: 2.0, cached: 1.0, written: 0.0, output: 10.0 };
        assert!((token_cost("somebody-else", &own, "default", &u) - (4000.0 + 1000.0 + 1000.0) / 1e6).abs() < 1e-12);
        assert!(known("gpt-6.1-sol").is_some() && known("somebody-else").is_none());
    }

    #[test]
    fn deepseek_takes_twice_as_much_at_busy_times() {
        let at = |s: &str| known_at("deepseek-flash", s.parse().unwrap()).unwrap();
        assert_eq!(at("2026-12-24T00:59:59Z"), [0.15, 0.003, 0.15, 0.6]);
        assert_eq!(at("2026-12-24T01:00:00Z"), [0.3, 0.006, 0.3, 1.2]);
        assert_eq!(at("2026-12-24T09:59:59Z")[0], 0.3);
        assert_eq!((at("2026-12-24T05:00:00Z")[0], at("2026-12-26T02:00:00Z")[0]), (0.15, 0.15), "in between, and on a Saturday");
        assert_eq!(known_at("deepseek-v4-pro", "2026-12-24T12:00:00Z".parse().unwrap()).unwrap()[3], 1.98);
    }

    #[test]
    fn limit_counts_running_and_cancelled_requests() {
        let p = std::env::temp_dir().join(format!("sayhand-ledger-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let one = estimate("gpt-6.1-terra", &Price::default(), "fast", 1);
        let l = Ledger::open(&p, Budget { daily_usd: one * 2.5, total_usd: 0.0 }, Price::default()).unwrap();
        let a = l.hold("gpt-6.1-terra", "fast", 1).unwrap();
        let b = l.hold("gpt-6.1-terra", "fast", 1).unwrap();
        assert!(l.hold("gpt-6.1-terra", "fast", 1).is_none());
        a.settle(0.0, json!({}));
        drop(b);
        assert!((l.spent().0 - one).abs() < 1e-12);
        l.charge("transcribe", 1.0, json!({}));
        assert!((l.model() - one).abs() < 1e-12, "without what the listener cost");
        let again = Ledger::open(&p, Budget { daily_usd: one, total_usd: 0.0 }, Price::default()).unwrap();
        assert!(again.exhausted());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn requests_on_the_plan_cost_nothing_but_are_written_down() {
        let p = std::env::temp_dir().join(format!("sayhand-ledger-plan-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let l = Ledger::open(&p, Budget { daily_usd: 0.001, total_usd: 0.0 }, Price::default()).unwrap().on_plan(true);
        let (a, b) = (l.hold("gpt-6.1-terra", "fast", 1).unwrap(), l.hold("gpt-6.1-terra", "fast", 1).unwrap());
        a.settle(0.0, json!({"worth": 0.007}));
        drop(b);
        assert_eq!((l.spent().0, l.worth()), (0.0, 0.007));
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 2);
        // the speech model still costs money, and its limit still counts
        l.charge("listener", 0.05, json!({}));
        assert!(l.exhausted());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn past_days_are_summed_up_without_changing_the_totals() {
        let p = std::env::temp_dir().join(format!("sayhand-ledger-days-{}.jsonl", std::process::id()));
        let line = |at: &str, usd: f64| format!("{}\n", json!({"at": at, "kind": "model", "usd": usd, "info": {}}));
        let now = format!("{}T00:00:01.000", today());
        let text = [line("2026-01-01T10:00:00.000", 0.5), line("2026-01-01T11:00:00.000", 0.25), line("2026-01-02T10:00:00.000", 1.0), line(&now, 2.0)].concat();
        std::fs::write(&p, &text).unwrap();
        let open = || Ledger::open(&p, Budget::default(), Price::default()).unwrap();
        let l = open();
        assert!(sum_up(&p, &today()).is_err(), "somebody is writing to it");
        assert_eq!((l.spent(), std::fs::read_to_string(&p).unwrap()), ((0.0, 2.0, 3.75), text));
        drop(l);
        for _ in 0..2 {
            sum_up(&p, &today()).unwrap();
            assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 3);
            assert_eq!(open().spent(), (0.0, 2.0, 3.75));
        }
        assert!(std::fs::read_to_string(&p).unwrap().contains("\"entries\":2"));
        std::fs::remove_file(&p).unwrap();
    }
}
