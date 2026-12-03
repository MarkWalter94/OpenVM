//! Feedback after input (backlog item 18): when the screen settles after an
//! input, and which part of the display to return as an image.
//!
//! Pure logic only (no I/O): the adapter makes the observations.

use std::time::Duration;

use lightvm_proto::{
    DisplayGeometry, MAX_KEPT_OBSERVATIONS, SCREEN_TILE_PX, ScreenChange, ScreenRegion,
};

/// Longest `observe_ms`.
pub const MAX_OBSERVE_MS: u32 = 10_000;
/// A poll whose change since the previous observation touches at most this
/// many tiles is quiet: a blinking text caret or an animated notification
/// area icon does not prevent settling. Measured on a Vista guest: the
/// animated network icon changes 4 tiles at every poll, so with 2 tiles
/// almost no observation settled; a repaint caused by the input (typed
/// text, a menu, a selection) changed 20 tiles or more.
pub const QUIET_TILES: u32 = 8;
/// Consecutive quiet polls that make the screen settled.
pub const QUIET_POLLS: u32 = 2;
/// First poll after the end of the input.
pub const FIRST_POLL: Duration = Duration::from_millis(100);
/// Shortest pause between two polls.
pub const POLL_EVERY: Duration = Duration::from_millis(150);
/// Polls at most per input. The supervisor keeps the last
/// [`MAX_KEPT_OBSERVATIONS`] observations of the session: the observation
/// taken before the input, these polls and the final comparison with it
/// must fit, or the final comparison would find the first one forgotten.
/// It also bounds the screenshots one call takes from the session quota.
pub const MAX_POLLS: u32 = (MAX_KEPT_OBSERVATIONS as u32).saturating_sub(2);

/// What the settle machine asks for next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Poll when this much time has passed since the end of the input.
    PollAt(Duration),
    /// Stop polling.
    Done {
        /// Two consecutive quiet polls were seen.
        settled: bool,
    },
}

/// Polls made at the [`POLL_EVERY`] pace before the pace stretches.
pub const FAST_POLLS: u32 = 3;

/// Decides when to poll and when the screen is settled.
///
/// Polls start [`FIRST_POLL`] after the input and the first
/// [`FAST_POLLS`] follow every [`POLL_EVERY`] (a quick reaction settles
/// within a few hundred milliseconds); the remaining ones of the
/// [`MAX_POLLS`] are spread over the rest of the window (never closer than
/// [`POLL_EVERY`]), so a slow reaction is still watched until the window
/// ends.
#[derive(Debug, Clone)]
pub struct Settler {
    window: Duration,
    polls: u32,
    quiet: u32,
    next: Duration,
}

impl Settler {
    /// Machine for an observation window (`observe_ms`).
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            polls: 0,
            quiet: 0,
            next: FIRST_POLL.min(window),
        }
    }

    /// Polls made so far.
    #[must_use]
    pub fn polls(&self) -> u32 {
        self.polls
    }

    /// First step.
    #[must_use]
    pub fn start(&self) -> Step {
        Step::PollAt(self.next)
    }

    /// Records a poll that ended `at` after the input, with its change
    /// since the previous observation (`None`: no comparison, which counts
    /// as not quiet).
    pub fn after_poll(&mut self, at: Duration, change: Option<&ScreenChange>) -> Step {
        self.polls += 1;
        let quiet = change.is_some_and(|c| !c.changed || c.changed_tiles <= QUIET_TILES);
        self.quiet = if quiet { self.quiet + 1 } else { 0 };
        if self.quiet >= QUIET_POLLS {
            return Step::Done { settled: true };
        }
        if self.polls >= MAX_POLLS {
            return Step::Done { settled: false };
        }
        let pace = if self.polls < FAST_POLLS {
            POLL_EVERY
        } else {
            let left = MAX_POLLS - self.polls;
            POLL_EVERY.max(self.window.saturating_sub(self.next) / left)
        };
        let next = (self.next + pace).max(at);
        if next > self.window {
            return Step::Done { settled: false };
        }
        self.next = next;
        Step::PollAt(next)
    }
}

/// `region` lies inside the display and is not empty.
pub fn check_region(r: ScreenRegion, g: DisplayGeometry) -> Result<(), String> {
    let inside = r.width > 0
        && r.height > 0
        && r.x.checked_add(r.width).is_some_and(|e| e <= g.width)
        && r.y.checked_add(r.height).is_some_and(|e| e <= g.height);
    if inside {
        Ok(())
    } else {
        Err(format!(
            "region x={} y={} width={} height={} is not inside the {}x{} display (width and height at least 1, x+width <= {}, y+height <= {})",
            r.x, r.y, r.width, r.height, g.width, g.height, g.width, g.height
        ))
    }
}

/// `region` grown by `by` pixels on every side, clipped to the display.
#[must_use]
pub fn expand_region(r: ScreenRegion, by: u32, g: DisplayGeometry) -> ScreenRegion {
    let x0 = r.x.saturating_sub(by).min(g.width.saturating_sub(1));
    let y0 = r.y.saturating_sub(by).min(g.height.saturating_sub(1));
    let x1 =
        r.x.saturating_add(r.width)
            .saturating_add(by)
            .min(g.width)
            .max(x0 + 1);
    let y1 =
        r.y.saturating_add(r.height)
            .saturating_add(by)
            .min(g.height)
            .max(y0 + 1);
    ScreenRegion {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    }
}

/// Margin added around a changed region before it is cropped: one tile.
pub const REGION_MARGIN: u32 = SCREEN_TILE_PX;

#[cfg(test)]
mod tests {
    use super::*;
    use lightvm_proto::OperationId;

    fn ch(tiles: u32) -> ScreenChange {
        ScreenChange {
            reference: OperationId::new_v7(),
            changed: tiles > 0,
            region: (tiles > 0).then_some(ScreenRegion {
                x: 0,
                y: 0,
                width: 16,
                height: 16 * tiles,
            }),
            changed_tiles: tiles,
            total_tiles: 4000,
        }
    }

    /// Runs the machine with polls taking `cost` each; returns the outcome,
    /// the poll times and the end time.
    fn run(window_ms: u64, changes: &[Option<u32>], cost: Duration) -> (bool, Vec<u64>, u32) {
        let mut s = Settler::new(Duration::from_millis(window_ms));
        let mut step = s.start();
        let mut times = Vec::new();
        let mut i = 0;
        loop {
            match step {
                Step::PollAt(at) => {
                    times.push(u64::try_from(at.as_millis()).unwrap());
                    let c = changes.get(i).copied().unwrap_or(*changes.last().unwrap());
                    i += 1;
                    let c = c.map(ch);
                    step = s.after_poll(at + cost, c.as_ref());
                }
                Step::Done { settled } => return (settled, times, s.polls()),
            }
        }
    }

    #[test]
    fn immediate_quiet_settles_after_two_polls() {
        let (settled, times, polls) = run(2000, &[Some(0)], Duration::from_millis(5));
        assert!(settled);
        assert_eq!(polls, 2);
        assert_eq!(times[0], 100);
        assert!(times[1] >= 250);
    }

    #[test]
    fn change_then_quiet() {
        let (settled, _, polls) = run(
            2000,
            &[Some(40), Some(12), Some(0), Some(0)],
            Duration::from_millis(5),
        );
        assert!(settled);
        assert_eq!(polls, 4);
        // A change between two quiet polls restarts the count.
        let (settled, _, polls) = run(
            2000,
            &[Some(0), Some(30), Some(0), Some(0)],
            Duration::from_millis(5),
        );
        assert!(settled);
        assert_eq!(polls, 4);
    }

    #[test]
    fn a_blinking_caret_or_tray_icon_does_not_prevent_settling() {
        let (settled, _, polls) = run(2000, &[Some(1), Some(4), Some(8)], Duration::ZERO);
        assert!(settled);
        assert_eq!(polls, 2);
        // Nine tiles are a change.
        let (settled, _, _) = run(2000, &[Some(9)], Duration::ZERO);
        assert!(!settled);
    }

    #[test]
    fn never_settles_then_times_out_within_the_window() {
        let (settled, times, polls) = run(1000, &[Some(50)], Duration::from_millis(5));
        assert!(!settled);
        assert!(polls <= MAX_POLLS);
        assert!(times.iter().all(|t| *t <= 1000), "{times:?}");
        assert_eq!(times[0], 100);
        // A missing comparison is never quiet.
        let (settled, _, _) = run(600, &[None], Duration::ZERO);
        assert!(!settled);
    }

    #[test]
    fn first_polls_every_150_ms_then_spread_over_the_window() {
        let (_, times, _) = run(500, &[Some(50)], Duration::ZERO);
        assert_eq!(times, [100, 250, 400]);
        let (_, times, _) = run(1000, &[Some(50)], Duration::ZERO);
        assert_eq!(times, [100, 250, 400, 600, 800, 1000]);
        // 10 s: MAX_POLLS polls, the last at the end of the window.
        let (_, times, polls) = run(10_000, &[Some(50)], Duration::ZERO);
        assert_eq!(polls, MAX_POLLS);
        assert_eq!(times, [100, 250, 400, 3600, 6800, 10_000]);
        // Below the first poll delay: one poll at the end of the window.
        let (settled, times, _) = run(50, &[Some(0)], Duration::ZERO);
        assert!(!settled);
        assert_eq!(times, [50]);
    }

    #[test]
    fn slow_polls_push_the_next_one_back() {
        let mut s = Settler::new(Duration::from_millis(2000));
        assert_eq!(s.start(), Step::PollAt(Duration::from_millis(100)));
        let c = ch(30);
        assert_eq!(
            s.after_poll(Duration::from_millis(400), Some(&c)),
            Step::PollAt(Duration::from_millis(400))
        );
    }

    #[test]
    fn regions_are_checked_and_expanded_within_the_display() {
        let g = DisplayGeometry::new(1024, 768).unwrap();
        let r = |x, y, width, height| ScreenRegion {
            x,
            y,
            width,
            height,
        };
        assert!(check_region(r(0, 0, 1024, 768), g).is_ok());
        assert!(check_region(r(1000, 700, 24, 68), g).is_ok());
        assert!(check_region(r(1000, 700, 25, 68), g).is_err());
        assert!(check_region(r(0, 0, 0, 10), g).is_err());
        assert!(check_region(r(u32::MAX, 0, 2, 2), g).is_err());
        let e = check_region(r(0, 760, 10, 10), g).unwrap_err();
        assert!(e.contains("1024x768"), "{e}");

        assert_eq!(expand_region(r(32, 48, 16, 16), 16, g), r(16, 32, 48, 48));
        // Clipped at the edges.
        assert_eq!(expand_region(r(0, 0, 16, 16), 16, g), r(0, 0, 32, 32));
        assert_eq!(
            expand_region(r(1008, 752, 16, 16), 16, g),
            r(992, 736, 32, 32)
        );
        assert_eq!(expand_region(r(0, 0, 1024, 768), 16, g), r(0, 0, 1024, 768));
    }
}
