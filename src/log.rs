//! One JSONL file per run. Speech and typed text are replaced by their length unless `log.text` is on. Old files are deleted by age and
//! by their total size; nothing but the files of this module is ever touched.
use crate::config;
use anyhow::Result;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// A run that lasts goes on in another file after this many bytes, so that its beginning can be deleted too.
const PART: u64 = 16 << 20;
/// How often a long run looks for old files again.
const TIDY: Duration = Duration::from_secs(6 * 3600);

struct Out {
    file: File,
    dir: PathBuf,
    /// The name without its ending.
    stem: String,
    part: u32,
    written: u64,
    /// The largest size of one file.
    most: u64,
    /// 0: no limit.
    keep_days: u64,
    max_total: u64,
    tidied: Instant,
}

#[derive(Clone)]
pub struct Log {
    out: Arc<Mutex<Out>>,
    t0: Instant,
    audio0: Arc<OnceLock<Instant>>,
    text: bool,
}

impl Out {
    fn name(&self) -> String {
        if self.part == 1 { format!("{}.jsonl", self.stem) } else { format!("{}.{}.jsonl", self.stem, self.part) }
    }

    fn write(&mut self, line: &str) {
        if self.written > 0 && self.written + line.len() as u64 > self.most {
            self.part += 1;
            match File::create(self.dir.join(self.name())) {
                Ok(f) => (self.file, self.written) = (f, 0),
                Err(_) => self.part -= 1,
            }
            self.tidy();
        } else if self.tidied.elapsed() > TIDY {
            self.tidy();
        }
        self.written += line.len() as u64;
        let _ = self.file.write_all(line.as_bytes());
    }

    /// In the background: the main loop writes the log, and must not wait for the disk.
    fn tidy(&mut self) {
        self.tidied = Instant::now();
        let (dir, days, most) = (self.dir.clone(), self.keep_days, self.max_total);
        if days > 0 || most > 0 {
            std::thread::spawn(move || tidy(&dir, days, most));
        }
    }
}

impl Log {
    /// Without any cleaning up.
    pub fn open(dir: &Path, text: bool) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let stem = format!("run-{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), std::process::id());
        let file = File::create(dir.join(format!("{stem}.jsonl")))?;
        let out = Out { file, dir: dir.into(), stem, part: 1, written: 0, most: PART, keep_days: 0, max_total: 0, tidied: Instant::now() };
        Ok(Self { out: Arc::new(Mutex::new(out)), t0: Instant::now(), audio0: Arc::default(), text })
    }

    /// As the settings say.
    pub fn start(cfg: &config::Log) -> Result<Self> {
        let log = Self::open(Path::new(&cfg.dir), cfg.text)?;
        let mut o = log.out.lock().unwrap();
        (o.keep_days, o.max_total) = (cfg.keep_days, cfg.max_total_mb << 20);
        if o.max_total > 0 {
            // the file that is being written never counts for more than a quarter
            o.most = PART.min(o.max_total / 4);
        }
        o.tidy();
        println!("日志：{}", o.dir.join(o.name()).display());
        drop(o);
        Ok(log)
    }

    pub fn audio_started(&self) {
        let _ = self.audio0.set(Instant::now());
    }

    pub fn since_audio(&self) -> Option<Duration> {
        self.audio0.get().map(|a| a.elapsed())
    }

    /// `t` is ms since start, `a` is ms since the first audio sample was sent.
    pub fn ev(&self, ev: &str, mut v: Value) {
        v["ev"] = ev.into();
        v["t"] = (self.t0.elapsed().as_millis() as u64).into();
        if let Some(a) = self.audio0.get() {
            v["a"] = (a.elapsed().as_millis() as u64).into();
        }
        self.out.lock().unwrap().write(&format!("{v}\n"));
    }

    pub fn private(&self, s: &str) -> Value {
        if self.text { json!(s) } else { json!({"chars": s.chars().count()}) }
    }

    /// A step with private text: the function's name is kept, so the log still says what kind of step it was.
    pub fn private_step(&self, s: &str) -> Value {
        if self.text {
            return json!(s);
        }
        json!({"name": s.split('(').next().unwrap_or(""), "chars": s.chars().count()})
    }
}

/// run-20261225-120000-4711.jsonl, or .2.jsonl and so on for what follows it.
fn is_run_log(name: &str) -> bool {
    let digits = |s: &str, n: usize| if n == 0 { !s.is_empty() } else { s.len() == n } && s.bytes().all(|b| b.is_ascii_digit());
    let Some((stem, part)) = name.strip_prefix("run-").and_then(|n| n.strip_suffix(".jsonl")).map(|n| n.split_once('.').unwrap_or((n, "1"))) else { return false };
    let s: Vec<&str> = stem.split('-').collect();
    s.len() == 3 && digits(s[0], 8) && digits(s[1], 6) && digits(s[2], 0) && digits(part, 0)
}

/// Some process has it open for writing.
fn in_use(path: &Path) -> bool {
    const SHARE_READ_AND_DELETE: u32 = 1 | 4;
    OpenOptions::new().read(true).share_mode(SHARE_READ_AND_DELETE).open(path).is_err()
}

/// Delete run logs older than `keep_days`, then the oldest until the rest is no larger than `max_total` bytes. 0: no limit.
pub fn tidy(dir: &Path, keep_days: u64, max_total: u64) {
    let Ok(all) = std::fs::read_dir(dir) else { return };
    let mut all: Vec<(SystemTime, u64, PathBuf)> = all
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()) && e.file_name().to_str().is_some_and(is_run_log))
        .filter_map(|e| e.metadata().ok().and_then(|m| Some((m.modified().ok()?, m.len(), e.path()))))
        .collect();
    all.sort();
    let mut total: u64 = all.iter().map(|f| f.1).sum();
    let oldest = SystemTime::now().checked_sub(Duration::from_secs(keep_days * 86_400)).filter(|_| keep_days > 0);
    for (at, size, path) in all {
        let (old, large) = (oldest.is_some_and(|o| at < o), max_total > 0 && total > max_total);
        if (old || large) && !in_use(&path) && std::fs::remove_file(&path).is_ok() {
            total -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sayhand-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A file of this size, last written so many days ago.
    fn file(dir: &Path, name: &str, size: usize, days: u64) {
        let p = dir.join(name);
        std::fs::write(&p, vec![b'x'; size]).unwrap();
        let at = SystemTime::now() - Duration::from_secs(days * 86_400 + 60);
        File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        n.sort();
        n
    }

    #[test]
    fn only_files_of_this_module_are_recognised() {
        for yes in ["run-20261225-120000-1.jsonl", "run-20261225-120000-4711.2.jsonl"] {
            assert!(is_run_log(yes), "{yes}");
        }
        for no in ["costs.jsonl", "run-1.jsonl", "run-20261225-120000-.jsonl", "run-20261225-120000-1.txt", "run-20261225-120000-1.a.jsonl", "my-run-20261225-120000-1.jsonl", "run-2026122x-120000-1.jsonl", "run-20261225-120000-1.jsonl.bak"] {
            assert!(!is_run_log(no), "{no}");
        }
    }

    #[test]
    fn old_logs_go_first_by_age_and_then_by_size() {
        let d = folder("tidy");
        for (n, days) in [(1, 30), (2, 20), (3, 5), (4, 3), (5, 1)] {
            file(&d, &format!("run-20261201-00000{n}-7.jsonl"), 1000, days);
        }
        file(&d, "costs.jsonl", 5000, 99);
        file(&d, "notes.txt", 5000, 99);
        std::fs::create_dir(d.join("run-20260101-000000-1.jsonl")).unwrap();
        tidy(&d, 0, 0);
        assert_eq!(names(&d).len(), 8, "no limits, nothing deleted");
        tidy(&d, 14, 0);
        assert_eq!(names(&d).len(), 6);
        tidy(&d, 14, 2500);
        let kept = ["costs.jsonl", "notes.txt", "run-20260101-000000-1.jsonl", "run-20261201-000004-7.jsonl", "run-20261201-000005-7.jsonl"];
        assert_eq!(names(&d), kept, "the newest stay, and so does everything that is no run log");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_log_that_is_being_written_stays() {
        let d = folder("busy");
        file(&d, "run-20261201-000001-7.jsonl", 1000, 30);
        let open = OpenOptions::new().append(true).open(d.join("run-20261201-000001-7.jsonl")).unwrap();
        tidy(&d, 14, 1);
        assert_eq!(names(&d).len(), 1);
        drop(open);
        tidy(&d, 14, 1);
        assert!(names(&d).is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_long_run_goes_on_in_another_file() {
        let d = folder("parts");
        let log = Log::open(&d, true).unwrap();
        log.out.lock().unwrap().most = 200;
        for i in 0..10 {
            log.ev("test", json!({"i": i, "text": "x".repeat(60)}));
        }
        let all = names(&d);
        assert!(all.len() > 2 && all.iter().all(|n| is_run_log(n)), "{all:?}");
        let text: String = all.iter().map(|n| std::fs::read_to_string(d.join(n)).unwrap()).collect();
        assert_eq!(text.lines().count(), 10, "nothing is lost in between");
        drop(log);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
