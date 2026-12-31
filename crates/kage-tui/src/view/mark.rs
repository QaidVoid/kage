//! The kage cat of the start screen: the nekomata as pixel art in half
//! blocks, two pixels to a cell. It is colored from the theme, so it
//! stays a shadow on a dark terminal and a light one alike.

use std::time::Duration;

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// The sitting cat without its eyes and flames, one row of pixels a
/// line: `b` fur, `a` fur lit from above, `d` fur in shade, `r` and `q`
/// the rim light of the flames bright and dim, `i` inner ear, `n` nose.
const ART: [&str; 24] = [
    "................................",
    "................................",
    ".........r............r.........",
    ".........ra..........ar.........",
    ".........ria........air.........",
    ".........riia......aiir.........",
    ".........rbbbaaaaaabbbr.........",
    "........rbbbbbbbbbbbbbbr........",
    "..aa....rbbbbbbbbbbbbbbr....aa..",
    "..bb....rbbbbbbbbbbbbbbr....bb..",
    ".ar.....rbbbbbbbbbbbbbbr.....ra.",
    ".br.....rbbbbbbbbbbbbbbr.....rb.",
    ".br.....rbbbbbbnnbbbbbbr.....rb.",
    ".br......qbbbbbbbbbbbbq......rb.",
    "ar.........qbbbbbbbbq.........ra",
    "br..........dddddddq..........rb",
    "bbq.........dddddddd.........qbb",
    ".bq........abbbbbbbba........qb.",
    ".bq........bbbbbbbbbb........qb.",
    ".bba......abbbbbbbbbba......abb.",
    "..bba.....bbbbbbbbbbbb......bbb.",
    "..bbbbb...bbbbbddbbbbb....bbbbb.",
    "...bbbbbbbbbaaabbaaabbbbbbbbbb..",
    "....bbbbbbbdaaaddaaadbbbbbbbb...",
];

/// The flames of the two tails: `h` core, `f` flame, `o` edge, `u` base.
const FLAMES: [[&str; 7]; 3] = [
    [
        "..h..", "..f..", ".fhf.", ".fhf.", "offho", "offfo", ".ouo.",
    ],
    [
        ".....", "...h.", ".fff.", ".fhf.", "ohffo", "offfo", ".ouo.",
    ],
    [
        ".....", ".h...", ".ff..", ".fhf.", "ofhfo", "offfo", ".ouo.",
    ],
];
const FLAME_ROW: usize = 1;
const FLAME_COLUMNS: [usize; 2] = [0, 27];

const EYES_ROW: usize = 8;
const EYE_COLUMNS: [usize; 2] = [11, 18];
const EYES_OPEN: [[&str; 4]; 2] = [[".EH", "EEE", "EEE", "eEe"], ["EH.", "EEE", "EEE", "eEe"]];
const EYES_HAPPY: [&str; 4] = ["...", ".E.", "E.E", "..."];

/// Columns the cat spans.
pub(crate) const WIDTH: u16 = 32;
/// Terminal rows of the sitting cat.
pub(crate) const SITTING: u16 = 12;
/// Terminal rows of the cat that only looks over the input box.
pub(crate) const PEEKING: u16 = 6;

/// How long one step of the greeting holds.
const STEP: Duration = Duration::from_millis(70);
/// The greeting: at each step, how many pixel rows of the sitting cat
/// are still behind the input box.
const HIDDEN: [usize; 24] = [
    24, 20, 16, 13, 12, 12, 12, 12, 12, 12, 12, 8, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
/// How long the greeting takes.
pub(crate) const GREETING: Duration = Duration::from_millis(70 * HIDDEN.len() as u64);

/// The eyes in one step of the greeting: where they look, in columns,
/// and whether they smile.
fn eyes_at(step: usize) -> (isize, bool) {
    match step {
        0..8 => (-1, false),
        8..11 => (1, false),
        17..22 => (0, true),
        _ => (0, false),
    }
}

/// The cat's colors for `theme`. The fur is the darker of the raised
/// surface and the strongest text, so the cat stays dark on any
/// background. A theme without a raised surface gives it the quiet text. The eyes and the flames take the prompt glyph's lantern,
/// and the rest blends the two.
fn color(pixel: u8, theme: &Theme) -> Option<Color> {
    let fur = fur(theme);
    let lantern = theme.input_glyph_fg;
    let white = Color::Rgb(255, 255, 255);
    Some(match pixel {
        b'b' => fur,
        b'a' => shade(white, fur, 11),
        b'd' => shade(Color::Rgb(0, 0, 0), fur, 30),
        b'r' => shade(lantern, fur, 72),
        b'q' => shade(lantern, fur, 32),
        b'i' => shade(lantern, fur, 24),
        b'E' | b'f' => lantern,
        b'e' | b'o' => shade(lantern, fur, 76),
        b'n' | b'u' => shade(lantern, fur, 48),
        b'H' | b'h' => shade(white, lantern, 65),
        _ => return None,
    })
}

fn fur(theme: &Theme) -> Color {
    match (theme.user_bg, theme.focus_color) {
        (raised @ Color::Rgb(..), strong @ Color::Rgb(..)) if luma(strong) < luma(raised) => strong,
        (Color::Reset, _) => theme.muted_fg,
        (raised, _) => raised,
    }
}

fn luma(color: Color) -> u32 {
    match color {
        Color::Rgb(r, g, b) => 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b),
        _ => 0,
    }
}

/// `over` on `base` at `percent`, or `base` when either is not RGB.
fn shade(over: Color, base: Color, percent: u16) -> Color {
    let (Color::Rgb(or, og, ob), Color::Rgb(br, bg, bb)) = (over, base) else {
        return base;
    };
    let mix = |a: u8, b: u8| {
        let v = (u16::from(a) * percent + u16::from(b) * (100 - percent) + 50) / 100;
        u8::try_from(v).unwrap_or(u8::MAX)
    };
    Color::Rgb(mix(or, br), mix(og, bg), mix(ob, bb))
}

/// The pixels of the cat, with its eyes and flames as `step` has them.
fn pixels(step: usize) -> Vec<Vec<u8>> {
    let mut rows: Vec<Vec<u8>> = ART.iter().map(|row| row.bytes().collect()).collect();
    let mut stamp = |x: usize, y: usize, art: &[&str]| {
        for (row, line) in rows[y..].iter_mut().zip(art) {
            for (pixel, new) in row[x..].iter_mut().zip(line.bytes()) {
                if new != b'.' {
                    *pixel = new;
                }
            }
        }
    };
    for (side, x) in FLAME_COLUMNS.into_iter().enumerate() {
        stamp(x, FLAME_ROW, &FLAMES[(step + side) % FLAMES.len()]);
    }
    let (look, happy) = eyes_at(step);
    for (eye, x) in EYES_OPEN.iter().zip(EYE_COLUMNS) {
        let art = if happy { &EYES_HAPPY } else { eye };
        stamp(x.saturating_add_signed(look), EYES_ROW, art);
    }
    rows
}

/// The cat painted into `area`, whose lower end is the input box: as
/// much of it as `area` has rows. `greeting` is the time since the start
/// screen opened while the cat still comes up from behind the box.
///
/// A cell paints its upper pixel as the foreground of an upper half
/// block and its lower one as the background. A cell with one pixel
/// leaves the other half to the terminal.
pub(crate) fn lines(theme: &Theme, area: Rect, greeting: Option<Duration>) -> Vec<Line<'static>> {
    let last = HIDDEN.len() - 1;
    let step = greeting.map_or(last, |at| {
        usize::try_from(at.as_millis() / STEP.as_millis()).map_or(last, |step| step.min(last))
    });
    let cat = pixels(step);
    let height = usize::from(area.height) * 2;
    let hidden = HIDDEN[step].saturating_sub(ART.len().saturating_sub(height));
    let at = |x: usize, y: usize| color(*cat.get(y.checked_sub(hidden)?)?.get(x)?, theme);
    (0..height)
        .step_by(2)
        .map(|y| {
            let cells = (0..usize::from(WIDTH)).map(|x| match (at(x, y), at(x, y + 1)) {
                (Some(top), Some(bottom)) => {
                    Span::styled("\u{2580}", Style::default().fg(top).bg(bottom))
                }
                (Some(top), None) => Span::styled("\u{2580}", Style::default().fg(top)),
                (None, Some(bottom)) => Span::styled("\u{2584}", Style::default().fg(bottom)),
                (None, None) => Span::raw(" "),
            });
            Line::from(cells.collect::<Vec<_>>())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(rows: u16, greeting: Option<Duration>) -> Vec<String> {
        let area = Rect::new(0, 0, WIDTH, rows);
        lines(&Theme::kage_shadow(), area, greeting)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn the_cat_comes_up_from_behind_the_box_and_stays() {
        for rows in [SITTING, PEEKING] {
            let blank = |row: &String| row.trim().is_empty();
            assert!(drawn(rows, Some(Duration::ZERO)).iter().all(blank));
            let still = drawn(rows, None);
            assert!(!still.iter().any(blank), "{still:#?}");
            assert_eq!(drawn(rows, Some(GREETING)), still);
        }
    }

    #[test]
    fn a_short_window_shows_the_head_down_to_the_eyes() {
        assert_eq!(
            drawn(PEEKING, None),
            drawn(SITTING, None)[..usize::from(PEEKING)]
        );
        let eyes = 2 * usize::from(PEEKING) - 1;
        assert!(pixels(HIDDEN.len() - 1)[eyes].contains(&b'E'));
    }

    #[test]
    fn the_cat_stays_dark_with_lantern_eyes() {
        for theme in [Theme::kage_shadow(), Theme::kage_dawn()] {
            let darkest = luma(theme.user_bg).min(luma(theme.focus_color));
            assert_eq!(luma(fur(&theme)), darkest, "{}", theme.name);
            assert_eq!(color(b'E', &theme), Some(theme.input_glyph_fg));
        }
    }
}
