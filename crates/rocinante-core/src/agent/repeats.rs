//! Noticing a model that is going round in circles. Small models often make
//! the same tool call again and again, getting the same answer each time.
//! A call only counts as a repeat when its arguments AND its result match an
//! earlier one, so re-running the tests after an edit (a new result) never
//! does. The model gets a note from the third repeat among its recent calls;
//! at the sixth the turn stops.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

/// How many recent calls are compared.
const WINDOW: usize = 10;
/// From this many identical calls in the window, the result carries a note.
pub(crate) const NUDGE_AT: usize = 3;
/// At this many, the turn stops.
pub(crate) const STOP_AT: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    Fresh,
    /// The call has now been made this many times with this result.
    Nudge(usize),
    Stop(usize),
}

/// The recent calls of one pass of the agent loop.
#[derive(Default)]
pub(crate) struct Repeats {
    recent: VecDeque<u64>,
}

impl Repeats {
    /// Record a finished call and say whether it is going round in circles.
    pub(crate) fn note(&mut self, tool: &str, arguments: &str, result: &str) -> Repeat {
        let mut h = DefaultHasher::new();
        (tool, arguments, result).hash(&mut h);
        let call = h.finish();
        self.recent.push_back(call);
        if self.recent.len() > WINDOW {
            self.recent.pop_front();
        }
        let times = self.recent.iter().filter(|c| **c == call).count();
        if times >= STOP_AT {
            Repeat::Stop(times)
        } else if times >= NUDGE_AT {
            Repeat::Nudge(times)
        } else {
            Repeat::Fresh
        }
    }
}

/// Appended to the result of a repeated call.
pub(crate) fn nudge(times: usize) -> String {
    format!(
        "\n\n[Rocinante: you made this same call {times} times and got the same result each time. \
         Repeating it will not change the result. Try a different approach, or stop and tell \
         the user what is blocking you.]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_call_with_the_same_result_nudges_then_stops() {
        let mut r = Repeats::default();
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Fresh);
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Fresh);
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Nudge(3));
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Nudge(4));
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Nudge(5));
        assert_eq!(r.note("read", r#"{"path":"a"}"#, "x"), Repeat::Stop(6));
        assert!(nudge(3).contains("same call 3 times"));
    }

    #[test]
    fn a_new_result_or_other_arguments_are_not_repeats() {
        let mut r = Repeats::default();
        // The tests re-run after each fix: the output changes every time.
        for i in 0..8 {
            let out = format!("{} failed", 8 - i);
            assert_eq!(r.note("bash", "cargo test", &out), Repeat::Fresh);
        }
        // Reading different files.
        for i in 0..8 {
            assert_eq!(r.note("read", &format!("file{i}"), "same"), Repeat::Fresh);
        }
    }

    #[test]
    fn only_recent_calls_count() {
        let mut r = Repeats::default();
        let mut worst = Repeat::Fresh;
        // Polling with a wait in between: the poll and the wait alternate,
        // so neither reaches six in the window.
        for _ in 0..20 {
            for call in ["status", "sleep 30"] {
                let seen = r.note("bash", call, "running");
                if matches!(seen, Repeat::Stop(_)) {
                    worst = seen;
                }
            }
        }
        assert_eq!(
            worst,
            Repeat::Fresh,
            "alternating calls never stop the turn"
        );
        // Interleaved repeats of one call still count.
        let mut r = Repeats::default();
        let mut seen = Repeat::Fresh;
        for _ in 0..3 {
            r.note("read", "b", "y");
            seen = r.note("read", "a", "x");
        }
        assert_eq!(seen, Repeat::Nudge(3));
    }
}
