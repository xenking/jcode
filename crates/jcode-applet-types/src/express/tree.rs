use crate::validate::Limits;
use crate::view::View;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::fmt::Display;

struct Constructor {
    name: &'static str,
    tag: Option<&'static str>,
    args: &'static [&'static str],
}

macro_rules! constructors {
    ($($name:ident($($arg:ident),*) => $tag:expr;)+) => {
        const CONSTRUCTORS: &[Constructor] = &[$(Constructor {
            name: stringify!($name),
            tag: $tag,
            args: &[$(stringify!($arg)),*],
        }),+];
    };
}

constructors! {
    Stack(children) => Some("stack");
    Grid(children) => Some("grid");
    Scroll(children) => Some("scroll");
    Card(title, children) => Some("card");
    Tabs(bind, tabs) => Some("tabs");
    Tab(id, label, children) => None;
    Spacer() => Some("spacer");
    Divider() => Some("divider");
    Text(text) => Some("text");
    Markdown(text) => Some("markdown");
    Code(text) => Some("code");
    Image(source, alt) => Some("image");
    Icon(name) => Some("icon");
    KeyValue(rows) => Some("key_value");
    TaskTable(title) => Some("session_tasks");
    Table(columns, rows) => Some("table");
    Progress(value, label) => Some("progress");
    Empty(title) => Some("empty");
    Error(message) => Some("error");
    Button(label, on_press) => Some("button");
    Chip(label) => Some("chip");
    Toggle(label, bind) => Some("toggle");
    Input(bind, placeholder) => Some("input");
    Select(bind, options) => Some("select");
    List(children) => Some("list");
    ListItem(title) => Some("list_item");
    Html(source, height) => Some("html");
}

pub(super) fn signatures() -> impl Iterator<Item = String> {
    CONSTRUCTORS.iter().map(|spec| {
        let args = spec.args.join(", ");
        format!("{}({args})", spec.name)
    })
}

/// The constructor names, for messages that point an agent at what exists.
pub(super) fn names() -> String {
    CONSTRUCTORS
        .iter()
        .map(|spec| spec.name)
        .collect::<Vec<_>>()
        .join(", ")
}

// Every error names where it is: the node chain (`Card children[1] Select`)
// and the line:column in the source the agent wrote.

/// `line:column` of a byte offset in `source`, both counted from 1.
pub(super) fn position(source: &str, offset: usize) -> String {
    let mut offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    format!("{line}:{column}")
}

pub(super) fn located(source: &str, path: &str, message: impl Display, offset: usize) -> String {
    let at = position(source, offset);
    if path.is_empty() {
        format!("{message} at {at}")
    } else {
        format!("{path}: {message} at {at}")
    }
}

/// A short one-line quote of some source text.
pub(super) fn quote(text: &str) -> String {
    let text = text.trim();
    let Some(line) = text.lines().next() else {
        return "end of input".into();
    };
    let mut quoted: String = line.chars().take(24).collect();
    if quoted.len() < text.len() {
        quoted.push('…');
    }
    quoted
}

/// A serde_json error from parsing `source[start..]`, moved to source
/// coordinates.
pub(super) fn json_error(
    source: &str,
    path: &str,
    start: usize,
    error: &serde_json::Error,
) -> String {
    let text = error.to_string();
    let suffix = format!(" at line {} column {}", error.line(), error.column());
    let message = text.strip_suffix(&suffix).unwrap_or(&text);
    let rest = &source[start..];
    let within = if error.line() == 0 {
        0
    } else {
        let line_start: usize = rest
            .split_inclusive('\n')
            .take(error.line() - 1)
            .map(str::len)
            .sum();
        line_start + error.column().saturating_sub(1)
    };
    located(source, path, message, start + within.min(rest.len()))
}

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path} {key}")
    }
}

fn index(path: &str, index: usize) -> String {
    format!("{path}[{index}]")
}

struct Expr {
    /// Byte offset in the source.
    at: usize,
    kind: ExprKind,
}

enum ExprKind {
    Literal(Value),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Call(&'static Constructor, Vec<Expr>),
}

struct Budget {
    limits: Limits,
    nodes: usize,
}

impl Budget {
    fn new() -> Self {
        Self {
            limits: Limits::default(),
            nodes: 0,
        }
    }

    fn node(&mut self, depth: usize) -> Result<(), String> {
        self.nodes += 1;
        if depth > self.limits.max_depth {
            return Err(format!(
                "Express tree exceeds depth {}",
                self.limits.max_depth
            ));
        }
        if self.nodes > self.limits.max_nodes {
            return Err(format!(
                "Express tree exceeds node count {}",
                self.limits.max_nodes
            ));
        }
        Ok(())
    }
}

/// Compile `expression`, a suffix of `source` that starts at its constructor.
pub(super) fn compile(source: &str, expression: &str) -> Result<View, String> {
    let mut parser = Parser {
        source,
        rest: expression,
        budget: Budget::new(),
    };
    let expression = parser.expr("", 0, 0)?;
    let ExprKind::Call(spec, _) = &expression.kind else {
        return Err(located(
            source,
            "",
            "expected an Express constructor such as Card(...)",
            expression.at,
        ));
    };
    let tag = spec.tag.ok_or_else(|| {
        located(
            source,
            spec.name,
            "Tab can only be used inside Tabs",
            expression.at,
        )
    })?;
    if parser.next().is_some() {
        return Err(parser.fail(
            "",
            format_args!("unexpected trailing input, found {}", parser.found()),
        ));
    }
    let mut spans = Vec::new();
    let wire = expression.wire("", source, &mut spans)?;
    let mut view = decode_located(wire, |path| {
        spans
            .iter()
            .filter(|(span, _)| {
                path.strip_prefix(span.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '[']))
            })
            .max_by_key(|(span, _)| span.len())
            .map(|(_, at)| position(source, *at))
    })?;
    if matches!(tag, "markdown" | "session_tasks") && view.key.is_none() {
        view.key = Some("root".into());
    }
    if tag == "session_tasks" && view.fallback.is_none() {
        view.fallback = Some("Live tasks require a compatible Jcode Desktop transcript.".into());
    }
    Ok(view)
}

/// Decode a wire tree. On failure, name the deepest node that does not decode
/// and, where `locate` knows it, its source position.
pub(super) fn decode_located(
    wire: Value,
    locate: impl Fn(&str) -> Option<String>,
) -> Result<View, String> {
    // JSON properties and legacy Form can contain nodes without constructor calls.
    check_tree(&wire, &mut Budget::new(), 1)?;
    View::deserialize(&wire).map_err(|error| {
        let (path, message) =
            diagnose(&wire, "", false).unwrap_or_else(|| (String::new(), error.to_string()));
        let message = match locate(&path) {
            Some(at) => format!("{message} at {at}"),
            None => message,
        };
        if path.is_empty() {
            message
        } else {
            format!("{path}: {message}")
        }
    })
}

/// The deepest typed node in `value` that fails to decode, as its path and
/// its own error.
fn diagnose(value: &Value, path: &str, tabs: bool) -> Option<(String, String)> {
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| diagnose(item, &index(path, i), tabs)),
        Value::Object(map) => {
            let tag = map.get("type").and_then(Value::as_str);
            let here = match tag {
                Some(tag) => child(path, display_name(tag)),
                None if tabs => child(path, "Tab"),
                None => path.to_owned(),
            };
            let nested = map
                .iter()
                .filter(|(key, _)| key.as_str() != "type")
                .find_map(|(key, value)| diagnose(value, &child(&here, key), key == "tabs"));
            if nested.is_some() {
                return nested;
            }
            tag?;
            let error = View::deserialize(value).err()?.to_string();
            let path = match culprit(map) {
                Some(field) => child(&here, &field),
                None => here,
            };
            Some((path, strip_node_prefixes(&error).to_owned()))
        }
        _ => None,
    }
}

/// The property of a node that makes it fail, with the index of the first bad
/// element of a list.
fn culprit(node: &Map<String, Value>) -> Option<String> {
    let fails = |probe: &Map<String, Value>| View::deserialize(&Value::Object(probe.clone())).err();
    for (key, value) in node.iter().filter(|(key, _)| key.as_str() != "type") {
        let mut probe = node.clone();
        if let Value::Array(items) = value
            && !items.is_empty()
        {
            probe.insert(key.clone(), Value::Array(Vec::new()));
            if fails(&probe).is_none() {
                for (i, item) in items.iter().enumerate() {
                    probe.insert(key.clone(), Value::Array(vec![item.clone()]));
                    if fails(&probe).is_some() {
                        return Some(index(key, i));
                    }
                }
                return Some(key.clone());
            }
            continue;
        }
        probe.remove(key);
        match fails(&probe) {
            None => return Some(key.clone()),
            Some(error)
                if error
                    .to_string()
                    .contains(&format!("missing field `{key}`")) =>
            {
                return Some(key.clone());
            }
            Some(_) => {}
        }
    }
    None
}

fn strip_node_prefixes(mut message: &str) -> &str {
    while let Some(rest) = message.strip_prefix("invalid `")
        && let Some((_, rest)) = rest.split_once("` node: ")
    {
        message = rest;
    }
    message
}

fn display_name(tag: &str) -> &str {
    CONSTRUCTORS
        .iter()
        .find(|spec| spec.tag == Some(tag))
        .map_or(tag, |spec| spec.name)
}

fn check_tree(wire: &Value, budget: &mut Budget, depth: usize) -> Result<(), String> {
    budget.node(depth)?;
    let children = |container: &Value, budget: &mut Budget| {
        if let Some(items) = container["children"].as_array() {
            for child in items {
                check_tree(child, budget, depth + 1)?;
            }
        }
        Ok::<(), String>(())
    };
    match wire["type"].as_str() {
        Some("stack" | "grid" | "scroll" | "card" | "list") => children(wire, budget)?,
        Some("tabs") => {
            if let Some(tabs) = wire["tabs"].as_array() {
                for tab in tabs {
                    children(tab, budget)?;
                }
            }
        }
        Some("list_item") if !wire["leading"].is_null() => {
            check_tree(&wire["leading"], budget, depth + 1)?;
        }
        _ => {}
    }
    Ok(())
}

impl Expr {
    /// The wire value, recording where each constructor call starts so decode
    /// errors can point back into the source.
    fn wire(
        self,
        path: &str,
        source: &str,
        spans: &mut Vec<(String, usize)>,
    ) -> Result<Value, String> {
        match self.kind {
            ExprKind::Literal(value) => Ok(value),
            ExprKind::Array(items) => items
                .into_iter()
                .enumerate()
                .map(|(i, item)| item.wire(&index(path, i), source, spans))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            ExprKind::Object(fields) => fields
                .into_iter()
                .map(|(name, value)| {
                    let value = value.wire(&child(path, &name), source, spans)?;
                    Ok((name, value))
                })
                .collect::<Result<Map<_, _>, String>>()
                .map(Value::Object),
            ExprKind::Call(spec, args) => {
                let path = child(path, spec.name);
                spans.push((path.clone(), self.at));
                wire_call(spec, args, &path, self.at, source, spans)
            }
        }
    }
}

fn wire_call(
    spec: &Constructor,
    mut args: Vec<Expr>,
    path: &str,
    at: usize,
    source: &str,
    spans: &mut Vec<(String, usize)>,
) -> Result<Value, String> {
    let expected = spec.args.len();
    let (options, options_at) = match args.len().checked_sub(expected) {
        Some(0) => (Vec::new(), at),
        Some(1) => match args.pop() {
            Some(Expr {
                at,
                kind: ExprKind::Object(fields),
            }) => (fields, at),
            Some(other) => {
                return Err(located(
                    source,
                    path,
                    "trailing properties must be an object",
                    other.at,
                ));
            }
            None => unreachable!("one argument past the positional ones"),
        },
        _ => {
            return Err(located(
                source,
                path,
                format_args!(
                    "expects {expected} positional arguments ({}) and optional properties, got {}",
                    spec.args.join(", "),
                    args.len()
                ),
                at,
            ));
        }
    };
    let mut fields = Map::new();
    if let Some(tag) = spec.tag {
        fields.insert("type".into(), Value::String(tag.into()));
    }
    for (&key, arg) in spec.args.iter().zip(args) {
        let mut value = arg.wire(&child(path, key), source, spans)?;
        if key == "on_press" && value.is_string() {
            value = json!({"action":value});
        }
        fields.insert(key.into(), value);
    }
    for (key, expr) in options {
        if key == "type" || fields.contains_key(&key) {
            return Err(located(
                source,
                path,
                format_args!("cannot override property {key:?}"),
                options_at,
            ));
        }
        let value = expr.wire(&child(path, &key), source, spans)?;
        fields.insert(key, value);
    }
    Ok(Value::Object(fields))
}

struct Parser<'a> {
    source: &'a str,
    rest: &'a str,
    budget: Budget,
}

impl Parser<'_> {
    fn offset(&self) -> usize {
        self.source.len() - self.rest.len()
    }

    fn fail(&self, path: &str, message: impl Display) -> String {
        located(self.source, path, message, self.offset())
    }

    fn found(&self) -> String {
        quote(self.rest)
    }

    fn next(&mut self) -> Option<char> {
        self.rest = self.rest.trim_start();
        self.rest.chars().next()
    }

    fn take(&mut self, symbol: char) -> bool {
        if self.next() != Some(symbol) {
            return false;
        }
        self.rest = &self.rest[symbol.len_utf8()..];
        true
    }

    fn symbol(&mut self, path: &str, symbol: char) -> Result<(), String> {
        if self.take(symbol) {
            Ok(())
        } else {
            Err(self.fail(
                path,
                format_args!("expected '{symbol}', found {}", self.found()),
            ))
        }
    }

    fn literal<T: serde::de::DeserializeOwned>(&mut self, path: &str) -> Result<T, String> {
        self.next();
        let start = self.offset();
        let mut values = serde_json::Deserializer::from_str(self.rest).into_iter::<T>();
        match values.next() {
            None => Err(self.fail(path, "expected a JSON value, found end of input")),
            Some(Err(error)) => Err(json_error(self.source, path, start, &error)),
            Some(Ok(value)) => {
                self.rest = &self.rest[values.byte_offset()..];
                Ok(value)
            }
        }
    }

    fn sequence<T>(
        &mut self,
        path: &str,
        end: char,
        mut item: impl FnMut(&mut Self, usize) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        let mut items = Vec::new();
        if self.take(end) {
            return Ok(items);
        }
        loop {
            self.next();
            let start = self.offset();
            items.push(item(self, items.len())?);
            let after = quote(&self.source[start..self.offset()]);
            if self.take(end) {
                return Ok(items);
            }
            if !self.take(',') {
                return Err(self.fail(
                    path,
                    format_args!(
                        "expected ',' or '{end}' after {after}, found {}",
                        self.found()
                    ),
                ));
            }
        }
    }

    fn expr(&mut self, path: &str, syntax_depth: usize, node_depth: usize) -> Result<Expr, String> {
        if syntax_depth > 4 * self.budget.limits.max_depth {
            return Err(self.fail(path, "Express syntax depth exceeded"));
        }
        let next = self.next();
        let at = self.offset();
        let kind = match next {
            Some('[') => {
                self.symbol(path, '[')?;
                ExprKind::Array(self.sequence(path, ']', |parser, i| {
                    parser.expr(&index(path, i), syntax_depth + 1, node_depth)
                })?)
            }
            Some('{') => {
                self.symbol(path, '{')?;
                ExprKind::Object(self.sequence(path, '}', |parser, _| {
                    let key = parser.literal::<String>(path)?;
                    let field = child(path, &key);
                    parser.symbol(&field, ':')?;
                    Ok((key, parser.expr(&field, syntax_depth + 1, node_depth)?))
                })?)
            }
            Some(c) if c.is_ascii_uppercase() => return self.call(path, syntax_depth, node_depth),
            Some('"') => ExprKind::Literal(Value::String(self.literal(path)?)),
            _ => {
                let token = self
                    .rest
                    .split(|c: char| c.is_whitespace() || ",)]}".contains(c))
                    .next()
                    .unwrap_or("");
                let value = serde_json::from_str(token).map_err(|_| {
                    let found = if token.is_empty() {
                        self.found()
                    } else {
                        format!("{token:?}")
                    };
                    self.fail(
                        path,
                        format_args!(
                            "invalid value {found}; use a JSON number, true, false, null, \"string\", [list], {{object}} or Constructor(...)"
                        ),
                    )
                })?;
                self.rest = &self.rest[token.len()..];
                ExprKind::Literal(value)
            }
        };
        Ok(Expr { at, kind })
    }

    fn call(
        &mut self,
        path: &str,
        syntax_depth: usize,
        mut node_depth: usize,
    ) -> Result<Expr, String> {
        let at = self.offset();
        let length = self
            .rest
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        let (name, rest) = self.rest.split_at(length);
        let Some(spec) = CONSTRUCTORS.iter().find(|spec| spec.name == name) else {
            return Err(self.fail(
                path,
                format_args!(
                    "unknown Express constructor {name:?}; constructors: {}",
                    names()
                ),
            ));
        };
        let node = child(path, spec.name);
        if spec.tag.is_some() {
            node_depth += 1;
            self.budget
                .node(node_depth)
                .map_err(|error| located(self.source, &node, error, at))?;
        }
        self.rest = rest;
        self.symbol(&node, '(')?;
        let args = self.sequence(&node, ')', |parser, i| {
            let arg = spec.args.get(i).copied().unwrap_or("properties");
            parser.expr(&child(&node, arg), syntax_depth + 1, node_depth)
        })?;
        Ok(Expr {
            at,
            kind: ExprKind::Call(spec, args),
        })
    }
}
