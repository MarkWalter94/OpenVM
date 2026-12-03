//! Fast keyboard input (backlog item 18): key events packed in batches the
//! guest keyboard can absorb, paced, with the service's rate limit honoured.
//!
//! Pure logic only (no I/O): the adapter sends the batches.

use std::collections::BTreeMap;
use std::time::Duration;

use lightvm_proto::InputEvent;

use crate::keys;

/// Key events of one batch at most.
///
/// QEMU's PS/2 keyboard queue holds 16 bytes and silently drops what
/// overflows it. Measured on a Windows Vista guest (i8042 keyboard) through
/// the supervisor IPC: batches of up to 4 characters (16 key events when all
/// shifted) lose nothing even without a pause; 6 or more characters per
/// batch lose keys or leave keys stuck; batches of at most 12 key events,
/// one request every 20 ms, typed 1,200 characters with none lost (about 200
/// characters per second), also with the guest CPU busy.
pub const MAX_BATCH_EVENTS: usize = 12;

/// Default pause between the starts of two batches (see
/// [`MAX_BATCH_EVENTS`] for the measurement).
pub const DEFAULT_BATCH_INTERVAL: Duration = Duration::from_millis(20);

/// Resends of one batch refused by the service's rate limit.
pub const MAX_RATE_RETRIES: u32 = 5;
/// Longest single wait asked by a rate-limit refusal that is honoured.
pub const MAX_RATE_WAIT: Duration = Duration::from_secs(1);
/// Longest total wait for rate-limit refusals within one tool call.
pub const MAX_RATE_WAIT_TOTAL: Duration = Duration::from_secs(5);

/// Events of a batch and the units (characters or repetitions) it carries
/// whole.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// Key events, in order.
    pub events: Vec<InputEvent>,
    /// Whole units (characters, repetitions) in the batch.
    pub units: u32,
}

/// Packs whole units in order into batches of at most `budget` events. A
/// unit is never split; a unit larger than the budget goes alone in its own
/// batch.
#[must_use]
pub fn pack<I: IntoIterator<Item = Vec<InputEvent>>>(units: I, budget: usize) -> Vec<Batch> {
    let mut out: Vec<Batch> = Vec::new();
    let mut cur = Batch {
        events: Vec::new(),
        units: 0,
    };
    for u in units {
        if cur.units > 0 && cur.events.len() + u.len() > budget {
            out.push(std::mem::replace(
                &mut cur,
                Batch {
                    events: Vec::new(),
                    units: 0,
                },
            ));
        }
        cur.events.extend(u);
        cur.units += 1;
    }
    if cur.units > 0 {
        out.push(cur);
    }
    out
}

/// Batches of a text typed with the US layout (`None` if a character
/// cannot be typed).
#[must_use]
pub fn text_batches(text: &str) -> Option<Vec<Batch>> {
    let units = text
        .chars()
        .map(keys::char_events)
        .collect::<Option<Vec<_>>>()?;
    Some(pack(units, MAX_BATCH_EVENTS))
}

/// Batches of `repeat` presses of the same chord.
#[must_use]
pub fn repeat_batches(events: &[InputEvent], repeat: u32) -> Vec<Batch> {
    pack((0..repeat).map(|_| events.to_vec()), MAX_BATCH_EVENTS)
}

/// Planned start of the next batch, as time since the first one: `interval`
/// after the previous planned start, or now when that is already past
/// (`None`: no previous batch, start now). Planned starts are fixed
/// deadlines rather than pauses after each send: on Windows a 20 ms sleep
/// wakes at the next 15.6 ms timer tick (about 31 ms), so pausing after each
/// send held real guests to about 31 ms per batch; with deadlines a late
/// wake-up shortens the next pause and the average stays at `interval`.
#[must_use]
pub fn next_start(previous: Option<Duration>, now: Duration, interval: Duration) -> Duration {
    previous.map_or(now, |p| (p + interval).max(now))
}

/// Wait before resending a request the service refused for its rate limit
/// (`resource_limit` with `details.reason = rate_limited`: refused before
/// admission, so not executed). `None`: not a rate-limit refusal, or the
/// retry bounds are used up (`retries` resends made so far, `waited` total
/// time already waited in this call).
#[must_use]
pub fn rate_retry(
    code: &str,
    details: Option<&BTreeMap<String, String>>,
    retries: u32,
    waited: Duration,
) -> Option<Duration> {
    if code != "resource_limit" {
        return None;
    }
    let d = details?;
    if d.get("reason").map(String::as_str) != Some("rate_limited") {
        return None;
    }
    if retries >= MAX_RATE_RETRIES {
        return None;
    }
    let ms = d
        .get("retry_after_ms")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(20)
        .max(1);
    let wait = Duration::from_millis(ms).min(MAX_RATE_WAIT);
    (waited + wait <= MAX_RATE_WAIT_TOTAL).then_some(wait)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightvm_proto::KeyAction;

    fn names(b: &Batch) -> Vec<String> {
        b.events
            .iter()
            .map(|e| match e {
                InputEvent::Key(KeyAction { qcode, down }) => {
                    format!("{}{}", if *down { "+" } else { "-" }, qcode.as_str())
                }
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn lowercase_text_packs_six_chars_per_batch() {
        let b = text_batches("abcdefghijklm").unwrap();
        // 2 events per character: 6 characters = 12 events per batch.
        assert_eq!(
            b.iter()
                .map(|b| (b.units, b.events.len()))
                .collect::<Vec<_>>(),
            [(6, 12), (6, 12), (1, 2)]
        );
        assert_eq!(names(&b[2]), ["+m", "-m"]);
    }

    #[test]
    fn shifted_chars_are_never_split() {
        // 4 events per shifted character: 3 per batch.
        let b = text_batches("ABCDEFG").unwrap();
        assert_eq!(
            b.iter()
                .map(|b| (b.units, b.events.len()))
                .collect::<Vec<_>>(),
            [(3, 12), (3, 12), (1, 4)]
        );
        // Mixed: a b (4 events) + C (4) + d (2) = 10; E (4) would be 14.
        let b = text_batches("abCdE").unwrap();
        assert_eq!(
            b.iter()
                .map(|b| (b.units, b.events.len()))
                .collect::<Vec<_>>(),
            [(4, 10), (1, 4)]
        );
        assert_eq!(names(&b[1]), ["+shift", "+e", "-e", "-shift"]);
        for batch in &b {
            assert!(batch.events.len() <= MAX_BATCH_EVENTS);
            // Every shift pressed in a batch is released in the same batch.
            let n = names(batch);
            let downs = n.iter().filter(|s| *s == "+shift").count();
            let ups = n.iter().filter(|s| *s == "-shift").count();
            assert_eq!(downs, ups);
        }
    }

    #[test]
    fn newline_and_tab_are_single_keys() {
        let b = text_batches("a\tb\n").unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].units, 4);
        assert_eq!(
            names(&b[0]),
            ["+a", "-a", "+tab", "-tab", "+b", "-b", "+ret", "-ret"]
        );
        assert!(text_batches("caffè").is_none());
    }

    #[test]
    fn units_add_up_and_order_is_kept() {
        let text = "Hello, World!\n\tfn main() { println!(\"x\"); }";
        let b = text_batches(text).unwrap();
        assert_eq!(
            b.iter().map(|b| b.units).sum::<u32>(),
            u32::try_from(text.chars().count()).unwrap()
        );
        let flat: Vec<InputEvent> = b.iter().flat_map(|b| b.events.clone()).collect();
        let direct: Vec<InputEvent> = text
            .chars()
            .flat_map(|c| keys::char_events(c).unwrap())
            .collect();
        assert_eq!(flat, direct);
        assert!(
            b.iter()
                .all(|b| b.events.len() <= MAX_BATCH_EVENTS && b.units > 0)
        );
    }

    #[test]
    fn repeats_pack_within_the_budget_and_big_chords_go_alone() {
        let ret = keys::chord_events(&["ret"]);
        let b = repeat_batches(&ret, 20);
        assert_eq!(b.iter().map(|b| b.units).collect::<Vec<_>>(), [6, 6, 6, 2]);
        let cat = keys::chord_events(&["ctrl", "alt", "t"]);
        let b = repeat_batches(&cat, 3);
        assert_eq!(b.iter().map(|b| b.units).collect::<Vec<_>>(), [2, 1]);
        // An 8-key chord (16 events) is over the budget: one per batch.
        let big = keys::chord_events(&["ctrl", "alt", "shift", "meta_l", "a", "b", "c", "d"]);
        let b = repeat_batches(&big, 2);
        assert_eq!(
            b.iter()
                .map(|b| (b.units, b.events.len()))
                .collect::<Vec<_>>(),
            [(1, 16), (1, 16)]
        );
        assert!(repeat_batches(&ret, 0).is_empty());
    }

    #[test]
    fn batch_starts_are_fixed_deadlines() {
        let i = Duration::from_millis(20);
        let ms = Duration::from_millis;
        assert_eq!(next_start(None, ms(7), i), ms(7));
        // On time or early: the deadline holds.
        assert_eq!(next_start(Some(ms(0)), ms(3), i), ms(20));
        // A late wake-up (31 ms) does not move the following deadlines.
        assert_eq!(next_start(Some(ms(20)), ms(31), i), ms(40));
        // Behind by more than one interval: start now, no burst to catch up.
        assert_eq!(next_start(Some(ms(20)), ms(75), i), ms(75));
        assert_eq!(next_start(Some(ms(75)), ms(80), i), ms(95));
    }

    #[test]
    fn only_rate_limited_refusals_are_retried_within_bounds() {
        let d = |reason: &str, ms: Option<&str>| {
            let mut m = BTreeMap::new();
            m.insert("reason".to_owned(), reason.to_owned());
            if let Some(ms) = ms {
                m.insert("retry_after_ms".to_owned(), ms.to_owned());
            }
            m
        };
        let rl = d("rate_limited", Some("37"));
        assert_eq!(
            rate_retry("resource_limit", Some(&rl), 0, Duration::ZERO),
            Some(Duration::from_millis(37))
        );
        // Quota used up, other codes, missing details: not retried.
        assert_eq!(
            rate_retry("resource_limit", Some(&d("quota", None)), 0, Duration::ZERO),
            None
        );
        assert_eq!(rate_retry("resource_limit", None, 0, Duration::ZERO), None);
        assert_eq!(
            rate_retry("state_conflict", Some(&rl), 0, Duration::ZERO),
            None
        );
        // Bounds: retries, single wait, total wait.
        assert_eq!(
            rate_retry(
                "resource_limit",
                Some(&rl),
                MAX_RATE_RETRIES,
                Duration::ZERO
            ),
            None
        );
        assert_eq!(
            rate_retry(
                "resource_limit",
                Some(&d("rate_limited", Some("60000"))),
                0,
                Duration::ZERO
            ),
            Some(MAX_RATE_WAIT)
        );
        assert_eq!(
            rate_retry(
                "resource_limit",
                Some(&rl),
                1,
                MAX_RATE_WAIT_TOTAL - Duration::from_millis(10)
            ),
            None
        );
        // Unreadable wait: a short default.
        assert_eq!(
            rate_retry(
                "resource_limit",
                Some(&d("rate_limited", Some("x"))),
                0,
                Duration::ZERO
            ),
            Some(Duration::from_millis(20))
        );
    }
}
