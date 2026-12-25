//! The system pointer belongs to the user. The executor may borrow it for one click; this keeps track of the loan.
//! The mouse hook holds back the user's own movement during the loan and adds it when the pointer goes home,
//! so the user never sees a jump. A loan that is not returned in time ends by itself.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub type Point = (i32, i32);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hold {
    Free,
    Borrowed(Instant),
    /// Left over the target so that a hover menu stays open; the user's next movement brings the pointer home.
    Parked,
}

struct State {
    hold: Hold,
    home: Point,
    moved: Option<Instant>,
}

/// What the hook has to do with one real mouse event.
#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    pub hide: bool,
    /// Put the pointer here now.
    pub warp: Option<Point>,
}

/// The second part: whether we hold keys down.
pub struct Lease(Mutex<State>, AtomicBool);

impl Default for Lease {
    fn default() -> Self {
        Self(Mutex::new(State { hold: Hold::Free, home: (0, 0), moved: None }), AtomicBool::new(false))
    }
}

impl Lease {
    /// The user moved the real mouse less than `gap` ago.
    pub fn in_use(&self, gap: Duration) -> bool {
        self.0.lock().unwrap().moved.is_some_and(|t| t.elapsed() < gap)
    }

    /// `cursor` is read only after the user's movement is being held back, so no movement gets lost.
    pub fn begin(&self, cursor: impl FnOnce() -> Point, longest: Duration) {
        let mut s = self.0.lock().unwrap();
        if s.hold != Hold::Parked {
            s.home = cursor();
        }
        s.hold = Hold::Borrowed(Instant::now() + longest);
    }

    /// Something is being dragged, which takes longer than a click.
    pub fn extend(&self, longest: Duration) {
        let mut s = self.0.lock().unwrap();
        if matches!(s.hold, Hold::Borrowed(_)) {
            s.hold = Hold::Borrowed(Instant::now() + longest);
        }
    }

    /// We hold keys down now, or have let go of all of them. Together with these the user's next key or click would become something they
    /// did not mean, so the hooks hold it back.
    pub fn hold_keys(&self, down: bool) {
        self.1.store(down, Ordering::Relaxed);
    }

    pub fn keys_held(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }

    pub fn park(&self) {
        let mut s = self.0.lock().unwrap();
        if s.hold != Hold::Free {
            s.hold = Hold::Parked;
        }
    }

    /// Where the pointer has to go back to, including what the user moved meanwhile. None if nothing is on loan.
    pub fn home(&self) -> Option<Point> {
        let s = self.0.lock().unwrap();
        (s.hold != Hold::Free).then_some(s.home)
    }

    pub fn end(&self) -> Option<Point> {
        let mut s = self.0.lock().unwrap();
        let home = (s.hold != Hold::Free).then_some(s.home);
        s.hold = Hold::Free;
        home
    }

    // ---- called by the mouse hook for real events only ----

    pub fn on_move(&self, d: Point, now: Instant) -> Verdict {
        let mut s = self.0.lock().unwrap();
        s.moved = Some(now);
        if s.hold == Hold::Free {
            return Verdict::default();
        }
        s.home = (s.home.0 + d.0, s.home.1 + d.1);
        if matches!(s.hold, Hold::Borrowed(until) if now < until) {
            return Verdict { hide: true, warp: None };
        }
        s.hold = Hold::Free;
        Verdict { hide: true, warp: Some(s.home) }
    }

    /// A click or a turn of the wheel during a loan would hit our target instead of what the user points at, so it is
    /// dropped. While we may have a button down the pointer stays; the executor gives it back within milliseconds.
    pub fn on_press(&self, now: Instant) -> Verdict {
        let mut s = self.0.lock().unwrap();
        match s.hold {
            Hold::Free => return Verdict::default(),
            Hold::Borrowed(until) if now < until => return Verdict { hide: true, warp: None },
            _ => {}
        }
        s.hold = Hold::Free;
        Verdict { hide: true, warp: Some(s.home) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn movement_during_a_loan_is_added_at_the_end() {
        let (l, now) = (Lease::default(), Instant::now());
        assert_eq!(l.on_move((3, 3), now), Verdict::default(), "nothing on loan");
        assert!(l.in_use(LONG) && !l.in_use(Duration::ZERO));
        l.begin(|| (100, 200), LONG);
        assert_eq!(l.on_move((5, -2), now), Verdict { hide: true, warp: None });
        assert_eq!(l.on_move((5, -2), now), Verdict { hide: true, warp: None });
        assert_eq!((l.home(), l.end(), l.end(), l.home()), (Some((110, 196)), Some((110, 196)), None, None));
    }

    #[test]
    fn a_forgotten_loan_ends_by_itself() {
        let l = Lease::default();
        l.begin(|| (10, 10), Duration::ZERO);
        assert_eq!(l.on_move((1, 0), Instant::now()), Verdict { hide: true, warp: Some((11, 10)) });
        assert_eq!(l.home(), None);
    }

    #[test]
    fn a_parked_pointer_goes_home_when_the_user_wants_it() {
        let (l, now) = (Lease::default(), Instant::now());
        l.begin(|| (10, 10), LONG);
        l.park();
        // the next loan must not take the parking place for the user's position
        l.begin(|| (500, 500), LONG);
        assert_eq!(l.home(), Some((10, 10)));
        l.park();
        assert_eq!(l.on_move((2, 2), now), Verdict { hide: true, warp: Some((12, 12)) });
        assert_eq!(l.on_move((2, 2), now), Verdict::default());
        l.park();
        assert_eq!(l.home(), None, "nothing to park");
    }

    #[test]
    fn a_user_click_never_hits_our_target() {
        let (l, now) = (Lease::default(), Instant::now());
        assert_eq!(l.on_press(now), Verdict::default());
        l.begin(|| (10, 10), LONG);
        assert_eq!(l.on_press(now), Verdict { hide: true, warp: None });
        assert_eq!(l.home(), Some((10, 10)), "the executor still gives it back");
        l.park();
        assert_eq!(l.on_press(now), Verdict { hide: true, warp: Some((10, 10)) });
        assert_eq!(l.end(), None);
    }
}
