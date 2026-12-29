//! The look of `--pretty` and `--report`. Output names what a run of text is, and a [`Theme`]
//! turns that into ANSI escapes that suit the terminal: where it tells its background and text
//! colors, ours are fitted to them, and elsewhere its own palette is used.

use std::env;
use std::io::{self, IsTerminal};
use std::sync::OnceLock;

use terminal_colorsaurus::{QueryOptions, color_palette};

use crate::cli::args::ColorChoice;

/// How much a stream can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Text without escapes.
    None,
    /// Weights and inverse video, for a terminal whose user wants no color.
    Mono,
    /// The 8 colors that every color terminal has, in the shades its theme gives them.
    Basic,
    /// The xterm 256-color palette.
    EightBit,
    /// 24-bit color.
    TrueColor,
}

/// What a run of text is, which decides its look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    /// Searched text.
    Plain,
    /// What the eye should land on first: file names and totals.
    Strong,
    /// What supports the rest: line numbers and metadata.
    Quiet,
    /// Lines around those that matched, which are read more than glanced at.
    Context,
    /// Something that went wrong.
    Alert,
    /// A match of the pattern at this index.
    Match(usize),
    /// The bar beside a line that the pattern at this index matched.
    Bar(usize),
}

/// Hues that patterns take turns with: amber, blue, pink, green, orange, and teal.
const HUES: usize = 6;
/// Looks that patterns take turns with: each hue, then each underlined.
const LOOKS: usize = 2 * HUES;
/// Basic color codes for terminals that keep their background to themselves: yellow, cyan,
/// magenta, and green. Red and blue are too dark on black in common themes.
const BASIC_HUES: [u32; 4] = [33, 36, 35, 32];

/// Colors for patterns on one kind of background. Within each row, lightness varies along with
/// hue, so that red-green color blindness leaves neighbors apart.
struct Palette {
    /// Backgrounds of matches.
    tints: [u32; HUES],
    /// The same as entries of the xterm palette, which has few dark or pale colors to round to.
    tint_entries: [u32; HUES],
    /// Bars in the xterm palette, where most colors near a tint are gray.
    bar_colors: [u32; HUES],
}

const ON_DARK: Palette = Palette {
    tints: [0x896203, 0x2E63B6, 0xBE2573, 0x2A593B, 0x8E3200, 0x00737D],
    tint_entries: [58, 25, 162, 28, 130, 23],
    bar_colors: [0xD7AF00, 0x5FAFFF, 0xFF87AF, 0x5FAF5F, 0xFF8700, 0x5FAFAF],
};
const ON_LIGHT: Palette = Palette {
    tints: [0xF5BD4F, 0x47AFFF, 0xF56BBD, 0x51AB5F, 0xF96D17, 0x8AD3CE],
    tint_entries: [184, 39, 218, 106, 180, 73],
    bar_colors: [0x5F5F00, 0x005FAF, 0xD70087, 0x005F00, 0xAF5F00, 0x005F5F],
};

/// Red, for what went wrong.
const RED: u32 = 0xE5484D;
/// Least contrast of text that is not in the terminal's own color, as WCAG asks of body text.
const READABLE: f32 = 4.5;
/// Contrast of quiet text. Where the terminal's own text has no more, quiet text looks the same.
const QUIET: f32 = 5.0;
/// Contrast of context, likewise, as WCAG asks for enhanced contrast of body text.
const CONTEXT: f32 = 7.0;
/// Contrast of a match with its tint, where white or black has that much.
const MATCHED: f32 = 7.0;
/// Least contrast of a tint with the background around it.
const SET_OFF: f32 = 1.5;

/// The escapes that start each [`Ink`], empty where it has no look of its own.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Theme {
    strong: String,
    quiet: String,
    context: String,
    alert: String,
    matches: [String; LOOKS],
    bars: [String; HUES],
    /// Paths and line numbers may be links.
    pub links: bool,
}

/// The terminal's own colors, as `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Page {
    text: u32,
    back: u32,
}

impl Page {
    /// Asks the terminal for its colors, if it is there to answer.
    fn ask() -> Option<Self> {
        if !in_foreground() {
            return None;
        }
        let palette = color_palette(QueryOptions::default()).ok()?;
        let color = |color: terminal_colorsaurus::Color| {
            let (red, green, blue) = color.scale_to_8bit();
            u32::from_be_bytes([0, red, green, blue])
        };
        Some(Self {
            text: color(palette.foreground),
            back: color(palette.background),
        })
    }

    fn is_dark(self) -> bool {
        contrast(0xFF_FFFF, self.back) > contrast(0, self.back)
    }

    fn palette(self) -> &'static Palette {
        if self.is_dark() { &ON_DARK } else { &ON_LIGHT }
    }

    /// White or black, whichever stands out more.
    fn extreme(self) -> u32 {
        if self.is_dark() { 0xFF_FFFF } else { 0 }
    }
}

/// Whether the terminal takes requests from this process: it stops a background job that
/// changes its settings.
fn in_foreground() -> bool {
    #[cfg(unix)]
    {
        let terminal = rustix::stdio::stdout();
        rustix::termios::tcgetpgrp(terminal).is_ok_and(|group| group == rustix::process::getpgrp())
    }
    #[cfg(not(unix))]
    true
}

impl Theme {
    /// Ends the look that [`Self::codes`] start.
    pub const RESET: &str = "\x1b[0m";

    /// The theme for stdout, `terminal` saying whether it is one. The first call that will
    /// have color asks the terminal for its colors.
    pub fn for_stdout(choice: ColorChoice, terminal: bool) -> Self {
        static PAGE: OnceLock<Option<Page>> = OnceLock::new();

        let depth = detect(choice, terminal);
        let fits = terminal && matches!(depth, Depth::EightBit | Depth::TrueColor);
        Self::new(depth, fits.then(|| *PAGE.get_or_init(Page::ask)).flatten())
    }

    fn new(depth: Depth, page: Option<Page>) -> Self {
        let mut theme = Self {
            links: depth != Depth::None,
            ..Self::default()
        };
        if depth == Depth::None {
            return theme;
        }
        "1".clone_into(&mut theme.strong);
        // Terminals may show faint text at half its contrast, too little for some themes, so
        // that is not used where the background is unknown.
        for (codes, target) in [(&mut theme.quiet, QUIET), (&mut theme.context, CONTEXT)] {
            if let Some(page) = page.filter(|page| contrast(page.text, page.back) > target) {
                *codes = foreground(depth, page.back, page.text, (page.back, target));
            }
        }
        theme.alert = match page {
            Some(page) => {
                let red = foreground(depth, RED, page.extreme(), (page.back, READABLE));
                format!("1;{red}")
            }
            None if depth == Depth::Mono => "1".to_owned(),
            None => "1;31".to_owned(),
        };
        let hues = if page.is_some() {
            HUES
        } else {
            BASIC_HUES.len()
        };
        for (look, codes) in theme.matches.iter_mut().enumerate() {
            *codes = match page {
                Some(page) => fitted_match(depth, page, look % HUES),
                None if depth == Depth::Mono => "7".to_owned(),
                // Inverse video keeps the contrast that the terminal's theme gives the color.
                None => format!("7;{}", BASIC_HUES[look % hues]),
            };
            if look / hues % 2 == 1 {
                codes.push_str(";4");
            }
        }
        for (hue, codes) in theme.bars.iter_mut().enumerate() {
            *codes = match page {
                Some(page) => {
                    let palette = page.palette();
                    let start = match depth {
                        Depth::EightBit => palette.bar_colors[hue],
                        _ => palette.tints[hue],
                    };
                    foreground(depth, start, page.extreme(), (page.back, READABLE))
                }
                None if depth == Depth::Mono => String::new(),
                None => BASIC_HUES[hue % hues].to_string(),
            };
        }
        let codes = [
            &mut theme.strong,
            &mut theme.quiet,
            &mut theme.context,
            &mut theme.alert,
        ];
        for codes in (codes.into_iter())
            .chain(&mut theme.matches)
            .chain(&mut theme.bars)
            .filter(|codes| !codes.is_empty())
        {
            *codes = format!("\x1b[{codes}m");
        }
        theme
    }

    /// The escapes that start `ink`, or none if it has no look of its own.
    pub fn codes(&self, ink: Ink) -> &str {
        match ink {
            Ink::Plain => "",
            Ink::Strong => &self.strong,
            Ink::Quiet => &self.quiet,
            Ink::Context => &self.context,
            Ink::Alert => &self.alert,
            Ink::Match(pattern) => &self.matches[pattern % LOOKS],
            Ink::Bar(pattern) => &self.bars[pattern % HUES],
        }
    }

    /// Writes `text` in `ink`, resetting the look after it.
    pub fn paint(&self, out: &mut Vec<u8>, ink: Ink, text: &str) {
        let start = self.codes(ink);
        if start.is_empty() || text.is_empty() {
            out.extend_from_slice(text.as_bytes());
            return;
        }
        out.extend_from_slice(start.as_bytes());
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(Self::RESET.as_bytes());
    }
}

/// The codes of a match in hue `hue` on `page`: a tint, like that of a marker pen, under text
/// that stays readable on it.
fn fitted_match(depth: Depth, page: Page, hue: usize) -> String {
    let palette = page.palette();
    if depth == Depth::EightBit {
        let text = if page.is_dark() { 231 } else { 16 };
        return format!("1;38;5;{text};48;5;{}", palette.tint_entries[hue]);
    }
    let on_way = |step| blend(palette.tints[hue], page.extreme(), step);
    let tint = reach(on_way, (page.back, SET_OFF), |tint| tint);
    let text = foreground(depth, page.text, page.extreme(), (tint, MATCHED));
    let [red, green, blue] = channels(tint);
    format!("1;{text};48;2;{red};{green};{blue}")
}

/// The code for text in the first color on the way from `start` to `end` that has a contrast
/// with a background, given as both, once it is rounded to what `depth` can show.
fn foreground(depth: Depth, start: u32, end: u32, on: (u32, f32)) -> String {
    let on_way = |step| blend(start, end, step);
    if depth == Depth::EightBit {
        let (entry, _) = reach(|step| xterm256(on_way(step)), on, |(_, color)| color);
        return format!("38;5;{entry}");
    }
    let [red, green, blue] = channels(reach(on_way, on, |color| color));
    format!("38;2;{red};{green};{blue}")
}

/// Whether variable `name` is set to anything but an empty string, 0, false, no, or off.
fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

fn no_color() -> bool {
    env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

/// Whether `TERM` allows color: it must be set to anything but `dumb`, except on Windows,
/// where it is often unset.
fn term_allows_color() -> bool {
    env::var_os("TERM").map_or(cfg!(windows), |term| term != "dumb")
}

/// ripgrep's `--color auto`: color on a terminal unless `NO_COLOR` is present, even empty,
/// or `TERM` forbids it.
pub fn auto_color(terminal: bool) -> bool {
    terminal && env::var_os("NO_COLOR").is_none() && term_allows_color()
}

/// Chooses the color depth of a stream, `terminal` saying whether it is one. A `choice` other
/// than automatic decides first, then `NO_COLOR`, then `FORCE_COLOR` and `CLICOLOR_FORCE`;
/// otherwise color needs a terminal without `CLICOLOR=0`.
fn detect(choice: ColorChoice, terminal: bool) -> Depth {
    let always = matches!(choice, ColorChoice::Always | ColorChoice::Ansi);
    if choice == ColorChoice::Never {
        return Depth::None;
    }
    if !always && no_color() {
        // Weights are not colors, and matches must still stand out.
        return if terminal && term_allows_color() {
            Depth::Mono
        } else {
            Depth::None
        };
    }
    let wanted = always
        || env_flag("FORCE_COLOR")
        || env_flag("CLICOLOR_FORCE")
        || (terminal
            && term_allows_color()
            && env::var("CLICOLOR").map_or(true, |value| value != "0"));
    if !wanted {
        return Depth::None;
    }
    let program = env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let term = env::var("TERM").unwrap_or_default();
    let true_color = matches!(
        env::var("COLORTERM")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "truecolor" | "24bit"
    ) || env::var("FORCE_COLOR").is_ok_and(|level| level == "3")
        || env::var_os("WT_SESSION").is_some()
        || matches!(
            program.as_str(),
            "iterm.app" | "wezterm" | "ghostty" | "vscode" | "warpterminal"
        )
        || [
            "xterm-kitty",
            "xterm-ghostty",
            "alacritty",
            "foot",
            "contour",
        ]
        .iter()
        .any(|prefix| term.starts_with(prefix));
    // Names without a color count are of terminals that may have no more than 8 or 16.
    let basic = matches!(
        term.as_str(),
        "ansi" | "linux" | "xterm" | "screen" | "rxvt"
    ) || term.starts_with("vt");
    if choice == ColorChoice::Ansi {
        Depth::Basic
    } else if true_color {
        Depth::TrueColor
    } else if basic {
        Depth::Basic
    } else {
        Depth::EightBit
    }
}

fn channels(color: u32) -> [u32; 3] {
    [(color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF]
}

/// The color `amount` of the way from `start` to `end`, for `amount` in `[0, 1]`.
fn blend(start: u32, end: u32, amount: f32) -> u32 {
    let [start, end] = [channels(start), channels(end)];
    (0..3).fold(0, |color, channel| {
        let low = start[channel] as f32;
        let high = end[channel] as f32;
        (color << 8) | (low + (high - low) * amount).round() as u32
    })
}

/// The contrast ratio of two colors, from 1 to 21, as WCAG defines it.
fn contrast(one: u32, other: u32) -> f32 {
    let luminance = |color: u32| {
        let [red, green, blue] = channels(color).map(|channel| {
            let level = channel as f32 / 255.0;
            if level <= 0.040_45 {
                level / 12.92
            } else {
                ((level + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * red + 0.7152 * green + 0.0722 * blue
    };
    let (one, other) = (luminance(one), luminance(other));
    (one.max(other) + 0.05) / (one.min(other) + 0.05)
}

/// The first of `on_way`'s results, from 0 to 1, whose color has contrast `target` with
/// `back`, or the last if none has it.
fn reach<T>(on_way: impl Fn(f32) -> T, (back, target): (u32, f32), color: impl Fn(T) -> u32) -> T
where
    T: Copy,
{
    const STEPS: u8 = 50;

    (0..=STEPS)
        .map(|step| on_way(f32::from(step) / f32::from(STEPS)))
        .find(|&found| contrast(color(found), back) >= target)
        .unwrap_or_else(|| on_way(1.0))
}

/// The xterm 256-color entry nearest to `color`, of the 6x6x6 cube or the grays, and the color
/// it has.
fn xterm256(color: u32) -> (u32, u32) {
    const LEVELS: [u32; 6] = [0, 95, 135, 175, 215, 255];
    let rgb = channels(color);
    let cube = rgb.map(|channel| {
        (0..6)
            .min_by_key(|&index| LEVELS[index].abs_diff(channel))
            .unwrap_or(0) as u32
    });
    let gray_index = ((rgb.iter().sum::<u32>() / 3).saturating_sub(3) / 10).min(23);
    let gray = 8 + 10 * gray_index;
    let distance = |to: [u32; 3]| -> u32 {
        (0..3)
            .map(|channel| rgb[channel].abs_diff(to[channel]).pow(2))
            .sum()
    };
    let cube_rgb = cube.map(|index| LEVELS[index as usize]);
    if distance([gray; 3]) < distance(cube_rgb) {
        (232 + gray_index, gray * 0x01_01_01)
    } else {
        let [red, green, blue] = cube_rgb;
        let entry = 16 + 36 * cube[0] + 6 * cube[1] + cube[2];
        (entry, (red << 16) | (green << 8) | blue)
    }
}

/// Whether errors and warnings are colored.
pub fn colors_stderr() -> bool {
    let depth = detect(ColorChoice::Auto, io::stderr().is_terminal());
    !matches!(depth, Depth::None | Depth::Mono)
}

#[cfg(test)]
impl Theme {
    /// A theme for tests of layout, which starts a match of the pattern at index 0 with `<0:`
    /// and leaves other text as it is.
    pub fn marked() -> Self {
        Self {
            matches: std::array::from_fn(|look| format!("<{look}:")),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text and background of popular themes, light and dark, with strong and weak contrast.
    const PAGES: [Page; 7] = [
        Page {
            text: 0xFFFFFF,
            back: 0x000000,
        },
        Page {
            text: 0x000000,
            back: 0xFFFFFF,
        },
        Page {
            text: 0xD4D4D4,
            back: 0x1E1E1E,
        },
        Page {
            text: 0x839496,
            back: 0x002B36,
        },
        Page {
            text: 0x657B83,
            back: 0xFDF6E3,
        },
        Page {
            text: 0xF8F8F2,
            back: 0x282A36,
        },
        Page {
            text: 0x4C4F69,
            back: 0xEFF1F5,
        },
    ];

    /// The color that `codes` sets after `selector`, such as `38;2`.
    fn color_in(codes: &str, selector: &str) -> u32 {
        let start = codes.find(selector).expect("the codes set a color") + selector.len() + 1;
        let channels = codes[start..].split([';', 'm']).take(3);
        channels.fold(0, |color, channel| {
            (color << 8) | channel.parse::<u32>().expect("channels are numbers")
        })
    }

    #[test]
    fn fitted_colors_are_readable_on_every_page() {
        for page in PAGES {
            let theme = Theme::new(Depth::TrueColor, Some(page));

            for (codes, target) in [(&theme.quiet, QUIET), (&theme.context, CONTEXT)] {
                if !codes.is_empty() {
                    let text = contrast(color_in(codes, "38;2"), page.back);
                    assert!(text >= target, "{page:x?}: {text}");
                }
            }
            let alert = contrast(color_in(&theme.alert, "38;2"), page.back);
            assert!(alert >= READABLE, "{page:x?}: {alert}");
            for codes in &theme.bars {
                let bar = contrast(color_in(codes, "38;2"), page.back);
                assert!(bar >= READABLE, "{page:x?} {codes:?}: {bar}");
            }
            for codes in &theme.matches {
                let tint = color_in(codes, ";48;2");
                let text = contrast(color_in(codes, "38;2"), tint);
                assert!(text >= READABLE, "{page:x?} {codes:?}: {text}");
                assert!(contrast(tint, page.back) >= SET_OFF, "{page:x?} {codes:?}");
            }
        }
    }

    #[test]
    fn bars_of_the_xterm_palette_keep_their_hues() {
        for page in PAGES {
            let mut bars = Theme::new(Depth::EightBit, Some(page)).bars.to_vec();

            // Entries from 232 on are gray, as are 16 and 231, the ends of the cube.
            assert!(
                bars.iter().all(|codes| {
                    let entry = codes.strip_prefix("\x1b[38;5;");
                    let entry = entry.and_then(|entry| entry.strip_suffix('m')?.parse().ok());
                    entry.is_some_and(|entry: u32| (17..231).contains(&entry))
                }),
                "{page:x?}: {bars:?}"
            );
            bars.sort_unstable();
            bars.dedup();
            assert_eq!(bars.len(), HUES, "{page:x?}: {bars:?}");
        }
    }

    #[test]
    fn looks_repeat_only_after_every_hue_is_underlined() {
        for depth in [Depth::Basic, Depth::EightBit, Depth::TrueColor] {
            for page in [None, Some(PAGES[0]), Some(PAGES[1])] {
                let theme = Theme::new(depth, page.filter(|_| depth != Depth::Basic));
                let mut looks = theme.matches.to_vec();
                looks.sort_unstable();
                looks.dedup();
                let hues = if depth == Depth::Basic || page.is_none() {
                    BASIC_HUES.len()
                } else {
                    HUES
                };
                assert_eq!(looks.len(), 2 * hues, "{depth:?} {page:?}");
            }
        }
    }

    #[test]
    fn unknown_pages_get_the_palette_of_the_terminal() {
        let mut out = Vec::new();
        let theme = Theme::new(Depth::TrueColor, None);
        theme.paint(&mut out, Ink::Match(0), "a");
        theme.paint(&mut out, Ink::Quiet, "b");
        theme.paint(&mut out, Ink::Bar(1), "|");
        let mono = Theme::new(Depth::Mono, None);
        mono.paint(&mut out, Ink::Match(1), "c");
        mono.paint(&mut out, Ink::Bar(1), "|");
        Theme::new(Depth::None, None).paint(&mut out, Ink::Match(1), "d");

        assert_eq!(out, b"\x1b[7;33ma\x1b[0mb\x1b[36m|\x1b[0m\x1b[7mc\x1b[0m|d");
    }

    #[test]
    fn xterm256_picks_cube_and_gray_entries() {
        assert_eq!(xterm256(0xFA0000), (196, 0xFF0000));
        assert_eq!(xterm256(0x808080), (244, 0x808080));
    }
}
