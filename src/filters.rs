// Template filters: `{value | filter:arg:arg | ...}`. Empty values bypass filters.
//
//   tokens        110000 -> 110k, 999500 -> 1M, 1500000 -> 1.5M
//   tokens:fine   same, with one decimal below 10k: 7500 -> 7.5k
//   percent       42.4 -> 42%
//   round         42.6 -> 43
//   nonzero       0 -> empty
//   trim          strip surrounding whitespace
//   strip_prefix:'Claude '   strip case-insensitive prefix
//   lpad:N / rpad:N          pad to N columns on left / right
//   bar[:N][:style]          progress bar (styles: braille, blocks, line, dots, ascii, infinity)
//   until         unix timestamp -> seconds remaining (negative if past)
//   dur           seconds -> 42s, 4m, 1h42m; past -> 0m
//   remaining     largest whole unit remaining: 1d, 23h, 34m, 59s
//   dur_coarse    seconds -> 45m under an hour, then whole hours: 2h

use crate::template::Val;
use crate::width::text_width;

pub const MAX_BAR_WIDTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BarStyle {
    #[default]
    Braille,
    Blocks,
    Line,
    Dots,
    Ascii,
    Infinity,
}

impl BarStyle {
    pub fn parse(s: &str) -> Result<BarStyle, String> {
        match s.to_ascii_lowercase().as_str() {
            "braille" => Ok(BarStyle::Braille),
            "blocks" => Ok(BarStyle::Blocks),
            "line" => Ok(BarStyle::Line),
            "dots" => Ok(BarStyle::Dots),
            "ascii" => Ok(BarStyle::Ascii),
            "infinity" => Ok(BarStyle::Infinity),
            _ => Err(format!(
                "unknown bar style '{s}' (expected braille, blocks, line, dots, ascii, or infinity)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarConfig {
    pub style: BarStyle,
    pub width: usize,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self { style: BarStyle::Braille, width: 5 }
    }
}

#[derive(Debug)]
pub enum Filter {
    Tokens { fine: bool },
    Percent,
    Round,
    Nonzero,
    Trim,
    StripPrefix(String),
    Pad { width: usize, left: bool },
    Bar { width: Option<usize>, style: Option<BarStyle> },
    Until,
    Dur,
    Remaining,
    DurCoarse,
}

impl Filter {
    pub fn parse(name: &str, args: &[String]) -> Result<Filter, String> {
        let arg = |i: usize| args.get(i).map(String::as_str);
        let count = |n: usize| {
            if args.len() == n {
                Ok(())
            } else {
                Err(format!("filter {name}: expected {n} argument(s)"))
            }
        };
        let size = || -> Result<usize, String> {
            count(1)?;
            match arg(0).and_then(|a| a.parse().ok()) {
                Some(n) if n > 0 => Ok(n),
                _ => Err(format!("filter {name}: expected integer > 0")),
            }
        };
        let filter = match name {
            "tokens" => match args {
                [] => Filter::Tokens { fine: false },
                [a] if a == "fine" => Filter::Tokens { fine: true },
                _ => return Err("filter tokens: only 'fine' argument is supported".into()),
            },
            "strip_prefix" => {
                count(1)?;
                Filter::StripPrefix(args[0].clone())
            }
            "lpad" => Filter::Pad { width: size()?, left: true },
            "rpad" => Filter::Pad { width: size()?, left: false },
            "bar" => match args {
                [] => Filter::Bar { width: None, style: None },
                [a] => {
                    if let Ok(n) = a.parse::<usize>() {
                        if n == 0 || n > MAX_BAR_WIDTH {
                            return Err(format!("filter bar: expected integer in 1..={MAX_BAR_WIDTH}"));
                        }
                        Filter::Bar { width: Some(n), style: None }
                    } else {
                        Filter::Bar { width: None, style: Some(BarStyle::parse(a)?) }
                    }
                }
                [w, st] => {
                    let width = match w.parse::<usize>() {
                        Ok(n) if n > 0 && n <= MAX_BAR_WIDTH => n,
                        _ => return Err(format!("filter bar: expected integer in 1..={MAX_BAR_WIDTH}")),
                    };
                    Filter::Bar { width: Some(width), style: Some(BarStyle::parse(st)?) }
                }
                _ => return Err("filter bar: expected at most 2 arguments (width, style)".into()),
            },
            _ => {
                count(0)?;
                match name {
                    "percent" => Filter::Percent,
                    "round" => Filter::Round,
                    "nonzero" => Filter::Nonzero,
                    "trim" => Filter::Trim,
                    "until" => Filter::Until,
                    "dur" => Filter::Dur,
                    "remaining" => Filter::Remaining,
                    "dur_coarse" => Filter::DurCoarse,
                    _ => return Err(format!("unknown filter '{name}'")),
                }
            }
        };
        Ok(filter)
    }

    /// Apply to a non-empty value; `now` is current unix timestamp in seconds.
    pub fn apply(&self, v: Val, now: f64, bar_cfg: BarConfig) -> Val {
        match self {
            Filter::Tokens { fine } => num(&v).map_or(Val::Null, |n| Val::Str(tokens(n, *fine))),
            Filter::Percent => num(&v).map_or(Val::Null, |n| Val::Str(format!("{}%", js_round(n)))),
            Filter::Round => num(&v).map_or(Val::Null, |n| Val::Num(js_round(n))),
            Filter::Nonzero => match num(&v) {
                Some(0.0) => Val::Null,
                _ => v,
            },
            Filter::Trim => Val::Str(v.to_text().trim().to_owned()),
            Filter::StripPrefix(p) => {
                let text = v.to_text();
                match text.get(..p.len()) {
                    Some(head) if head.eq_ignore_ascii_case(p) => Val::Str(text[p.len()..].to_owned()),
                    _ => Val::Str(text),
                }
            }
            Filter::Pad { width, left } => {
                let text = v.to_text();
                let pad = " ".repeat(width.saturating_sub(text_width(&text)));
                Val::Str(if *left { pad + &text } else { text + &pad })
            }
            Filter::Bar { width, style } => {
                let width = width.unwrap_or(bar_cfg.width);
                let style = style.unwrap_or(bar_cfg.style);
                if style == BarStyle::Infinity {
                    return Val::Str(infinity_bar(width, now));
                }
                num(&v).map_or(Val::Null, |n| Val::Str(render_bar(n, width, style)))
            }
            Filter::Until => num(&v).map_or(Val::Null, |n| Val::Num(n - now)),
            Filter::Dur => num(&v).map_or(Val::Null, |n| Val::Str(dur(n))),
            Filter::Remaining => num(&v).map_or(Val::Null, |n| {
                let (unit, suffix) = [(86400.0, "d"), (3600.0, "h"), (60.0, "m")]
                    .into_iter().find(|(unit, _)| n >= *unit).unwrap_or((1.0, "s"));
                Val::Str(format!("{}{suffix}", (n.max(0.0) / unit).floor()))
            }),
            Filter::DurCoarse => num(&v).map_or(Val::Null, |n| Val::Str(dur_coarse(n))),
        }
    }
}

fn num(v: &Val) -> Option<f64> {
    match v {
        Val::Num(n) if n.is_finite() => Some(*n),
        Val::Str(s) => s.trim().parse().ok().filter(|n: &f64| n.is_finite()),
        _ => None,
    }
}

/// `Math.round` из JS: половина — вверх (к +∞), а не от нуля.
fn js_round(n: f64) -> f64 {
    (n + 0.5).floor()
}

/// Число с одним знаком после запятой без хвостового `.0`: 1.0 → "1", 1.25 → "1.3"
/// (половина — вверх, как `toFixed` в JS; `{:.1}` округлил бы к чётному — 1.2).
fn one_decimal(n: f64) -> String {
    Val::Num(js_round(n * 10.0) / 10.0).to_text()
}

pub(crate) fn tokens(n: f64, fine: bool) -> String {
    // 999 500 округляется до 1000k — это уже 1M
    if js_round(n / 1e3) >= 1000.0 {
        format!("{}M", one_decimal(n / 1e6))
    } else if n >= 1000.0 && fine && n < 10_000.0 {
        format!("{}k", one_decimal(n / 1e3))
    } else if n >= 1000.0 {
        format!("{}k", js_round(n / 1e3))
    } else {
        Val::Num(n).to_text()
    }
}

const LEVELS: [char; 7] = ['⣀', '⣄', '⣆', '⣇', '⣧', '⣷', '⣿'];
const STEPS: i64 = LEVELS.len() as i64 - 1;
const BLOCKS: [char; 9] = ['░', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
const BLOCK_STEPS: i64 = BLOCKS.len() as i64 - 1;
const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Braille bar: bottom track `⣀` is always lit, filling bottom-to-top left then right.
fn braille_bar(percent: f64, width: usize) -> String {
    let filled = js_round(percent.clamp(0.0, 100.0) / 100.0 * (width as i64 * STEPS) as f64) as i64;
    (0..width as i64).map(|i| LEVELS[(filled - i * STEPS).clamp(0, STEPS) as usize]).collect()
}

fn blocks_bar(percent: f64, width: usize) -> String {
    let filled = js_round(percent.clamp(0.0, 100.0) / 100.0 * (width as i64 * BLOCK_STEPS) as f64) as i64;
    (0..width as i64).map(|i| BLOCKS[(filled - i * BLOCK_STEPS).clamp(0, BLOCK_STEPS) as usize]).collect()
}

fn binary_bar(percent: f64, width: usize, full: char, empty: char) -> String {
    let filled = js_round(percent.clamp(0.0, 100.0) / 100.0 * width as f64) as usize;
    (0..width).map(|i| if i < filled { full } else { empty }).collect()
}

/// Indeterminate animated spinner/wave: width=1 -> Braille spinner, width>1 -> endless scrolling wave.
fn infinity_bar(width: usize, now: f64) -> String {
    let tick = (now * 8.0).floor() as i64;
    if width <= 1 {
        return SPINNER_FRAMES[tick.rem_euclid(SPINNER_FRAMES.len() as i64) as usize].to_string();
    }
    let w = width as i64;
    let head = tick.rem_euclid(w);
    (0..w)
        .map(|i| {
            let dist = (head - i).rem_euclid(w);
            if dist == 0 {
                '⣿'
            } else if dist == 1 {
                '⣷'
            } else if dist == 2 && w >= 4 {
                '⣄'
            } else {
                '⣀'
            }
        })
        .collect()
}

fn render_bar(percent: f64, width: usize, style: BarStyle) -> String {
    match style {
        BarStyle::Braille => braille_bar(percent, width),
        BarStyle::Blocks => blocks_bar(percent, width),
        BarStyle::Line => binary_bar(percent, width, '━', '─'),
        BarStyle::Dots => binary_bar(percent, width, '●', '○'),
        BarStyle::Ascii => binary_bar(percent, width, '=', '-'),
        BarStyle::Infinity => infinity_bar(width, 0.0),
    }
}

fn dur(seconds: f64) -> String {
    if seconds <= 0.0 {
        "0m".into()
    } else if seconds < 60.0 {
        format!("{}s", seconds.ceil())
    } else if seconds < 3600.0 {
        format!("{}m", (seconds / 60.0).ceil())
    } else {
        let h = (seconds / 3600.0).floor();
        let m = ((seconds % 3600.0) / 60.0).floor();
        if m > 0.0 { format!("{h}h{m}m") } else { format!("{h}h") }
    }
}

fn dur_coarse(seconds: f64) -> String {
    let min = (seconds / 60.0).ceil().max(0.0);
    if min < 60.0 { format!("{min}m") } else { format!("{}h", (min / 60.0).floor()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, args: &[&str], v: Val) -> Val {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        Filter::parse(name, &args).unwrap().apply(v, 1000.0, BarConfig::default())
    }

    fn s(v: &str) -> Val {
        Val::Str(v.into())
    }

    #[test]
    fn token_formats() {
        let t = |n: f64, fine: bool| tokens(n, fine);
        assert_eq!(t(360.0, false), "360");
        assert_eq!(t(7500.0, false), "8k");
        assert_eq!(t(7500.0, true), "7.5k");
        assert_eq!(t(7000.0, true), "7k");
        assert_eq!(t(110_000.0, false), "110k");
        assert_eq!(t(999_499.0, false), "999k");
        assert_eq!(t(999_500.0, false), "1M");
        assert_eq!(t(1_500_000.0, false), "1.5M");
        assert_eq!(t(1_250_000.0, false), "1.3M");
    }

    #[test]
    fn bars() {
        assert_eq!(braille_bar(0.0, 5), "⣀⣀⣀⣀⣀");
        assert_eq!(braille_bar(42.0, 5), "⣿⣿⣄⣀⣀");
        assert_eq!(braille_bar(30.0, 5), "⣿⣇⣀⣀⣀");
        assert_eq!(braille_bar(100.0, 5), "⣿⣿⣿⣿⣿");
        assert_eq!(braille_bar(150.0, 2), "⣿⣿");
        assert_eq!(render_bar(0.0, 5, BarStyle::Blocks), "░░░░░");
        assert_eq!(render_bar(50.0, 4, BarStyle::Blocks), "██░░");
        assert_eq!(render_bar(100.0, 4, BarStyle::Blocks), "████");
        assert_eq!(render_bar(60.0, 5, BarStyle::Line), "━━━──");
        assert_eq!(render_bar(40.0, 5, BarStyle::Dots), "●●○○○");
        assert_eq!(render_bar(60.0, 5, BarStyle::Ascii), "===--");
        assert_eq!(infinity_bar(1, 0.0), "⠋");
        assert_eq!(infinity_bar(1, 0.125), "⠙");
        assert_eq!(infinity_bar(5, 0.0), "⣿⣀⣀⣄⣷");
        assert_eq!(infinity_bar(5, 0.125), "⣷⣿⣀⣀⣄");
        assert_eq!(run("bar", &["5", "infinity"], Val::Bool(true)), s("⣿⣀⣀⣄⣷"));
        assert_eq!(run("bar", &["dots"], Val::Num(40.0)), s("●●○○○"));
        assert_eq!(run("bar", &[], Val::Num(100.0)), s("⣿⣿⣿⣿⣿"));
    }

    #[test]
    fn durations() {
        assert_eq!(dur(-5.0), "0m");
        assert_eq!(dur(41.2), "42s");
        assert_eq!(dur(240.0), "4m");
        assert_eq!(dur(3600.0 + 42.0 * 60.0), "1h42m");
        assert_eq!(dur(7200.0), "2h");
        assert_eq!(dur_coarse(-100.0), "0m");
        assert_eq!(dur_coarse(45.0 * 60.0 - 30.0), "45m");
        assert_eq!(dur_coarse(2.0 * 3600.0 + 15.0 * 60.0), "2h");
    }

    #[test]
    fn text_filters() {
        assert_eq!(run("strip_prefix", &["Claude "], s("claude Opus")), s("Opus"));
        assert_eq!(run("strip_prefix", &["Claude "], s("Opus")), s("Opus"));
        assert_eq!(run("strip_prefix", &["Claude "], s("Клод")), s("Клод"));
        assert_eq!(run("lpad", &["4"], s("ab")), s("  ab"));
        assert_eq!(run("rpad", &["4"], s("日")), s("日  "));
        assert_eq!(run("percent", &[], Val::Num(42.5)), s("43%"));
        assert_eq!(run("nonzero", &[], Val::Num(0.0)), Val::Null);
        assert_eq!(run("until", &[], Val::Num(1060.0)), Val::Num(60.0));
        assert_eq!(run("tokens", &[], s("110000")), s("110k"));
    }

    #[test]
    fn parse_errors() {
        assert!(Filter::parse("nope", &[]).is_err());
        assert!(Filter::parse("bar", &["0".into()]).is_err());
        assert!(Filter::parse("bar", &["65".into()]).is_err());
        assert!(Filter::parse("bar", &["5".into(), "bogus".into()]).is_err());
        assert!(Filter::parse("bar", &["5".into(), "line".into(), "extra".into()]).is_err());
        assert!(Filter::parse("percent", &["x".into()]).is_err());
    }
}
