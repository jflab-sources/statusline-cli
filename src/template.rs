// Шаблоны сегментов: текст с подстановками из JSON сессии.
//
//   {expr}                 значение
//   {? expr} … {/}         блок, если значение непустое; {! expr} — если пустое
//   {#стиль} … {/}         стиль (style.rs): {#dim}, {#black+bg_bright_green}
//   {#палитра expr} … {/}  стиль по числу из палитры: {#usage context_window.used_percentage}
//   {>N} … {/}             выровнять содержимое вправо в N колонок; {<N} — влево
//   {{  }}                 сами фигурные скобки
//
//   expr   := alt ('|' фильтр (':' арг)*)*      фильтры — filters.rs
//   alt    := atom ('??' atom)*                 первое непустое
//   atom   := путь.к.полю | 'строка' | число | '(' expr ')'
//
// Пустое значение — нет поля, null, false, "". Ноль — не пустой (`nonzero` делает пустым).
// `??` связывает сильнее `|`: {a ?? b | tokens} — (a ?? b) | tokens.

use serde_json::Value;

use crate::filters::{BarConfig, Filter};
use crate::style::{self, Palettes};
use crate::width::text_width;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

impl Val {
    pub fn is_empty(&self) -> bool {
        match self {
            Val::Null | Val::Bool(false) => true,
            Val::Str(s) => s.is_empty(),
            _ => false,
        }
    }

    pub fn to_text(&self) -> String {
        match self {
            Val::Null => String::new(),
            Val::Bool(b) => b.to_string(),
            Val::Num(n) => n.to_string(),
            Val::Str(s) => s.clone(),
        }
    }

    fn from_json(v: &Value) -> Val {
        match v {
            Value::Null => Val::Null,
            Value::Bool(b) => Val::Bool(*b),
            Value::Number(n) => n.as_f64().map_or(Val::Null, Val::Num),
            Value::String(s) => Val::Str(s.clone()),
            other => Val::Str(other.to_string()),
        }
    }
}

/// Everything needed to render a template.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    /// Session JSON: root paths without prefix.
    pub root: &'a Value,
    /// Segment source data: `data` and `data.*` paths.
    pub data: Option<&'a Value>,
    /// Current unix timestamp in seconds.
    pub now: f64,
    pub color: bool,
    pub palettes: &'a Palettes,
    pub bar: BarConfig,
}

#[derive(Debug)]
pub struct Template(Vec<Node>);

#[derive(Debug)]
enum Node {
    Text(String),
    Expr(Expr),
    If { expr: Expr, negate: bool, body: Vec<Node> },
    Style { style: StyleRef, body: Vec<Node> },
    Pad { width: usize, right: bool, body: Vec<Node> },
}

#[derive(Debug)]
enum StyleRef {
    Fixed(String),
    Palette(String, Expr),
}

#[derive(Debug)]
struct Expr {
    alts: Vec<Atom>,
    filters: Vec<Filter>,
}

#[derive(Debug)]
enum Atom {
    Path(Vec<String>),
    Lit(Val),
    Group(Box<Expr>),
}

/// Открытый блок, ждущий своего {/}.
enum Open {
    If { expr: Expr, negate: bool },
    Style(StyleRef),
    Pad { width: usize, right: bool },
}

impl Open {
    fn close(self, body: Vec<Node>) -> Node {
        match self {
            Open::If { expr, negate } => Node::If { expr, negate, body },
            Open::Style(style) => Node::Style { style, body },
            Open::Pad { width, right } => Node::Pad { width, right, body },
        }
    }
}

impl Template {
    pub fn parse(src: &str) -> Result<Template, String> {
        let mut stack: Vec<(Open, Vec<Node>)> = Vec::new();
        let mut nodes = Vec::new();
        let mut text = String::new();
        let mut chars = src.char_indices().peekable();

        while let Some((i, c)) = chars.next() {
            let next = chars.peek().map(|&(_, d)| d);
            match c {
                '{' if next == Some('{') => {
                    chars.next();
                    text.push('{');
                }
                '}' if next == Some('}') => {
                    chars.next();
                    text.push('}');
                }
                '}' => return Err(format!("position {i}: stray '}}' (literal brace is '}}}}')")),
                '{' => {
                    let end = tag_end(&mut chars).ok_or_else(|| format!("position {i}: unclosed '{{'"))?;
                    if !text.is_empty() {
                        nodes.push(Node::Text(std::mem::take(&mut text)));
                    }
                    let tag = src[i + 1..end].trim();
                    let err = |e: String| format!("position {i}, {{{tag}}}: {e}");
                    if tag == "/" {
                        let (open, parent) = stack.pop().ok_or_else(|| err("no matching open block".into()))?;
                        let body = std::mem::replace(&mut nodes, parent);
                        nodes.push(open.close(body));
                    } else if let Some(open) = parse_open(tag).map_err(err)? {
                        stack.push((open, std::mem::take(&mut nodes)));
                    } else {
                        nodes.push(Node::Expr(parse_expr(tag).map_err(err)?));
                    }
                }
                _ => text.push(c),
            }
        }
        if !stack.is_empty() {
            return Err(format!("unclosed blocks: {} (expected {{/}})", stack.len()));
        }
        if !text.is_empty() {
            nodes.push(Node::Text(text));
        }
        Ok(Template(nodes))
    }

    /// Палитры, на которые ссылается шаблон: проверить при загрузке, что они есть.
    pub fn palettes(&self) -> Vec<&str> {
        fn walk<'a>(nodes: &'a [Node], out: &mut Vec<&'a str>) {
            for n in nodes {
                match n {
                    Node::Style { style, body } => {
                        if let StyleRef::Palette(name, _) = style {
                            out.push(name);
                        }
                        walk(body, out);
                    }
                    Node::If { body, .. } | Node::Pad { body, .. } => walk(body, out),
                    Node::Text(_) | Node::Expr(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &mut out);
        out
    }

    pub fn render(&self, ctx: &Ctx) -> String {
        self.render_with_style(ctx, None)
    }

    pub fn render_with_style(&self, ctx: &Ctx, base_style: Option<&str>) -> String {
        let mut out = String::new();
        let mut styles = Vec::new();
        if let Some(sgr_params) = base_style.filter(|_| ctx.color) {
            out.push_str(&sgr(sgr_params));
            styles.push(sgr_params.to_owned());
            render_nodes(&self.0, ctx, &mut styles, &mut out);
            out.push_str("\x1b[0m");
        } else {
            render_nodes(&self.0, ctx, &mut styles, &mut out);
        }
        out
    }
}

/// Конец тега — индекс закрывающей «}» вне кавычек.
fn tag_end(chars: &mut std::iter::Peekable<std::str::CharIndices>) -> Option<usize> {
    let mut quoted = false;
    while let Some((j, d)) = chars.next() {
        match d {
            '\\' if quoted => {
                chars.next();
            }
            '\'' => quoted = !quoted,
            '}' if !quoted => return Some(j),
            _ => {}
        }
    }
    None
}

fn parse_open(tag: &str) -> Result<Option<Open>, String> {
    let open = if let Some(rest) = tag.strip_prefix('?') {
        Open::If { expr: parse_expr(rest)?, negate: false }
    } else if let Some(rest) = tag.strip_prefix('!') {
        Open::If { expr: parse_expr(rest)?, negate: true }
    } else if let Some(rest) = tag.strip_prefix('#') {
        let rest = rest.trim();
        let (name, expr) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        Open::Style(if expr.trim().is_empty() {
            StyleRef::Fixed(style::parse(name)?)
        } else {
            StyleRef::Palette(name.to_owned(), parse_expr(expr)?)
        })
    } else if let Some(rest) = tag.strip_prefix('>').or_else(|| tag.strip_prefix('<')) {
        let width = rest.trim().parse().map_err(|_| "expected width: {>N} or {<N}".to_owned())?;
        Open::Pad { width, right: tag.starts_with('>') }
    } else {
        return Ok(None);
    };
    Ok(Some(open))
}

// --- выражения ---

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Pipe,
    Alt,
    Colon,
    LParen,
    RParen,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '-')
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        match c {
            _ if c.is_whitespace() => i += 1,
            '|' => {
                out.push(Tok::Pipe);
                i += 1;
            }
            '?' if cs.get(i + 1) == Some(&'?') => {
                out.push(Tok::Alt);
                i += 2;
            }
            ':' => {
                out.push(Tok::Colon);
                i += 1;
            }
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '\'' => {
                let mut s = String::new();
                i += 1;
                loop {
                    match cs.get(i) {
                        None => return Err("unclosed string literal".into()),
                        Some('\\') => {
                            s.push(*cs.get(i + 1).ok_or("unclosed string literal")?);
                            i += 2;
                        }
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(&d) => {
                            s.push(d);
                            i += 1;
                        }
                    }
                }
                out.push(Tok::Str(s));
            }
            _ if is_word(c) => {
                let start = i;
                while i < cs.len() && is_word(cs[i]) {
                    i += 1;
                }
                out.push(Tok::Word(cs[start..i].iter().collect()));
            }
            _ => return Err(format!("unexpected character '{c}'")),
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        self.pos += 1;
        t
    }

    fn eat(&mut self, t: &Tok) -> bool {
        let hit = self.toks.get(self.pos) == Some(t);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expr(&mut self) -> Result<Expr, String> {
        let mut alts = vec![self.atom()?];
        while self.eat(&Tok::Alt) {
            alts.push(self.atom()?);
        }
        let mut filters = Vec::new();
        while self.eat(&Tok::Pipe) {
            let Some(Tok::Word(name)) = self.next() else {
                return Err("expected filter name after '|'".into());
            };
            let mut args = Vec::new();
            while self.eat(&Tok::Colon) {
                match self.next() {
                    Some(Tok::Word(a) | Tok::Str(a)) => args.push(a),
                    _ => return Err(format!("filter {name}: expected argument after ':'")),
                }
            }
            filters.push(Filter::parse(&name, &args)?);
        }
        Ok(Expr { alts, filters })
    }

    fn atom(&mut self) -> Result<Atom, String> {
        match self.next() {
            Some(Tok::LParen) => {
                let e = self.expr()?;
                if !self.eat(&Tok::RParen) {
                    return Err("expected ')'".into());
                }
                Ok(Atom::Group(Box::new(e)))
            }
            Some(Tok::Str(s)) => Ok(Atom::Lit(Val::Str(s))),
            Some(Tok::Word(w)) => {
                if w.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
                    return w.parse().map(|n| Atom::Lit(Val::Num(n))).map_err(|_| format!("'{w}' is not a number"));
                }
                match w.as_str() {
                    "null" => return Ok(Atom::Lit(Val::Null)),
                    "true" => return Ok(Atom::Lit(Val::Bool(true))),
                    "false" => return Ok(Atom::Lit(Val::Bool(false))),
                    _ => {}
                }
                let path: Vec<String> = w.split('.').map(str::to_owned).collect();
                if path.iter().any(String::is_empty) {
                    return Err(format!("path '{w}': empty segment"));
                }
                Ok(Atom::Path(path))
            }
            _ => Err("expected value: path, 'string', number, or (...)".into()),
        }
    }
}

fn parse_expr(src: &str) -> Result<Expr, String> {
    let mut p = Parser { toks: lex(src)?, pos: 0 };
    let e = p.expr()?;
    if p.pos < p.toks.len() {
        return Err("unexpected trailing tokens in expression".into());
    }
    Ok(e)
}

impl Expr {
    fn eval(&self, ctx: &Ctx) -> Val {
        let mut v = self.alts.iter().map(|a| a.eval(ctx)).find(|v| !v.is_empty()).unwrap_or(Val::Null);
        for f in &self.filters {
            if v.is_empty() {
                return Val::Null;
            }
            v = f.apply(v, ctx.now, ctx.bar);
        }
        v
    }
}

impl Atom {
    fn eval(&self, ctx: &Ctx) -> Val {
        match self {
            Atom::Lit(v) => v.clone(),
            Atom::Group(e) => e.eval(ctx),
            Atom::Path(path) => {
                let (mut cur, path) = match path.split_first() {
                    Some((head, rest)) if head == "data" => match ctx.data {
                        Some(data) => (data, rest),
                        None => return Val::Null,
                    },
                    _ => (ctx.root, &path[..]),
                };
                for key in path {
                    let next = match cur {
                        Value::Object(map) => map.get(key),
                        Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
                        _ => None,
                    };
                    match next {
                        Some(v) => cur = v,
                        None => return Val::Null,
                    }
                }
                Val::from_json(cur)
            }
        }
    }
}

// --- отрисовка ---

fn sgr(params: &str) -> String {
    format!("\x1b[{params}m")
}

/// `styles` — стек открытых стилей: закрывая блок, сбрасываем всё и восстанавливаем внешние.
fn render_nodes(nodes: &[Node], ctx: &Ctx, styles: &mut Vec<String>, out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Expr(e) => out.push_str(&e.eval(ctx).to_text()),
            Node::If { expr, negate, body } => {
                if expr.eval(ctx).is_empty() == *negate {
                    render_nodes(body, ctx, styles, out);
                }
            }
            Node::Style { style, body } => {
                let params = match style {
                    StyleRef::Fixed(p) => Some(p.clone()),
                    StyleRef::Palette(name, e) => match e.eval(ctx) {
                        v if v.is_empty() => None,
                        v => ctx.palettes.pick(name, &v).map(str::to_owned),
                    },
                };
                match params.filter(|_| ctx.color) {
                    Some(p) => {
                        out.push_str(&sgr(&p));
                        styles.push(p);
                        render_nodes(body, ctx, styles, out);
                        styles.pop();
                        out.push_str("\x1b[0m");
                        for s in styles.iter() {
                            out.push_str(&sgr(s));
                        }
                    }
                    None => render_nodes(body, ctx, styles, out),
                }
            }
            Node::Pad { width, right, body } => {
                let mut inner = String::new();
                render_nodes(body, ctx, styles, &mut inner);
                let pad = " ".repeat(width.saturating_sub(text_width(&inner)));
                if *right {
                    out.push_str(&pad);
                    out.push_str(&inner);
                } else {
                    out.push_str(&inner);
                    out.push_str(&pad);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(src: &str, root: Value) -> String {
        render_color(src, root, false)
    }

    fn render_color(src: &str, root: Value, color: bool) -> String {
        let palettes = Palettes::builtin();
        let ctx = Ctx { root: &root, data: None, now: 1000.0, color, palettes: &palettes, bar: BarConfig::default() };
        Template::parse(src).unwrap().render(&ctx)
    }

    #[test]
    fn data_namespace() {
        let palettes = Palettes::builtin();
        let root = json!({ "data": "from session", "x": 1 });
        let data = json!({ "state": "ok" });
        let t = Template::parse("{data.state}|{x}").unwrap();
        let ctx = Ctx { root: &root, data: Some(&data), now: 0.0, color: false, palettes: &palettes, bar: BarConfig::default() };
        assert_eq!(t.render(&ctx), "ok|1");
        let text = json!("готово");
        let ctx = Ctx { data: Some(&text), ..ctx };
        assert_eq!(Template::parse("{data}").unwrap().render(&ctx), "готово");
        let ctx = Ctx { data: None, ..ctx };
        assert_eq!(Template::parse("{data ?? '—'}").unwrap().render(&ctx), "—");
    }

    #[test]
    fn substitution_and_fallback() {
        let root = json!({ "model": { "id": "claude-x", "display_name": "" }, "n": 0, "a": [10, 20] });
        assert_eq!(render("m={model.display_name ?? model.id}", root.clone()), "m=claude-x");
        assert_eq!(render("{missing.path}|{n}|{a.1}", root.clone()), "|0|20");
        assert_eq!(render("{(n | nonzero) ?? '—'}", root.clone()), "—");
        assert_eq!(render("{{x}} {'a}b'}", root), "{x} a}b");
    }

    #[test]
    fn blocks() {
        let root = json!({ "x": 5, "e": "" });
        assert_eq!(render("{? x}есть {x}{/}{! e}пусто{/}", root.clone()), "есть 5пусто");
        assert_eq!(render("{? e}нет{/}", root.clone()), "");
        assert_eq!(render("[{>4}{x}{/}][{<3}{x}{/}]", root), "[   5][5  ]");
    }

    #[test]
    fn styles_nest_and_restore() {
        let root = json!({ "p": 90 });
        assert_eq!(
            render_color("{#bg_gray}a{#usage p}b{/}c{/}", root.clone(), true),
            "\x1b[100ma\x1b[33mb\x1b[0m\x1b[100mc\x1b[0m"
        );
        assert_eq!(render_color("{#bg_gray}a{#usage p}b{/}c{/}", root.clone(), false), "abc");
        assert_eq!(render_color("{#usage missing}x{/}", root, true), "x");
    }

    #[test]
    fn parse_errors() {
        for bad in ["{x", "x}", "{? x}", "{/}", "{x | nope}", "{#purple}{/}", "{a..b}", "{'x}", "{a b}", "{>x}{/}"] {
            assert!(Template::parse(bad).is_err(), "{bad} должен быть ошибкой");
        }
    }

    #[test]
    fn lists_palettes() {
        let t = Template::parse("{#usage a}{#dim}{#cache b}{/}{/}{/}").unwrap();
        assert_eq!(t.palettes(), ["usage", "cache"]);
    }
}
