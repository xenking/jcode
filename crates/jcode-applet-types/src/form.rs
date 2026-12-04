//! Field definitions embedded in native view nodes, shared by hosts and submitters.

use crate::view::{NodeKind, SelectOption, View};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

pub type FieldValues = BTreeMap<String, Value>;

const MAX_FIELDS: usize = 20;
const MAX_TEXT: usize = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMode {
    #[default]
    Default,
    Number,
    Multiple,
    Dropdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldProps {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "is_default_mode")]
    pub mode: FieldMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
}

fn is_default_mode(mode: &FieldMode) -> bool {
    *mode == FieldMode::Default
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind<'a> {
    Text {
        multiline: bool,
    },
    Number,
    Toggle,
    Choice {
        options: &'a [SelectOption],
        multiple: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub id: &'a str,
    pub props: &'a FieldProps,
    pub kind: FieldKind<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldError {
    pub field_id: String,
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field_id, self.message)
    }
}

impl std::error::Error for FieldError {}

impl Field<'_> {
    fn error(self, message: impl Into<String>) -> FieldError {
        FieldError {
            field_id: self.id.to_owned(),
            message: message.into(),
        }
    }

    pub fn initial(self) -> Option<Value> {
        self.props.default.clone().or_else(|| match self.kind {
            FieldKind::Toggle => Some(Value::Bool(false)),
            _ => None,
        })
    }

    fn empty(self, value: &Value) -> bool {
        match self.kind {
            FieldKind::Text { .. } => value.as_str().is_some_and(|text| text.trim().is_empty()),
            FieldKind::Choice { multiple: true, .. } => value.as_array().is_some_and(Vec::is_empty),
            _ => false,
        }
    }

    fn validate(self, value: &Value) -> Result<(), FieldError> {
        if self.empty(value) {
            return if self.props.required {
                Err(self.error("Required"))
            } else {
                Ok(())
            };
        }
        match self.kind {
            FieldKind::Text { multiline } => {
                let text = value.as_str().ok_or_else(|| self.error("Enter text"))?;
                if !multiline && text.contains(['\n', '\r']) {
                    return Err(self.error("Enter one line of text"));
                }
                let length = text.chars().count();
                if let Some(min) = self.props.min_length.filter(|min| length < *min) {
                    return Err(self.error(format!("Enter at least {min} characters")));
                }
                let max = self.props.max_length.unwrap_or(MAX_TEXT);
                if length > max {
                    return Err(self.error(format!("Enter no more than {max} characters")));
                }
            }
            FieldKind::Number => {
                let number = value.as_f64().ok_or_else(|| self.error("Enter a number"))?;
                if let Some(min) = self
                    .props
                    .min
                    .as_ref()
                    .filter(|n| n.as_f64().is_some_and(|n| number < n))
                {
                    return Err(self.error(format!("Enter a number at least {min}")));
                }
                if let Some(max) = self
                    .props
                    .max
                    .as_ref()
                    .filter(|n| n.as_f64().is_some_and(|n| number > n))
                {
                    return Err(self.error(format!("Enter a number at most {max}")));
                }
            }
            FieldKind::Toggle => {
                if !value.is_boolean() {
                    return Err(self.error("Choose on or off"));
                }
            }
            FieldKind::Choice { options, multiple } => {
                let choices = if multiple {
                    value
                        .as_array()
                        .ok_or_else(|| self.error("Choose a list of options"))?
                        .as_slice()
                } else {
                    std::slice::from_ref(value)
                };
                let mut seen = HashSet::new();
                for choice in choices {
                    let choice = choice
                        .as_str()
                        .filter(|s| options.iter().any(|o| o.value == *s))
                        .ok_or_else(|| self.error("Choose an offered option"))?;
                    if !seen.insert(choice) {
                        return Err(self.error("Choose each option only once"));
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn fields(view: &View) -> Result<Vec<Field<'_>>, FieldError> {
    fn visit<'a>(node: &'a View, out: &mut Vec<Field<'a>>) -> Result<(), FieldError> {
        if let Some(props) = node.field.as_deref() {
            use FieldMode::*;
            let (id, kind) = match (&node.kind, props.mode) {
                (
                    NodeKind::Input {
                        bind, multiline, ..
                    },
                    Default,
                ) => (
                    bind,
                    FieldKind::Text {
                        multiline: *multiline,
                    },
                ),
                (
                    NodeKind::Input {
                        bind,
                        multiline: false,
                        ..
                    },
                    Number,
                ) => (bind, FieldKind::Number),
                (NodeKind::Toggle { bind, .. }, Default) => (bind, FieldKind::Toggle),
                (NodeKind::Select { bind, options, .. }, Default | Multiple | Dropdown) => (
                    bind,
                    FieldKind::Choice {
                        options,
                        multiple: props.mode == Multiple,
                    },
                ),
                _ => {
                    return Err(FieldError {
                        field_id: props.label.clone(),
                        message: "Field mode does not match the widget".into(),
                    });
                }
            };
            let field = Field { id, props, kind };
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            {
                return Err(
                    field.error("Use a field ID of 1-64 letters, digits, underscores or hyphens")
                );
            }
            if out.iter().any(|f| f.id == id) {
                return Err(field.error("Duplicate field ID"));
            }
            if out.len() == MAX_FIELDS {
                return Err(field.error(format!("Use at most {MAX_FIELDS} fields")));
            }
            if props.label.trim().is_empty() || props.label.len() > 256 {
                return Err(field.error("Use a label of 1-256 bytes"));
            }
            if (props.min.is_some() || props.max.is_some()) && kind != FieldKind::Number {
                return Err(field.error("Only number fields can set min or max"));
            }
            if (props.min_length.is_some() || props.max_length.is_some())
                && !matches!(kind, FieldKind::Text { .. })
            {
                return Err(field.error("Only text fields can set length bounds"));
            }
            if let (Some(min), Some(max)) = (&props.min, &props.max)
                && min.as_f64() > max.as_f64()
            {
                return Err(field.error("min must not exceed max"));
            }
            let max_length = props.max_length.unwrap_or(MAX_TEXT);
            if max_length > MAX_TEXT || props.min_length.is_some_and(|min| min > max_length) {
                return Err(field.error(format!("Invalid length bounds (limit {MAX_TEXT})")));
            }
            if let FieldKind::Choice { options, .. } = kind {
                let mut seen = HashSet::new();
                if options.is_empty()
                    || options.len() > 100
                    || options.iter().any(|o| {
                        o.value.trim().is_empty()
                            || o.label.trim().is_empty()
                            || o.value.len() > 256
                            || o.label.len() > 256
                            || !seen.insert(&o.value)
                    })
                {
                    return Err(
                        field.error("Provide 1-100 labeled options with unique, nonempty values")
                    );
                }
            }
            if let Some(default) = &props.default {
                field
                    .validate(default)
                    .map_err(|error| field.error(format!("Invalid default: {}", error.message)))?;
            }
            out.push(field);
        }
        for child in node.children() {
            visit(child, out)?;
        }
        Ok(())
    }

    let mut out = Vec::new();
    visit(view, &mut out)?;
    Ok(out)
}

/// Validates an explicit submission. An absent value never silently picks an
/// agent-specified default. Clients may show and submit defaults as drafts.
pub fn validate_values(
    fields: &[Field<'_>],
    values: FieldValues,
) -> Result<FieldValues, FieldError> {
    for id in values.keys() {
        if !fields.iter().any(|field| field.id == id) {
            return Err(FieldError {
                field_id: id.clone(),
                message: "Unknown field".into(),
            });
        }
    }
    let mut values = values;
    for field in fields {
        match values.get(field.id) {
            Some(value) => {
                field.validate(value)?;
                if field.empty(value) {
                    values.remove(field.id);
                }
            }
            None if field.props.required => return Err(field.error("Required")),
            None => {}
        }
    }
    Ok(values)
}
