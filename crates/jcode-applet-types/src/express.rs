//! A bounded expression language for native applet views.
//!
//! A program is one `root = Constructor(...)` assignment. Arguments are JSON
//! values or nested constructors. There are no variables or evaluation.

mod tree;

use crate::view::{Action, ButtonVariant, Node, NodeKind, TextStyle, Tone, View};
use serde_json::{Value, json};

const MAX_SOURCE_BYTES: usize = 64 * 1024;

pub const TOOL_HINT: &str = "Use a native Jcode Desktop widget instead of text when the owner will act on it: \
a choice, a form, a table or progress to watch. express is compact: \
root = Card(\"Deploy\", [Text(\"Ready?\"), Button(\"Ship\", \"ship\")]); wait=true returns the click. \
Also Stack, Input, Select, Toggle, Table, Progress, List; action=catalog lists all.";

// The catalog advertises exactly the calls this dispatcher accepts.
macro_rules! catalog {
    ($($name:ident($($arg:ident),+) => $expand:ident);+ $(;)?) => {

        const MACRO_SIGNATURES: &str = concat!(
            "Form(nodes), ",
            $(stringify!($name), "(", stringify!($($arg),+), "), ",)+
        );

        fn expand(name: &str, parser: &mut Parser<'_>) -> Result<Option<View>, String> {
            match name {
                "Form" => form(parser).map(Some),
                $(stringify!($name) => {
                    $(let $arg = parser.string(concat!(stringify!($name), " ", stringify!($arg)))?;)+
                    $expand([$($arg),+]).map(Some)
                },)+
                _ => Ok(None),
            }
        }
    }
}

fn form(parser: &mut Parser<'_>) -> Result<View, String> {
    parser.whitespace();
    let start = parser.offset();
    let mut json = serde_json::Deserializer::from_str(parser.rest).into_iter::<Vec<Value>>();
    let children = json
        .next()
        .ok_or_else(|| parser.fail("Form", "expected an array of native nodes"))?
        .map_err(|error| tree::json_error(parser.source, "Form", start, &error))?;
    parser.rest = &parser.rest[json.byte_offset()..];
    let at = tree::position(parser.source, start);
    tree::decode_located(
        json!({"type":"stack", "key":"root", "gap":"md", "children":children}),
        |_| Some(at.clone()),
    )
}

catalog! {
    ReviewChange(title, body, change_id) => review;
    GreetingButton(label, event, recipient) => greeting;
}

/// Authoring signatures for the same View schema accepted by `compile_express`.
pub fn catalog() -> String {
    let signatures = tree::signatures().collect::<Vec<_>>().join(", ");
    format!(
        "Legacy macros: {}.\nConstructors: {signatures}.\n\
        Use root = Card(\"Progress\", [Text(\"Indexing\"), Button(\"Refresh\", \"status.refresh\")]). \
        Constructors accept an optional final JSON-style properties object (e.g. {{\"key\":\"refresh\"}}), \
        using the View properties below. Nested calls also work in properties. \
        Button accepts an action name or an action object.",
        MACRO_SIGNATURES.trim_end_matches(", ")
    )
}

fn review([title, body, change_id]: [String; 3]) -> Result<View, String> {
    Ok(review_change(title, body, change_id))
}

fn greeting([label, event, recipient]: [String; 3]) -> Result<View, String> {
    if !valid_action(&event) {
        return Err("invalid custom action name".into());
    }
    Ok(button(
        "root",
        label,
        ButtonVariant::Primary,
        event,
        json!({"recipient": recipient}),
    ))
}

/// Compile the documented, bounded Express subset into native keyed nodes.
pub fn compile_express(source: &str) -> Result<View, String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err("Express source exceeds 64 KiB".into());
    }
    let mut parser = Parser {
        source,
        rest: source,
        has_arg: false,
    };
    parser.whitespace();
    if !matches!(parser.identifier(), Ok("root")) {
        return Err(tree::located(
            source,
            "",
            "expected `root = Constructor(...)`",
            0,
        ));
    }
    parser.symbol('=')?;
    parser.whitespace();
    let expression = parser.rest;
    let name = parser.identifier()?;
    if !parser.rest.trim_start().starts_with('(') {
        return tree::compile(source, expression);
    }
    parser.symbol('(')?;
    let Some(view) = expand(name, &mut parser)? else {
        return tree::compile(source, expression);
    };
    parser.symbol(')')?;
    parser.whitespace();
    if !parser.rest.is_empty() {
        return Err(parser.fail(
            "",
            format_args!(
                "unexpected trailing input, found {}",
                tree::quote(parser.rest)
            ),
        ));
    }
    Ok(view)
}

fn valid_action(name: &str) -> bool {
    !name.starts_with("host.")
        && name.split('.').all(|part| {
            let mut chars = part.bytes();
            matches!(chars.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
                && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

fn button(key: &str, label: String, variant: ButtonVariant, action: String, args: Value) -> Node {
    Node::new(NodeKind::Button {
        label,
        variant,
        icon: None,
        on_press: Action { action, args },
        disabled: false,
    })
    .keyed(key)
}

fn review_change(title: String, body: String, change_id: String) -> Node {
    let args = json!({"change_id": change_id});
    Node::new(NodeKind::Card {
        title: Some(title),
        children: vec![
            Node::new(NodeKind::Text {
                text: body,
                style: TextStyle::Body,
                tone: Tone::Default,
                max_lines: None,
                selectable: true,
            })
            .keyed("body"),
            Node::new(NodeKind::Input {
                bind: "note".into(),
                placeholder: "Optional note".into(),
                multiline: true,
                on_submit: None,
            })
            .keyed("note"),
            button(
                "approve",
                "Approve".into(),
                ButtonVariant::Primary,
                "review.approve".into(),
                args.clone(),
            ),
            button(
                "request_changes",
                "Request changes".into(),
                ButtonVariant::Secondary,
                "review.request_changes".into(),
                args,
            ),
        ],
    })
    .keyed("root")
}

struct Parser<'a> {
    source: &'a str,
    rest: &'a str,
    has_arg: bool,
}

impl<'a> Parser<'a> {
    fn offset(&self) -> usize {
        self.source.len() - self.rest.len()
    }

    fn fail(&self, path: &str, message: impl std::fmt::Display) -> String {
        tree::located(self.source, path, message, self.offset())
    }

    fn whitespace(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn identifier(&mut self) -> Result<&'a str, String> {
        self.whitespace();
        let len = self
            .rest
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        if len == 0 || self.rest.as_bytes()[0].is_ascii_digit() {
            return Err(self.fail(
                "",
                format_args!(
                    "expected a constructor name, found {}",
                    tree::quote(self.rest)
                ),
            ));
        }
        let (identifier, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(identifier)
    }

    fn symbol(&mut self, symbol: char) -> Result<(), String> {
        self.whitespace();
        match self.rest.strip_prefix(symbol) {
            Some(rest) => {
                self.rest = rest;
                Ok(())
            }
            None => Err(self.fail(
                "",
                format_args!("expected '{symbol}', found {}", tree::quote(self.rest)),
            )),
        }
    }

    fn string(&mut self, path: &str) -> Result<String, String> {
        if self.has_arg {
            self.symbol(',')?;
        }
        self.has_arg = true;
        self.whitespace();
        let start = self.offset();
        if !self.rest.starts_with('"') {
            return Err(self.fail(
                path,
                format_args!("expected a JSON string, found {}", tree::quote(self.rest)),
            ));
        }
        let mut stream = serde_json::Deserializer::from_str(self.rest).into_iter::<String>();
        let value = stream
            .next()
            .ok_or_else(|| self.fail(path, "expected a JSON string"))?
            .map_err(|error| tree::json_error(self.source, path, start, &error))?;
        self.rest = &self.rest[stream.byte_offset()..];
        Ok(value)
    }
}
