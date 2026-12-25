//! What the user types into the terminal instead of saying it. The terminal delivers every key, and the line shows up in the one at the
//! bottom, where our own output cannot tear it apart.
use std::io::BufRead;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::*;

#[derive(Debug, PartialEq)]
pub enum Typed {
    /// The line as far as it goes.
    Sofar(String),
    /// Enter was pressed.
    Line(String),
}

/// Puts a line together from what the terminal sends.
#[derive(Default)]
struct Editor(String);

impl Editor {
    /// `s`: everything that came at once. A line break in the middle of it was pasted and does not send anything.
    fn feed(&mut self, s: &str) -> Vec<Typed> {
        let mut out = vec![];
        let mut rest = s.chars().peekable();
        while let Some(c) = rest.next() {
            match c {
                '\r' | '\n' => {
                    if rest.peek() == Some(&'\n') {
                        rest.next();
                    }
                    if rest.peek().is_some() {
                        self.0.push(' ');
                        continue;
                    }
                    let line = std::mem::take(&mut self.0);
                    if !line.trim().is_empty() {
                        out.push(Typed::Line(line.trim().into()));
                    }
                }
                '\u{8}' | '\u{7f}' => drop(self.0.pop()),
                // Esc and Ctrl+U throw the line away
                '\u{1b}' | '\u{15}' => self.0.clear(),
                c if c.is_control() => {}
                c => self.0.push(c),
            }
        }
        out.push(Typed::Sofar(self.0.clone()));
        out
    }
}

/// The terminal as it was, put back when this goes.
pub struct Terminal(HANDLE, CONSOLE_MODE);

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = unsafe { SetConsoleMode(self.0, self.1) };
    }
}

/// Read what is typed until the program ends. Without a terminal, the lines that are sent to the program.
pub fn start(on: impl Fn(Typed) + Send + 'static) -> Option<Terminal> {
    let mut old = CONSOLE_MODE::default();
    let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.ok().filter(|h| unsafe { GetConsoleMode(*h, &mut old) }.is_ok());
    let Some(h) = h else {
        std::thread::spawn(move || {
            let mut all = std::io::stdin().lock();
            let mut b = vec![];
            while all.read_until(b'\n', &mut b).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&std::mem::take(&mut b)).trim().trim_start_matches('\u{feff}').to_string();
                if !line.is_empty() {
                    on(Typed::Line(line));
                }
            }
        });
        return None;
    };
    // Ctrl+C keeps its meaning
    let _ = unsafe { SetConsoleMode(h, ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS) };
    let raw = h.0 as usize;
    std::thread::spawn(move || {
        let (h, mut line, mut left) = (HANDLE(raw as *mut _), Editor::default(), vec![]);
        loop {
            let (mut buf, mut n) = ([0u16; 1024], 0);
            if unsafe { ReadConsoleW(h, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n, None) }.is_err() {
                return;
            }
            left.extend_from_slice(&buf[..n as usize]);
            // the second half of a character may still be on its way
            let half = left.last().filter(|u| (0xD800..0xDC00).contains(*u)).copied();
            left.truncate(left.len() - half.is_some() as usize);
            let s = String::from_utf16_lossy(&left);
            left = half.into_iter().collect();
            line.feed(&s).into_iter().for_each(&on);
        }
    });
    Some(Terminal(h, old))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_grows_and_is_sent_with_enter() {
        let mut e = Editor::default();
        let so_far = |s: &str| Typed::Sofar(s.into());
        assert_eq!(e.feed("打开"), [so_far("打开")]);
        assert_eq!(e.feed("计\u{8}记事本"), [so_far("打开记事本")]);
        assert_eq!(e.feed("\r"), [Typed::Line("打开记事本".into()), so_far("")]);
        assert_eq!(e.feed("\r"), [so_far("")], "nothing to send");
        assert_eq!(e.feed("第一行\r\n第二行\r"), [Typed::Line("第一行 第二行".into()), so_far("")], "pasted");
        e.feed("不要了");
        assert_eq!(e.feed("\u{1b}"), [so_far("")]);
    }
}
