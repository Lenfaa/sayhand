//! Console output: ordinary lines, plus one live line at the bottom that ordinary lines never run into.
use std::io::{IsTerminal, Write};
use std::sync::{LazyLock, Mutex};

static LIVE: Mutex<String> = Mutex::new(String::new());
static TERMINAL: LazyLock<bool> = LazyLock::new(|| std::io::stdout().is_terminal());

/// Console columns; Chinese characters and full-width punctuation take two.
fn columns(s: &str) -> usize {
    s.chars().map(|c| if (c as u32) < 0x1100 { 1 } else { 2 }).sum()
}

/// The end of a text that still fits into this many columns.
pub fn tail(s: &str, max: usize) -> String {
    let mut from = s.len();
    for (i, _) in s.char_indices().rev() {
        if columns(&s[i..]) > max {
            break;
        }
        from = i;
    }
    s[from..].into()
}

/// Old consoles have no escape codes, so the live line is wiped with spaces.
fn wipe(old: &str) -> String {
    if old.is_empty() { String::new() } else { format!("\r{}\r", " ".repeat(columns(old))) }
}

pub fn line(s: &str) {
    let live = LIVE.lock().unwrap();
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{}{s}\n{live}", wipe(&live));
    let _ = out.flush();
}

/// Replaces the live line; an empty text removes it. Does nothing when the output goes to a file.
pub fn live(s: String) {
    let mut live = LIVE.lock().unwrap();
    if !*TERMINAL || *live == s {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{}{s}", wipe(&live));
    let _ = out.flush();
    *live = s;
}

#[macro_export]
macro_rules! say {
    ($($t:tt)*) => { $crate::ui::line(&format!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(columns("ab 打开"), 7);
        assert_eq!(tail("打开记事本", 6), "记事本");
        assert_eq!(tail("ab", 6), "ab");
        assert_eq!(wipe("打a"), "\r   \r");
    }
}
