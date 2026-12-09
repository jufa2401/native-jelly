//! Typing a Live TV channel number on the remote's number keys, as on a set-top box: the digits
//! gather in a badge at the top right that names the channel they reach, and the channel is taken
//! when the number can only mean it, on OK, or after [`TIMEOUT_MS`] with no key.
//!
//! Shared by `screens::player`, where taking a channel tunes it, and `screens::livetv`, where it
//! selects the channel's row; a screen may not name its sibling, so the machine lives here.
//! Sans-IO: time comes in as the caller's frame clock, and the lineup as each channel's number in
//! the screen's own order, so the answer is an index into the caller's list.
//!
//! Numbers match on their digits alone, so a tuner's `7.1` is typed `7`, `1`. A channel with no
//! number cannot be typed. A digit past the lineup's longest number starts a new number.

use crate::ui::consts::{MARGIN_X, MARGIN_Y, SCR_W};
use crate::ui::label::{HAlign, Label, VAlign};
use crate::ui::theme::{self, size};
use crate::ui::{Painter, Rect};
use nj_machine::machine::Measure;
use std::ffi::c_uint;

/// How long the badge waits for another digit before it takes the channel shown.
pub(crate) const TIMEOUT_MS: u32 = 2500;

/// The digit a remote's number key spells, from `sym` alone (`ui::consts::is_bound` says why
/// `wcode` is not read: 48–57 there are punctuation scancodes, not digits).
pub(crate) fn digit(sym: c_uint) -> Option<u8> {
    (u32::from(b'0')..=u32::from(b'9')).contains(&sym).then(|| (sym - u32::from(b'0')) as u8)
}

/// A number's digits, the form typing matches against.
fn digits_of(number: &str) -> String { number.chars().filter(char::is_ascii_digit).collect() }

/// What a key, a tick or OK did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing changed, or the digits wait for more.
    Typing,
    /// The channel at this index of the caller's lineup was taken; the badge has closed.
    Take(usize),
    /// The badge closed without a channel: OK, or the timeout, on digits that reach none.
    Closed,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NumberEntry {
    typed: String,
    last_ms: u32,
}

impl NumberEntry {
    pub(crate) fn open(&self) -> bool { !self.typed.is_empty() }

    pub(crate) fn typed(&self) -> &str { &self.typed }

    /// Drop the digits without taking a channel (BACK, or the screen leaving).
    pub(crate) fn cancel(&mut self) { self.typed.clear(); }

    /// One number key. Takes the channel at once when the digits are its whole number and no other
    /// number goes on from them.
    pub(crate) fn press<'a>(&mut self, d: u8, now_ms: u32, numbers: impl Iterator<Item = &'a str> + Clone) -> Step {
        let longest = numbers.clone().map(|n| digits_of(n).len()).max().unwrap_or(0).max(1);
        if self.typed.len() >= longest { self.typed.clear(); }
        self.typed.push(char::from(b'0' + d));
        self.last_ms = now_ms;
        let mut reach = numbers.enumerate().filter_map(|(i, n)| {
            let key = digits_of(n);
            key.starts_with(&self.typed).then_some((i, key.len() == self.typed.len()))
        });
        match (reach.next(), reach.next()) {
            (Some((i, true)), None) => self.take(Some(i)),
            _ => Step::Typing,
        }
    }

    /// The frame's clock: the timeout takes the channel shown.
    pub(crate) fn tick<'a>(&mut self, now_ms: u32, numbers: impl Iterator<Item = &'a str>) -> Step {
        if self.open() && now_ms.wrapping_sub(self.last_ms) >= TIMEOUT_MS { self.ok(numbers) } else { Step::Typing }
    }

    /// OK while the badge is up: take the channel shown now.
    pub(crate) fn ok<'a>(&mut self, numbers: impl Iterator<Item = &'a str>) -> Step {
        let best = self.best(numbers);
        self.take(best)
    }

    /// The channel the digits reach: the one whose number they are, else the first in the lineup
    /// whose number begins with them.
    pub(crate) fn best<'a>(&self, numbers: impl Iterator<Item = &'a str>) -> Option<usize> {
        if !self.open() { return None; }
        let mut first = None;
        for (i, n) in numbers.enumerate() {
            let key = digits_of(n);
            if key == self.typed { return Some(i); }
            if first.is_none() && key.starts_with(&self.typed) { first = Some(i); }
        }
        first
    }

    fn take(&mut self, at: Option<usize>) -> Step {
        self.typed.clear();
        at.map_or(Step::Closed, Step::Take)
    }
}

/// Whether `0` typed first can mean "the previous channel": only in a lineup where no number
/// begins with it, so it never stands in for a channel that could be typed.
pub(crate) fn zero_is_free<'a>(mut numbers: impl Iterator<Item = &'a str>) -> bool {
    !numbers.any(|n| digits_of(n).starts_with('0'))
}

const W: f32 = 520.0;
const H: f32 = 148.0;
const PAD: f32 = 32.0;
const RADIUS: f32 = 24.0;

/// The badge: the digits typed, then the name of the channel they reach or "No channel N".
/// `reach` is that channel's name, if any.
pub(crate) fn draw(p: Painter, entry: &NumberEntry, reach: Option<&str>, measure: &dyn Measure) {
    if !entry.open() { return; }
    let r = Rect::new(SCR_W - MARGIN_X - W, MARGIN_Y, W, H);
    p.rrect(r, RADIUS, RADIUS, theme::PANEL_TOP);
    let inner = r.w - 2.0 * PAD;
    let digits = measure.fit_line(entry.typed(), inner, size::HEADLINE, true);
    Label::new(digits.as_ptr(), size::HEADLINE, theme::TEXT_PRIMARY).bold().h(HAlign::Left).v(VAlign::CapTop)
        .draw(p, Rect::new(r.x + PAD, r.y + PAD, inner, 0.0));
    let (line, colour) = match reach {
        Some(name) => (name.to_owned(), theme::TEXT_PRIMARY),
        None => (nj_platform::i18n::msg::jellyfin_livetv_no_channel(entry.typed()), theme::TEXT_SECONDARY),
    };
    let line = measure.fit_line(&line, inner, size::BODY, false);
    Label::new(line.as_ptr(), size::BODY, colour).h(HAlign::Left).v(VAlign::CapTop)
        .draw(p, Rect::new(r.x + PAD, r.y + H - PAD - 34.0, inner, 0.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINEUP: [&str; 6] = ["1", "2", "20", "21", "7.1", ""];
    fn n() -> impl Iterator<Item = &'static str> + Clone { LINEUP.iter().copied() }

    #[test]
    fn a_remote_number_key_is_its_ascii_sym() {
        assert_eq!(digit('5' as c_uint), Some(5));
        assert_eq!(digit('0' as c_uint), Some(0));
        assert_eq!(digit(34), None, "a scancode is not a digit");
    }

    #[test]
    fn a_number_no_other_goes_on_from_is_taken_at_once() {
        let mut e = NumberEntry::default();
        assert_eq!(e.press(1, 0, n()), Step::Take(0));
        assert!(!e.open());
        assert_eq!(e.press(2, 0, n()), Step::Typing, "2 may still be 20 or 21");
        assert_eq!(e.press(1, 10, n()), Step::Take(3));
    }

    #[test]
    fn a_dotted_number_is_typed_by_its_digits() {
        let mut e = NumberEntry::default();
        assert_eq!(e.press(7, 0, n()), Step::Typing);
        assert_eq!(e.press(1, 0, n()), Step::Take(4));
    }

    #[test]
    fn the_timeout_and_ok_take_the_channel_shown() {
        let mut e = NumberEntry::default();
        e.press(2, 100, n());
        assert_eq!(e.best(n()), Some(1), "the exact number before a longer one");
        assert_eq!(e.tick(100 + TIMEOUT_MS - 1, n()), Step::Typing);
        assert_eq!(e.tick(100 + TIMEOUT_MS, n()), Step::Take(1));
        e.press(2, 0, n());
        assert_eq!(e.ok(n()), Step::Take(1));
    }

    #[test]
    fn digits_that_reach_nothing_close_without_a_channel() {
        let mut e = NumberEntry::default();
        e.press(9, 0, n());
        assert_eq!(e.best(n()), None);
        assert_eq!(e.tick(TIMEOUT_MS, n()), Step::Closed);
        assert!(!e.open());
    }

    #[test]
    fn a_digit_past_the_longest_number_starts_a_new_one() {
        let mut e = NumberEntry::default();
        e.press(3, 0, n());
        e.press(3, 0, n());
        assert_eq!(e.typed(), "33");
        e.press(9, 0, n());
        assert_eq!(e.typed(), "9");
    }

    #[test]
    fn back_drops_the_digits() {
        let mut e = NumberEntry::default();
        e.press(2, 0, n());
        e.cancel();
        assert_eq!(e.tick(TIMEOUT_MS, n()), Step::Typing);
    }

    #[test]
    fn zero_means_previous_only_where_no_number_begins_with_it() {
        assert!(zero_is_free(n()));
        assert!(!zero_is_free(["003", "4"].into_iter()));
    }
}
