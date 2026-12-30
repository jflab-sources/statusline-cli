// Видимая ширина текста в колонках терминала и подгонка под ширину сегмента
// (порт width.mjs старого хоста). ANSI-последовательности (SGR, ссылки OSC 8)
// ширины не занимают, широкие символы (CJK, эмодзи) — две колонки, комбинируемые — ноль.

use std::cmp::Ordering;

const ZERO: &[(u32, u32)] = &[
    (0x0300, 0x036f), (0x0483, 0x0489), (0x0591, 0x05bd), (0x0610, 0x061a), (0x064b, 0x065f),
    (0x200b, 0x200f), (0x2028, 0x202e), (0x2060, 0x2064), (0x20d0, 0x20ff), (0xfe00, 0xfe0f),
    (0xfe20, 0xfe2f), (0xfeff, 0xfeff), (0x1f3fb, 0x1f3ff), (0xe0000, 0xe0fff),
];

const WIDE: &[(u32, u32)] = &[
    (0x1100, 0x115f), (0x231a, 0x231b), (0x23e9, 0x23ec), (0x23f0, 0x23f0), (0x23f3, 0x23f3),
    (0x25fd, 0x25fe), (0x2614, 0x2615), (0x2648, 0x2653), (0x267f, 0x267f), (0x2693, 0x2693),
    (0x26a1, 0x26a1), (0x26aa, 0x26ab), (0x26bd, 0x26be), (0x26c4, 0x26c5), (0x26ce, 0x26ce),
    (0x26d4, 0x26d4), (0x26ea, 0x26ea), (0x26f2, 0x26f3), (0x26f5, 0x26f5), (0x26fa, 0x26fa),
    (0x26fd, 0x26fd), (0x2705, 0x2705), (0x270a, 0x270b), (0x2728, 0x2728), (0x274c, 0x274c),
    (0x274e, 0x274e), (0x2753, 0x2755), (0x2757, 0x2757), (0x2795, 0x2797), (0x27b0, 0x27b0),
    (0x27bf, 0x27bf), (0x2b1b, 0x2b1c), (0x2b50, 0x2b50), (0x2b55, 0x2b55), (0x2e80, 0x303e),
    (0x3041, 0x33ff), (0x3400, 0x4dbf), (0x4e00, 0x9fff), (0xa000, 0xa4cf), (0xa960, 0xa97f),
    (0xac00, 0xd7a3), (0xf900, 0xfaff), (0xfe10, 0xfe19), (0xfe30, 0xfe6f), (0xff00, 0xff60),
    (0xffe0, 0xffe6), (0x1f004, 0x1f004), (0x1f0cf, 0x1f0cf), (0x1f18e, 0x1f18e), (0x1f191, 0x1f19a),
    (0x1f200, 0x1f251), (0x1f300, 0x1f64f), (0x1f680, 0x1f6ff), (0x1f7e0, 0x1f7eb), (0x1f90c, 0x1f9ff),
    (0x1fa70, 0x1faff), (0x20000, 0x3fffd),
];

fn in_ranges(cp: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                Ordering::Less
            } else if lo > cp {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

/// Ширина символа в колонках: 0, 1 или 2.
pub fn char_width(c: char) -> usize {
    let cp = c as u32;
    if cp < 0x20 || (0x7f..0xa0).contains(&cp) || in_ranges(cp, ZERO) {
        0
    } else if in_ranges(cp, WIDE) {
        2
    } else {
        1
    }
}

pub(crate) enum Token<'a> {
    Ansi(&'a str),
    Char(char),
}

/// Длина ANSI-последовательности в начале `s`: CSI (`ESC [ … финал`) или OSC (`ESC ] … BEL|ST`).
fn ansi_len(s: &[u8]) -> Option<usize> {
    if s.len() < 2 || s[0] != 0x1b {
        return None;
    }
    let mut i = 2;
    match s[1] {
        b'[' => {
            while i < s.len() && (0x30..=0x3f).contains(&s[i]) {
                i += 1;
            }
            while i < s.len() && (0x20..=0x2f).contains(&s[i]) {
                i += 1;
            }
            (i < s.len() && (0x40..=0x7e).contains(&s[i])).then_some(i + 1)
        }
        b']' => {
            while i < s.len() && s[i] != 0x07 && s[i] != 0x1b {
                i += 1;
            }
            match s.get(i) {
                Some(0x07) => Some(i + 1),
                Some(0x1b) if s.get(i + 1) == Some(&b'\\') => Some(i + 2),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) fn tokens(text: &str) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if let Some(n) = ansi_len(&text.as_bytes()[i..]) {
            out.push(Token::Ansi(&text[i..i + n]));
            i += n;
            continue;
        }
        let c = text[i..].chars().next().expect("граница символа");
        out.push(Token::Char(c));
        i += c.len_utf8();
    }
    out
}

/// Видимая ширина текста в колонках.
pub fn text_width(text: &str) -> usize {
    tokens(text)
        .into_iter()
        .map(|t| match t {
            Token::Char(c) => char_width(c),
            Token::Ansi(_) => 0,
        })
        .sum()
}

/// Ссылка OSC 8 с пустым адресом — закрывающая.
fn closes_link(ansi: &str) -> bool {
    ansi.strip_prefix("\x1b]8;")
        .and_then(|rest| rest.split_once(';'))
        .is_some_and(|(_, tail)| tail == "\x07" || tail == "\x1b\\")
}

/// Ровно `width` колонок: длиннее — обрезается с `…` на конце (открытые цвет и
/// ссылка закрываются), короче — добивается пробелами (`right` — слева).
pub fn fit(text: &str, width: usize, right: bool) -> String {
    let w = text_width(text);
    if w <= width {
        let pad = " ".repeat(width - w);
        return if right { pad + text } else { format!("{text}{pad}") };
    }
    if width == 0 {
        return String::new();
    }

    let mut out = String::new();
    let mut used = 0;
    let mut sgr = false;
    let mut link = false;
    for t in tokens(text) {
        match t {
            Token::Ansi(a) => {
                out.push_str(a);
                if a.starts_with("\x1b[") {
                    sgr = true;
                } else {
                    link = !closes_link(a);
                }
            }
            Token::Char(c) => {
                let cw = char_width(c);
                if used + cw > width - 1 {
                    break;
                }
                out.push(c);
                used += cw;
            }
        }
    }
    // широкий символ не влез целиком — добиваем пробелом
    out.push_str(&" ".repeat(width - 1 - used));
    out.push('…');
    if link {
        out.push_str("\x1b]8;;\x1b\\");
    }
    if sgr {
        out.push_str("\x1b[0m");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_ignores_ansi_and_counts_wide() {
        assert_eq!(text_width("\x1b[32mabc\x1b[0m"), 3);
        assert_eq!(text_width("日本"), 4);
        assert_eq!(text_width("e\u{301}"), 1);
        assert_eq!(text_width("\x1b]8;;http://x\x07link\x1b]8;;\x07"), 4);
    }

    #[test]
    fn fit_pads_and_truncates() {
        assert_eq!(fit("ab", 4, false), "ab  ");
        assert_eq!(fit("ab", 4, true), "  ab");
        assert_eq!(fit("abcdef", 4, false), "abc…");
        assert_eq!(fit("\x1b[31mabcdef", 4, false), "\x1b[31mabc…\x1b[0m");
        assert_eq!(fit("a日本", 3, false), "a …");
    }
}
