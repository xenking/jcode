use crate::validate::Limits;
use crate::view::View;
use serde_json::{Map, Value, json};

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

enum Expr {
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

pub(super) fn compile(source: &str) -> Result<View, String> {
    let mut parser = Parser {
        rest: source,
        budget: Budget::new(),
    };
    let expression = parser.expr(0, 0)?;
    let Expr::Call(spec, _) = &expression else {
        return Err("expected an Express constructor".into());
    };
    let tag = spec.tag.ok_or("Tab can only be used inside Tabs")?;
    if parser.next().is_some() {
        return Err("unexpected trailing input".into());
    }
    let mut view = decode(expression.wire()?)?;
    if matches!(tag, "markdown" | "session_tasks") && view.key.is_none() {
        view.key = Some("root".into());
    }
    if tag == "session_tasks" && view.fallback.is_none() {
        view.fallback = Some("Live tasks require a compatible Jcode Desktop transcript.".into());
    }
    Ok(view)
}

pub(super) fn decode(wire: Value) -> Result<View, String> {
    // JSON properties and legacy Form can contain nodes without constructor calls.
    check_tree(&wire, &mut Budget::new(), 1)?;
    serde_json::from_value(wire).map_err(|error| error.to_string())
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
    fn wire(self) -> Result<Value, String> {
        match self {
            Self::Literal(value) => Ok(value),
            Self::Array(items) => items
                .into_iter()
                .map(Self::wire)
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            Self::Object(fields) => fields
                .into_iter()
                .map(|(name, value)| Ok((name, value.wire()?)))
                .collect::<Result<Map<_, _>, _>>()
                .map(Value::Object),
            Self::Call(spec, args) => wire_call(spec, args),
        }
    }
}

fn wire_call(spec: &Constructor, mut args: Vec<Expr>) -> Result<Value, String> {
    let expected = spec.args.len();
    let options = match args.len().checked_sub(expected) {
        Some(0) => Vec::new(),
        Some(1) => match args.pop() {
            Some(Expr::Object(fields)) => fields,
            _ => return Err(format!("{}: trailing options must be an object", spec.name)),
        },
        _ => {
            return Err(format!(
                "{} expects {expected} positional arguments and optional properties",
                spec.name
            ));
        }
    };
    let mut fields = Map::new();
    if let Some(tag) = spec.tag {
        fields.insert("type".into(), Value::String(tag.into()));
    }
    for (&key, arg) in spec.args.iter().zip(args) {
        let mut value = arg.wire()?;
        if key == "on_press" && value.is_string() {
            value = json!({"action":value});
        }
        fields.insert(key.into(), value);
    }
    for (key, expr) in options {
        if key == "type" || fields.contains_key(&key) {
            return Err(format!("{}: cannot override property {key:?}", spec.name));
        }
        fields.insert(key, expr.wire()?);
    }
    Ok(Value::Object(fields))
}

struct Parser<'a> {
    rest: &'a str,
    budget: Budget,
}

impl Parser<'_> {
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

    fn symbol(&mut self, symbol: char) -> Result<(), String> {
        if self.take(symbol) {
            Ok(())
        } else {
            Err(format!("expected {symbol:?} in Express"))
        }
    }

    fn literal<T: serde::de::DeserializeOwned>(&mut self) -> Result<T, String> {
        self.next();
        let mut values = serde_json::Deserializer::from_str(self.rest).into_iter::<T>();
        let value = values
            .next()
            .ok_or("expected a JSON value")?
            .map_err(|error| error.to_string())?;
        self.rest = &self.rest[values.byte_offset()..];
        Ok(value)
    }

    fn sequence<T>(
        &mut self,
        end: char,
        mut item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        let mut items = Vec::new();
        if self.take(end) {
            return Ok(items);
        }
        loop {
            items.push(item(self)?);
            if self.take(end) {
                return Ok(items);
            }
            self.symbol(',')?;
        }
    }

    fn expr(&mut self, syntax_depth: usize, node_depth: usize) -> Result<Expr, String> {
        if syntax_depth > 4 * self.budget.limits.max_depth {
            return Err("Express syntax depth exceeded".into());
        }
        let nested = |p: &mut Self| p.expr(syntax_depth + 1, node_depth);
        match self.next() {
            Some('[') => {
                self.symbol('[')?;
                self.sequence(']', nested).map(Expr::Array)
            }
            Some('{') => {
                self.symbol('{')?;
                self.sequence('}', |parser| {
                    let key = parser.literal::<String>()?;
                    parser.symbol(':')?;
                    Ok((key, nested(parser)?))
                })
                .map(Expr::Object)
            }
            Some(c) if c.is_ascii_uppercase() => self.call(syntax_depth, node_depth),
            Some('"') => self
                .literal::<String>()
                .map(|s| Expr::Literal(Value::String(s))),
            _ => {
                let length = self
                    .rest
                    .find([',', ')', ']', '}'])
                    .unwrap_or(self.rest.len());
                let (atom, rest) = self.rest.split_at(length);
                let value = serde_json::from_str(atom).map_err(|error| error.to_string())?;
                self.rest = rest;
                Ok(Expr::Literal(value))
            }
        }
    }

    fn call(&mut self, syntax_depth: usize, mut node_depth: usize) -> Result<Expr, String> {
        let length = self
            .rest
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        let (name, rest) = self.rest.split_at(length);
        let spec = CONSTRUCTORS
            .iter()
            .find(|spec| spec.name == name)
            .ok_or_else(|| format!("unknown Express constructor {name:?}; use action=catalog"))?;
        if spec.tag.is_some() {
            node_depth += 1;
            self.budget.node(node_depth)?;
        }
        self.rest = rest;
        self.symbol('(')?;
        let args = self.sequence(')', |parser| parser.expr(syntax_depth + 1, node_depth))?;
        Ok(Expr::Call(spec, args))
    }
}
