// Adapter converting rendered segments into the Codex UI tree. Background colors use `row` nodes.
use serde_json::{Map, Value, json};

use crate::width::{Token, tokens};

const TEXT_LIMIT: usize = 16 * 1024;
const NODE_LIMIT: usize = 256;
const JSON_LIMIT: usize = 64 * 1024;
const COLORS: [&str; 16] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    "#808080", "#ff5555", "#55ff55", "#ffff55", "#5555ff", "#ff55ff", "#55ffff", "#ffffff",
];

#[derive(Default)]
struct Style {
    fg: Option<String>,
    bg: Option<String>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl Style {
    fn update(&mut self, sgr: &str) {
        let mut args = sgr.split(';').map(|n| if n.is_empty() { Some(0) } else { n.parse::<u16>().ok() });
        while let Some(Some(code)) = args.next() {
            match code {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.inverse = true,
                22 => { self.bold = false; self.dim = false; }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                30..=37 => self.fg = Some(COLORS[(code - 30) as usize].into()),
                40..=47 => self.bg = Some(COLORS[(code - 40) as usize].into()),
                90..=97 => self.fg = Some(COLORS[(code - 90 + 8) as usize].into()),
                100..=107 => self.bg = Some(COLORS[(code - 100 + 8) as usize].into()),
                39 => self.fg = None,
                49 => self.bg = None,
                38 | 48 => {
                    let color = match args.next().flatten() {
                        Some(2) => match (args.next().flatten(), args.next().flatten(), args.next().flatten()) {
                            (Some(r @ 0..=255), Some(g @ 0..=255), Some(b @ 0..=255)) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
                            _ => None,
                        },
                        Some(5) => args.next().flatten().and_then(indexed_color),
                        _ => None,
                    };
                    if code == 38 { self.fg = color } else { self.bg = color }
                }
                _ => {}
            }
        }
    }

    fn span(&self, text: String, nodes: &mut usize) -> Value {
        let (fg, bg) = if self.inverse {
            (Some(self.bg.as_deref().unwrap_or("surface")), Some(self.fg.as_deref().unwrap_or("primary")))
        } else {
            (self.fg.as_deref().or((self.dim && self.bg.is_none()).then_some("#808080")), self.bg.as_deref())
        };
        let mut props = Map::new();
        if let Some(color) = fg { props.insert("color".into(), json!(color)); }
        if self.bold { props.insert("weight".into(), json!("bold")); }
        if self.italic { props.insert("italic".into(), json!(true)); }
        if self.underline { props.insert("underline".into(), json!(true)); }
        *nodes += 1;
        let mut leaf = Value::String(text);
        if !props.is_empty() {
            *nodes += 1;
            leaf = json!({"type":"text","props":props,"children":[leaf]});
        }
        if let Some(bg) = bg {
            *nodes += 1;
            leaf = json!({"type":"row","props":{"gap":0,"background":bg},"children":[leaf]});
        }
        leaf
    }
}

fn indexed_color(index: u16) -> Option<String> {
    match index {
        0..=15 => Some(COLORS[index as usize].into()),
        16..=231 => {
            let n = index - 16;
            let channel = |v| [0, 95, 135, 175, 215, 255][v as usize];
            Some(format!("#{:02x}{:02x}{:02x}", channel(n / 36), channel(n / 6 % 6), channel(n % 6)))
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            Some(format!("#{v:02x}{v:02x}{v:02x}"))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Footer {
    plain: String,
    nodes: usize,
    full: bool,
}

impl Footer {
    fn row(&mut self, mut children: Vec<Value>, gap: usize) -> Option<Value> {
        match children.len() {
            0 => None,
            1 => children.pop(),
            _ => {
                self.nodes += 1;
                Some(json!({"type":"row","props":{"gap":gap},"children":children}))
            }
        }
    }

    fn part(&mut self, part: &str) -> Option<Value> {
        // The TUI trims spaces on text nodes. Separate words by gap while joining
        // differently styled fragments of the same word with gap=0.
        let mut style = Style::default();
        let mut words = Vec::new();
        let mut spans = Vec::new();
        let mut text = String::new();
        for token in tokens(part) {
            match token {
                Token::Char(c) if !c.is_control() || c == '\t' => {
                    if self.plain.len() + c.len_utf8() > TEXT_LIMIT {
                        self.full = true;
                        break;
                    }
                    if c.is_whitespace() {
                        self.plain.push(' ');
                        if !text.is_empty() {
                            spans.push(style.span(std::mem::take(&mut text), &mut self.nodes));
                        }
                        if !spans.is_empty() {
                            words.extend(self.row(std::mem::take(&mut spans), 0));
                        }
                    } else {
                        self.plain.push(c);
                        text.push(c);
                    }
                }
                Token::Ansi(ansi) => {
                    if let Some(sgr) = ansi.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) {
                        if !text.is_empty() {
                            spans.push(style.span(std::mem::take(&mut text), &mut self.nodes));
                        }
                        style.update(sgr);
                    }
                }
                _ => {}
            }
        }
        if !text.is_empty() {
            spans.push(style.span(text, &mut self.nodes));
        }
        words.extend(self.row(spans, 0));
        // Background color for gaps comes from the parent row; merge adjacent same-background words.
        let mut groups = Vec::new();
        let mut words = words.into_iter().peekable();
        while let Some(word) = words.next() {
            let Some(bg) = word.pointer("/props/background").cloned() else {
                groups.push(word);
                continue;
            };
            if words.peek().and_then(|w| w.pointer("/props/background")) != Some(&bg) {
                groups.push(word);
                continue;
            }
            let mut children = vec![word["children"][0].clone()];
            while let Some(next) = words.next_if(|w| w.pointer("/props/background") == Some(&bg)) {
                children.push(next["children"][0].clone());
            }
            groups.push(json!({"type":"row","props":{"gap":1,"background":bg},"children":children}));
        }
        self.row(groups, 1)
    }
}

pub fn footer(parts: impl Iterator<Item = String>, separator: &str, agents: &[String]) -> Value {
    let mut footer = Footer::default();
    let mut children = Vec::new();
    let mut parts = parts.peekable();
    let gap = usize::from(separator.ends_with(char::is_whitespace));
    while let Some(mut part) = parts.next() {
        // Attach separator to the preceding segment on wrap.
        if parts.peek().is_some() {
            part.truncate(part.trim_end().len());
            part.push_str(separator);
        }
        children.extend(footer.part(&part));
        if footer.full { break }
    }
    let mut rows = Vec::new();
    if !children.is_empty() {
        rows.push(json!({"type":"row","props":{"gap":gap,"wrap":"wrap"},"children":children}));
        footer.nodes += 1;
    }
    for line in agents {
        if footer.full || footer.plain.len() >= TEXT_LIMIT { break; }
        if !rows.is_empty() { footer.plain.push('\n'); }
        rows.extend(footer.part(line));
    }
    let tree = match rows.len() {
        0 => return Value::Null,
        1 => rows.pop().unwrap(),
        _ => {
            // Codex TUI lacks a column node; max u16 gap wraps each child onto its own line.
            footer.nodes += 1;
            json!({"type":"row","props":{"gap":u16::MAX,"wrap":"wrap"},"children":rows})
        }
    };
    if footer.nodes <= NODE_LIMIT && tree.to_string().len() <= JSON_LIMIT {
        return tree;
    }
    Value::String(footer.plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_are_nodes_and_reset_before_next_run() {
        let tree = footer(["\x1b[1;30;102m90%\x1b[0m done".into()].into_iter(), " | ", &[]);
        let spans = &tree["children"][0]["children"];
        assert_eq!(spans[0]["props"]["background"], "#55ff55");
        assert_eq!(spans[0]["children"][0]["props"], json!({"color":"black","weight":"bold"}));
        assert_eq!(tree["children"][0]["props"]["gap"], 1);
        assert_eq!(spans[1], "done");
    }

    #[test]
    fn oversized_ui_falls_back_to_bounded_utf8() {
        let input = "\x1b[31mЖ\x1b[0m".repeat(9000);
        let tree = footer([input].into_iter(), " | ", &[]);
        let plain = tree.as_str().unwrap();
        assert_eq!(plain.len(), TEXT_LIMIT);
        assert!(plain.chars().all(|c| c == 'Ж'));
        assert_eq!(footer(std::iter::empty(), " | ", &[]), Value::Null);
    }
}
