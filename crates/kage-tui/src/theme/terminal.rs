//! Whether the terminal has a light background, which picks the
//! variant of the `default` theme (kage dawn on light, kage shadow on
//! dark).

use std::time::Duration;

use ratatui::style::Color;

#[cfg(not(test))]
static LIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
// Per thread under test, so a test that flips it never changes the
// theme of a test running beside it.
#[cfg(test)]
thread_local! {
    static LIGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Ask the terminal for its background color and remember whether it
/// is light. Falls back to `COLORFGBG`, then to dark.
///
/// Call once at startup, before raw mode and before the event reader
/// starts: the terminal answers on stdin, between the keys the user may
/// already type.
pub fn detect_terminal_background() {
    let light = query().or_else(|| colorfgbg_is_light(std::env::var("COLORFGBG").ok().as_deref()));
    set_terminal_light(light.unwrap_or(false));
}

/// Record whether the terminal background is light.
pub fn set_terminal_light(light: bool) {
    #[cfg(not(test))]
    LIGHT.store(light, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    LIGHT.with(|l| l.set(light));
}

/// Whether the terminal background was detected as light.
#[must_use]
pub fn terminal_light() -> bool {
    #[cfg(not(test))]
    return LIGHT.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    return LIGHT.with(std::cell::Cell::get);
}

/// The wait for an answer is short: terminals that answer do so in
/// milliseconds, and one that never answers (some multiplexers) must not
/// hold the launch. `COLORFGBG` covers those.
fn query() -> Option<bool> {
    let reply = crate::terminal::query_background(Duration::from_millis(120))?;
    is_light(parse_rgb(&reply)?)
}

/// Whether `color` lies above the middle of perceived lightness.
fn is_light(color: Color) -> Option<bool> {
    const MIDDLE: f64 = 0.184;
    Some(super::contrast::luminance(color)? > MIDDLE)
}

/// The color of an `rgb:` answer, with one to four hex digits for each
/// channel.
fn parse_rgb(reply: &str) -> Option<Color> {
    let mut channels = reply.strip_prefix("rgb:")?.split('/').map(|digits| {
        let max = match digits.len() {
            1 => 0xf,
            2 => 0xff,
            3 => 0xfff,
            4 => 0xffff,
            _ => return None,
        };
        u8::try_from(u32::from_str_radix(digits, 16).ok()? * 255 / max).ok()
    });
    let color = Color::Rgb(channels.next()??, channels.next()??, channels.next()??);
    channels.next().is_none().then_some(color)
}

/// `COLORFGBG` is `fg;bg` (sometimes `fg;default;bg`) with ANSI
/// indexes; 7 and 15 are the light backgrounds.
fn colorfgbg_is_light(value: Option<&str>) -> Option<bool> {
    let bg: u8 = value?.rsplit(';').next()?.trim().parse().ok()?;
    Some(matches!(bg, 7 | 15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorfgbg_reads_the_last_field() {
        assert_eq!(colorfgbg_is_light(Some("15;0")), Some(false));
        assert_eq!(colorfgbg_is_light(Some("0;15")), Some(true));
        assert_eq!(colorfgbg_is_light(Some("0;default;7")), Some(true));
        assert_eq!(colorfgbg_is_light(Some("garbage")), None);
        assert_eq!(colorfgbg_is_light(None), None);
    }

    #[test]
    fn the_answer_of_the_terminal_tells_light_from_dark() {
        let light = |reply| parse_rgb(reply).and_then(is_light);
        assert_eq!(light("rgb:1e1e/1e1e/2e2e"), Some(false));
        assert_eq!(light("rgb:ff/fa/f0"), Some(true));
        assert_eq!(light("rgb:ffff/ffff"), None);
        assert_eq!(light("rgb:fffffffff/0/0"), None);
    }

    #[test]
    fn light_flag_round_trips() {
        set_terminal_light(true);
        assert!(terminal_light());
        set_terminal_light(false);
        assert!(!terminal_light());
    }
}
