// Стили и палитры шаблонов.
//
// Стиль — имена через `+`: `green`, `bright_yellow`, `bg_gray`, `black+bg_bright_green`,
// `dim`, `bold`; число — код SGR как есть (`100`). Только базовые цвета терминала:
// их подстраивает тема.
//
// Палитра — стиль по значению: записи `"<стиль> <условие>"` проверяются по порядку,
// первая подошедшая выигрывает, запись без условия подходит всегда. Условие — `<N`,
// `<=N`, `>N`, `>=N` (число) или `=строка` (точное совпадение):
//   "usage": ["green <70", "bright_yellow <85", "yellow <95", "red"]
//   "git": ["green =clean", "yellow =dirty", "red"]

use std::collections::HashMap;

use crate::template::Val;

/// Параметры SGR для стиля: `"black+bg_bright_green"` → `"30;102"`.
pub fn parse(spec: &str) -> Result<String, String> {
    spec.split('+').map(code).collect::<Result<Vec<_>, _>>().map(|codes| codes.join(";"))
}

fn code(name: &str) -> Result<String, String> {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(name.to_owned());
    }
    let attr = match name {
        "bold" => Some(1),
        "dim" => Some(2),
        "italic" => Some(3),
        "underline" => Some(4),
        "inverse" => Some(7),
        _ => None,
    };
    if let Some(n) = attr {
        return Ok(n.to_string());
    }
    let (bg, base) = name.strip_prefix("bg_").map_or((false, name), |b| (true, b));
    if let Some(hex) = base.strip_prefix('#')
        && hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let rgb = u32::from_str_radix(hex, 16).expect("six hex digits");
        return Ok(format!("{};2;{};{};{}", if bg { 48 } else { 38 }, rgb >> 16, (rgb >> 8) & 255, rgb & 255));
    }
    let n = match base {
        "black" => 30,
        "red" => 31,
        "green" => 32,
        "yellow" => 33,
        "blue" => 34,
        "magenta" => 35,
        "cyan" => 36,
        "white" => 37,
        "gray" | "grey" | "bright_black" => 90,
        "bright_red" => 91,
        "bright_green" => 92,
        "bright_yellow" => 93,
        "bright_blue" => 94,
        "bright_magenta" => 95,
        "bright_cyan" => 96,
        "bright_white" => 97,
        _ => return Err(format!("unknown style '{name}'")),
    };
    Ok((if bg { n + 10 } else { n }).to_string())
}

#[derive(Debug, Clone)]
enum Cond {
    Lt(f64),
    Le(f64),
    Gt(f64),
    Ge(f64),
    Eq(String),
}

#[derive(Debug)]
struct Entry {
    cond: Option<Cond>,
    sgr: String,
}

impl Entry {
    fn parse(src: &str) -> Result<Entry, String> {
        let mut words = src.split_whitespace();
        let sgr = parse(words.next().ok_or("empty palette entry")?)?;
        let cond = words.next().map(parse_cond).transpose()?;
        if words.next().is_some() {
            return Err(format!("palette entry '{src}': expected '<style> [<condition>]'"));
        }
        Ok(Entry { cond, sgr })
    }

    fn matches(&self, v: &Val) -> bool {
        let num = || match v {
            Val::Num(n) => Some(*n),
            Val::Str(s) => s.trim().parse().ok(),
            _ => None,
        };
        match &self.cond {
            None => true,
            Some(Cond::Eq(s)) => v.to_text() == *s,
            Some(Cond::Lt(x)) => num().is_some_and(|v| v < *x),
            Some(Cond::Le(x)) => num().is_some_and(|v| v <= *x),
            Some(Cond::Gt(x)) => num().is_some_and(|v| v > *x),
            Some(Cond::Ge(x)) => num().is_some_and(|v| v >= *x),
        }
    }
}

fn parse_cond(src: &str) -> Result<Cond, String> {
    if let Some(s) = src.strip_prefix('=') {
        return Ok(Cond::Eq(s.to_owned()));
    }
    type Make = fn(f64) -> Cond;
    let (make, num): (Make, &str) = if let Some(n) = src.strip_prefix("<=") {
        (Cond::Le, n)
    } else if let Some(n) = src.strip_prefix(">=") {
        (Cond::Ge, n)
    } else if let Some(n) = src.strip_prefix('<') {
        (Cond::Lt, n)
    } else if let Some(n) = src.strip_prefix('>') {
        (Cond::Gt, n)
    } else {
        return Err(format!("condition '{src}': expected <N, <=N, >N, >=N, or =string"));
    };
    num.parse().map(make).map_err(|_| format!("condition '{src}': not a number"))
}

#[derive(Debug)]
pub struct Palettes(HashMap<String, Vec<Entry>>);

impl Palettes {
    /// Встроенные палитры: `usage` — заполненность (контекст, лимиты).
    pub fn builtin() -> Palettes {
        let mut p = Palettes(HashMap::new());
        p.define("usage", ["green <70", "bright_yellow <85", "yellow <95", "red"]).expect("builtin palette");
        p
    }

    pub fn define<S: AsRef<str>>(&mut self, name: &str, entries: impl IntoIterator<Item = S>) -> Result<(), String> {
        let entries = entries
            .into_iter()
            .map(|e| Entry::parse(e.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("palette {name}: {e}"))?;
        self.0.insert(name.to_owned(), entries);
        Ok(())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Параметры SGR для значения `v` по палитре `name`.
    pub fn pick(&self, name: &str, v: &Val) -> Option<&str> {
        self.0.get(name)?.iter().find(|e| e.matches(v)).map(|e| e.sgr.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles() {
        assert_eq!(parse("green").unwrap(), "32");
        assert_eq!(parse("black+bg_bright_green").unwrap(), "30;102");
        assert_eq!(parse("bg_gray").unwrap(), "100");
        assert_eq!(parse("dim+100").unwrap(), "2;100");
        assert!(parse("bg_dim").is_err());
        assert!(parse("purple").is_err());
    }

    #[test]
    fn palette_picks_first_match() {
        let p = Palettes::builtin();
        let n = Val::Num;
        assert_eq!(p.pick("usage", &n(10.0)), Some("32"));
        assert_eq!(p.pick("usage", &n(70.0)), Some("93"));
        assert_eq!(p.pick("usage", &n(94.9)), Some("33"));
        assert_eq!(p.pick("usage", &n(100.0)), Some("31"));
        assert_eq!(p.pick("usage", &Val::Str("50".into())), Some("32"));
        assert_eq!(p.pick("nope", &n(1.0)), None);
    }

    #[test]
    fn palette_conditions() {
        let mut p = Palettes(HashMap::new());
        p.define("cache", ["black+bg_bright_green >=90", "red+bg_yellow >0", "bright_white+bg_red"]).unwrap();
        assert_eq!(p.pick("cache", &Val::Num(95.0)), Some("30;102"));
        assert_eq!(p.pick("cache", &Val::Num(1.0)), Some("31;43"));
        assert_eq!(p.pick("cache", &Val::Num(0.0)), Some("97;41"));
        assert!(p.define("bad", ["green ~5"]).is_err());
        p.define("git", ["green =clean", "yellow =dirty", "red"]).unwrap();
        assert_eq!(p.pick("git", &Val::Str("dirty".into())), Some("33"));
        assert_eq!(p.pick("git", &Val::Str("conflict".into())), Some("31"));
        assert_eq!(p.pick("cache", &Val::Str("x".into())), Some("97;41"), "не число — числовые условия не подходят");
    }
}
