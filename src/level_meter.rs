//! Shows what the microphone and the transcript are doing, and notices when speech gets lost on the way.
use crate::ui;
use std::time::{Duration, Instant};

/// Digital silence: a real microphone always has some noise, so this means muted, or a virtual device without a source.
pub const SILENT: f32 = 0.00005;
/// Live still understands speech this quiet (tested down to a peak of -43 dB); normal speech is far louder.
pub const VOICE: f32 = 0.005;
const FIRST_HINT: Duration = Duration::from_secs(6);
const NEXT_HINT: Duration = Duration::from_secs(30);
/// A caption line is finished after this much silence.
const CAPTION_GAP: Duration = Duration::from_millis(1000);

pub fn db(level: f32) -> i32 {
    (20.0 * level.max(1e-5).log10()).round() as i32
}

/// ASCII on purpose: block characters have different widths in Chinese consoles.
pub fn bar(level: f32) -> String {
    let n = ((db(level) + 72).clamp(0, 60) / 5) as usize;
    format!("[{}{}]", "#".repeat(n), "-".repeat(12 - n))
}

/// The bar with its value, so that a quiet room does not look like a broken display.
pub fn meter(level: f32) -> String {
    if level < SILENT { format!("{} 静音  ", bar(0.0)) } else { format!("{} {:>3} dB", bar(level), db(level)) }
}

#[derive(Debug, PartialEq)]
pub enum Hint {
    /// Nothing at all comes from the microphone.
    Silent,
    /// Something, but too quiet to be speech close to the microphone.
    Quiet,
    /// Loud enough, yet no words came back.
    Unheard,
    /// It worked before, and now there is not even noise.
    Muted,
}

pub struct Monitor {
    now: f32,
    pub loudest: f32,
    /// 40 ms pieces loud enough for speech since the last word.
    voiced: u32,
    /// Pieces of digital silence in a row, and whether that was mentioned already.
    zeros: u32,
    told: bool,
    words: bool,
    /// Nothing is judged before this moment plus the waiting time.
    since: Instant,
    hinted: bool,
    caption: String,
    caption_at: Instant,
    pub for_us: Option<bool>,
}

impl Monitor {
    pub fn new(now: Instant) -> Self {
        Self { now: 0.0, loudest: 0.0, voiced: 0, zeros: 0, told: false, words: false, since: now, hinted: false, caption: String::new(), caption_at: now, for_us: None }
    }

    /// Loudest sample of one 40 ms piece.
    pub fn level(&mut self, peak: f32) {
        self.now = peak.max(self.now * 0.8);
        self.loudest = self.loudest.max(peak);
        self.voiced += (peak >= VOICE) as u32;
        self.zeros = if peak < SILENT { self.zeros + 1 } else { 0 };
    }

    pub fn heard(&mut self, text: &str, now: Instant) {
        self.caption += text;
        (self.caption_at, self.since, self.words, self.hinted) = (now, now, true, false);
        (self.voiced, self.loudest, self.told) = (0, 0.0, false);
    }

    /// The finished caption, once the speaker has paused.
    pub fn caption(&mut self, now: Instant) -> Option<String> {
        if self.caption.is_empty() || now - self.caption_at < CAPTION_GAP {
            return None;
        }
        let ours = if self.for_us.take() == Some(false) { "（非指令）" } else { "" };
        let said = std::mem::take(&mut self.caption);
        let said = said.trim_start_matches(|c: char| !c.is_alphanumeric());
        (!said.is_empty()).then(|| format!("听到：{said}{ours}"))
    }

    pub fn live_line(&self, paused: bool) -> String {
        let said = if self.caption.is_empty() { String::new() } else { format!(" 听到：{}", ui::tail(&self.caption, 36)) };
        // the sinking bar must not hide that nothing arrives any more
        let level = if self.zeros > 10 { 0.0 } else { self.now };
        format!("{}音量 {}{said}", if paused { "‖ 已暂停  " } else { "" }, meter(level))
    }

    /// How loud it is now.
    pub fn volume(&self) -> String {
        meter(self.now)
    }

    /// At most one hint per waiting time, and none while words keep coming.
    pub fn hint(&mut self, now: Instant) -> Option<Hint> {
        if self.words && self.zeros >= 250 && !std::mem::replace(&mut self.told, true) {
            return Some(Hint::Muted);
        }
        if now - self.since < if self.hinted { NEXT_HINT } else { FIRST_HINT } {
            return None;
        }
        // once words got through, only a long stretch of loud sound without words is suspicious
        let hint = match self.loudest {
            _ if self.words => (self.voiced >= 250).then_some(Hint::Unheard),
            l if l < SILENT => Some(Hint::Silent),
            l if l < VOICE => Some(Hint::Quiet),
            _ => (self.voiced >= 50).then_some(Hint::Unheard),
        }?;
        (self.since, self.hinted, self.voiced) = (now, true, 0);
        Some(hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(level: f32, chunks: u32, secs: u64) -> Option<Hint> {
        let t = Instant::now();
        let mut m = Monitor::new(t);
        (0..chunks).for_each(|_| m.level(level));
        assert_eq!(m.hint(t + Duration::from_secs(3)), None, "too early");
        m.hint(t + Duration::from_secs(secs))
    }

    #[test]
    fn tells_silence_from_quiet_from_unheard() {
        assert_eq!(after(0.0, 150, 6), Some(Hint::Silent));
        assert_eq!(after(0.0, 0, 6), Some(Hint::Silent), "no data at all");
        assert_eq!(after(0.004, 150, 6), Some(Hint::Quiet));
        assert_eq!(after(0.2, 60, 6), Some(Hint::Unheard));
        assert_eq!(after(0.2, 10, 6), None, "a knock is not speech");
    }

    #[test]
    fn words_reset_everything() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = Monitor::new(t);
        (0..100).for_each(|_| m.level(0.3));
        m.heard("打开", t + s * 5);
        m.heard("记事本", t + s * 6);
        assert_eq!(m.hint(t + s * 7), None);
        assert_eq!(m.caption(t + s * 6), None);
        m.for_us = Some(false);
        assert_eq!(m.caption(t + s * 8).unwrap(), "听到：打开记事本（非指令）");
        assert_eq!(m.caption(t + s * 9), None);
        m.heard(" 。", t + s * 9);
        assert_eq!(m.caption(t + s * 11), None, "punctuation alone");
        assert_eq!(m.hint(t + s * 60), None, "quiet after words is normal");
        (0..250).for_each(|_| m.level(0.3));
        assert_eq!(m.hint(t + s * 61), Some(Hint::Unheard));
        (0..250).for_each(|_| m.level(0.3));
        assert_eq!(m.hint(t + s * 71), None, "not again so soon");
    }

    #[test]
    fn notices_the_mute_button_once() {
        let t = Instant::now();
        let mut m = Monitor::new(t);
        m.level(0.1);
        m.heard("你好", t);
        (0..249).for_each(|_| m.level(0.0));
        assert_eq!(m.hint(t), None);
        assert!(m.live_line(true).starts_with("‖ 已暂停  音量 [------------] 静音"));
        m.level(0.0);
        assert_eq!((m.hint(t), m.hint(t)), (Some(Hint::Muted), None));
        m.level(0.1);
        assert!(m.live_line(false).starts_with("音量 [###"));
        (0..300).for_each(|_| m.level(0.0));
        assert_eq!(m.hint(t), None, "not again until words were heard");
        m.heard("好", t);
        assert_eq!(m.hint(t), Some(Hint::Muted));
    }

    #[test]
    fn bars() {
        assert_eq!(meter(0.0), "[------------] 静音  ");
        assert_eq!(meter(1.0), "[############]   0 dB");
        assert_eq!(meter(0.0028), "[####--------] -51 dB", "a quiet room is visible");
        assert_eq!((db(1.0), db(0.1), db(0.0)), (0, -20, -100));
    }
}
