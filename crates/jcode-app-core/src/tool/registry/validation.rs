use super::Tool;
use jsonschema::{ValidationError, Validator};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub(super) enum Contract {
    Builtin,
    Sdk,
    #[cfg(test)]
    Advertised,
}

type Compiled = OnceLock<Option<Prepared>>;

/// A compiled validator and the adapted schema its error pointers refer to.
struct Prepared {
    validator: Validator,
    schema: Value,
}

#[derive(Default)]
pub(super) struct Validators(Mutex<HashMap<Definition, Arc<Compiled>>>);

impl Validators {
    pub(super) fn check_builtin(
        &self,
        tool: &dyn Tool,
        name: &str,
        input: &Value,
    ) -> Result<(), Rejection> {
        self.check(
            name,
            builtin_definition(tool, name),
            Contract::Builtin,
            input,
        )
    }
}

#[derive(Hash, Eq, PartialEq)]
struct Definition {
    name: String,
    schema: Arc<Value>,
    contract: Contract,
}

pub(super) fn builtin_definition(tool: &dyn Tool, name: &str) -> Value {
    if name == "selfdev" {
        // Self-development sessions get the expanded action list. The tool
        // itself still checks the session before any action that needs it.
        jcode_tool_core::ensure_intent_in_schema(super::selfdev::SelfDevTool::schema_for(true))
    } else {
        tool.to_definition().input_schema
    }
}

impl Validators {
    pub(super) fn check(
        &self,
        name: &str,
        schema: impl Into<Arc<Value>>,
        contract: Contract,
        input: &Value,
    ) -> Result<(), Rejection> {
        self.check_status(name, schema, contract, input).map(|_| ())
    }

    /// `false` indicates that the definition could not be compiled.
    pub(super) fn check_status(
        &self,
        name: &str,
        schema: impl Into<Arc<Value>>,
        contract: Contract,
        input: &Value,
    ) -> Result<bool, Rejection> {
        let schema = schema.into();
        let definition = Definition {
            name: name.to_owned(),
            schema: schema.clone(),
            contract,
        };
        let cached = {
            let mut cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
            Arc::clone(cache.entry(definition).or_default())
        };
        // Compile outside the map lock. The same definition still builds and
        // logs at most once across concurrent subcalls or failed compilations.
        let validator = cached.get_or_init(|| {
            let mut schema = schema.as_ref().clone();
            prepare(&mut schema, name, contract);
            match jsonschema::validator_for(&schema) {
                Ok(validator) => Some(Prepared { validator, schema }),
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Tool schema for '{name}' could not compile. Skipping argument validation (rule {}).",
                        error.kind().keyword()
                    ));
                    None
                }
            }
        });
        let Some(Prepared { validator, schema }) = validator else {
            return Ok(false);
        };
        let input = match contract {
            Contract::Builtin => legacy_input(name, input),
            _ => Cow::Borrowed(input),
        };
        validator.validate(&input).map_err(|error| {
            let rejection = Rejection::from(error).with_bounds(schema);
            let example = match name {
                "agentgrep" => Some(super::agentgrep::example_for_mode(
                    input["mode"].as_str().unwrap_or_default(),
                )),
                "read" => Some(super::read::ARGUMENT_EXAMPLE),
                "todo" if rejection.at_argument("phases") => {
                    Some(super::todo::PHASE_ARGUMENT_EXAMPLE)
                }
                _ => None,
            };
            rejection.with_example(example)
        })?;
        Ok(true)
    }
}

// Remove null only from declared optional properties whose original schema rejects null.
pub(super) fn normalize_optional_nulls(input: &mut Value, schema: &Value) {
    let schema = selected_branch(input, schema);
    match input {
        Value::Object(fields) => {
            let Some(properties) = schema["properties"].as_object() else {
                return;
            };
            let required = schema["required"].as_array();
            fields.retain(|key, value| {
                let Some(property) = properties.get(key) else {
                    return true;
                };
                if value.is_null() {
                    required.is_some_and(|keys| keys.iter().any(|name| name.as_str() == Some(key)))
                        || !forbids_null(property)
                } else {
                    normalize_optional_nulls(value, property);
                    true
                }
            });
        }
        Value::Array(items) => {
            for (index, value) in items.iter_mut().enumerate() {
                let item = schema["prefixItems"].get(index).or_else(|| {
                    let items = schema.get("items")?;
                    if items.is_array() {
                        items.get(index)
                    } else {
                        Some(items)
                    }
                });
                if let Some(item) = item {
                    normalize_optional_nulls(value, item);
                }
            }
        }
        _ => {}
    }
}

fn forbids_null(schema: &Value) -> bool {
    match &schema["type"] {
        Value::String(kind) if kind != "null" => true,
        Value::Array(kinds) if !kinds.iter().any(|kind| kind == "null") => true,
        _ => jsonschema::validator_for(schema)
            .is_ok_and(|validator| !validator.is_valid(&Value::Null)),
    }
}

fn selected_branch<'a>(input: &Value, schema: &'a Value) -> &'a Value {
    let Some(branches) = schema["oneOf"]
        .as_array()
        .or_else(|| schema["anyOf"].as_array())
    else {
        return schema;
    };
    if !input.is_object() && !input.is_array() {
        return schema;
    }
    let mut matches = branches.iter().filter(|branch| {
        let mut permissive = (*branch).clone();
        adapt(&mut permissive, true);
        jsonschema::validator_for(&permissive).is_ok_and(|validator| validator.is_valid(input))
    });
    match (matches.next(), matches.next()) {
        (Some(branch), None) => branch,
        _ => schema,
    }
}

fn prepare(schema: &mut Value, name: &str, contract: Contract) {
    #[cfg(test)]
    if contract == Contract::Advertised {
        return;
    }
    let shared_intent = contract == Contract::Builtin;
    if shared_intent {
        legacy_schema(name, schema);
    }
    let strict_nullable = shared_intent
        || jcode_provider_core::openai_schema::schema_supports_strict(
            &jcode_provider_core::openai_schema::openai_compatible_schema(schema),
        );
    adapt(schema, strict_nullable);
    if let Some(root) = schema.as_object_mut() {
        let is_object = root.get("type").and_then(Value::as_str) == Some("object")
            || root.contains_key("properties");
        if !is_object {
            return;
        }
        if shared_intent
            && let Some(required) = root.get_mut("required").and_then(Value::as_array_mut)
        {
            required.retain(|field| field != "intent");
        }
        if let Some(properties) = root
            .entry("properties")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        {
            properties
                .entry(jcode_tool_core::ACCEPT_LARGE_OUTPUT_KEY)
                .or_insert(Value::Bool(true));
        }
    }
}

fn legacy_schema(name: &str, schema: &mut Value) {
    match name {
        "batch"
            if schema
                .pointer("/properties/tool_calls/items/properties/tool")
                .is_some() =>
        {
            let item = &mut schema["properties"]["tool_calls"]["items"];
            item.as_object_mut()
                .expect("batch item schema")
                .remove("required");
            item["anyOf"] = json!([
                {"required":["tool"]},
                {"required":["name"], "properties":{"name":{"type":"string"}}}
            ]);
        }
        "edit" if schema.pointer("/properties/edits/items").is_some() => {
            schema["required"] = json!(["file_path"]);
            schema["properties"]["old_string"] = json!({"type":"string"});
            schema["properties"]["new_string"] = json!({"type":"string"});
            let replace_all = json!({"anyOf":[{"type":["boolean","integer"]}, {"type":"string", "pattern":"(?i)^\\s*(true|false|yes|no|y|n|0|1)?\\s*$"}]});
            schema["properties"]["replace_all"] = replace_all.clone();
            schema["properties"]["edits"]["items"]["properties"]["replace_all"] = replace_all;
            schema["anyOf"] = json!([
                {"required":["edits"], "properties":{"edits":{"type":"array"}}},
                {"required":["old_string","new_string"], "properties":{"old_string":{"type":"string"},"new_string":{"type":"string"}}}
            ]);
        }
        "codemode" if schema.pointer("/properties/code").is_some() => {
            let fields = ["code", "script", "source", "js"];
            schema["required"] = json!([]);
            for alias in &fields[1..] {
                schema["properties"][*alias] = json!({"type":"string"});
            }
            schema["anyOf"] = Value::Array(
                fields
                    .into_iter()
                    .map(|field| {
                        json!({
                            "required":[field], "properties":{(field): {"type":"string"}}
                        })
                    })
                    .collect(),
            );
        }
        "swarm"
            if let Some(actions) = schema
                .pointer_mut("/properties/action/enum")
                .and_then(Value::as_array_mut) =>
        {
            actions.extend(
                super::communicate::LEGACY_SWARM_ACTIONS
                    .iter()
                    .map(|action| json!(action)),
            );
        }
        "todo"
            if schema
                .pointer("/properties/add/items/properties/name")
                .is_some() =>
        {
            let add = &mut schema["properties"]["add"]["items"];
            add["required"] = json!(["status", "priority"]);
            add["anyOf"] = json!([{"required":["name"]}, {"required":["id", "content"]}]);
            for (field, kind) in [
                ("id", "string"),
                ("content", "string"),
                ("details", "string"),
                ("group", "string"),
                ("stage", "integer"),
                ("wave", "integer"),
                ("lane_after", "array"),
            ] {
                add["properties"][field] = json!({"type":kind});
            }
            schema["properties"]["plan"]["required"] = json!(["user_intention"]);
            // Existing goals are merged with the stored assessment. Older
            // updates omitted fields that are required on the current wire.
            schema["properties"]["goals"]["items"]["required"] = json!([]);
        }
        _ => {}
    }
}

fn legacy_input<'a>(name: &str, input: &'a Value) -> Cow<'a, Value> {
    match name {
        "swarm" if let Some(action) = input.get("action").and_then(Value::as_str) => {
            let canonical = super::communicate::canonical_swarm_action(action);
            if canonical != action {
                let mut normalized = input.clone();
                normalized["action"] = json!(canonical);
                return Cow::Owned(normalized);
            }
        }
        "todo" => return Cow::Owned(super::todo::validation_input(input.clone())),
        _ => {}
    }
    Cow::Borrowed(input)
}

fn adapt(schema: &mut Value, nullable: bool) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    let required: HashSet<String> = node
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    for (keyword, child) in node.iter_mut() {
        match keyword.as_str() {
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                if let Some(children) = child.as_object_mut() {
                    for (name, property) in children {
                        adapt(property, nullable);
                        if nullable
                            && keyword == "properties"
                            && !required.contains(name)
                            && property.is_object()
                        {
                            *property = jcode_provider_core::openai_schema::make_schema_nullable(
                                property.take(),
                            );
                            if let Some(choices) =
                                property.get_mut("enum").and_then(Value::as_array_mut)
                                && !choices.contains(&Value::Null)
                            {
                                choices.push(Value::Null);
                            }
                        }
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Some(children) = child.as_array_mut() {
                    for child in children {
                        adapt(child, nullable);
                    }
                }
            }
            "items" => {
                if let Some(items) = child.as_array_mut() {
                    for item in items {
                        adapt(item, nullable);
                    }
                } else {
                    adapt(child, nullable);
                }
            }
            "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "additionalProperties"
            | "propertyNames"
            | "unevaluatedProperties"
            | "unevaluatedItems" => adapt(child, nullable),
            _ => {}
        }
    }
}

#[derive(Debug)]
pub(super) struct Rejection {
    pointer: String,
    schema_pointer: String,
    keyword: String,
    /// The allowed range when a numeric bound was violated.
    bounds: Option<String>,
    example: Option<&'static str>,
}

impl From<ValidationError<'_>> for Rejection {
    fn from(error: ValidationError<'_>) -> Self {
        Self {
            pointer: match error.kind() {
                jsonschema::error::ValidationErrorKind::Required { property } => {
                    let name = property
                        .as_str()
                        .unwrap_or_default()
                        .replace('~', "~0")
                        .replace('/', "~1");
                    format!("{}/{}", error.instance_path(), name)
                }
                _ => error.instance_path().to_string(),
            },
            schema_pointer: error.schema_path().to_string(),
            keyword: error.kind().keyword().to_owned(),
            bounds: None,
            example: None,
        }
    }
}

impl Rejection {
    fn at_argument(&self, name: &str) -> bool {
        self.pointer
            .strip_prefix('/')
            .and_then(|path| path.split('/').next())
            == Some(name)
    }

    /// Name every numeric bound beside the violated one, so a caller can fix
    /// the value in one retry. Bounds come from the schema, never the input.
    fn with_bounds(mut self, schema: &Value) -> Self {
        const BOUNDS: [(&str, &str); 4] = [
            ("minimum", "at least"),
            ("exclusiveMinimum", "greater than"),
            ("maximum", "at most"),
            ("exclusiveMaximum", "less than"),
        ];
        if !BOUNDS.iter().any(|(keyword, _)| *keyword == self.keyword) {
            return self;
        }
        let Some(node) = self
            .schema_pointer
            .rsplit_once('/')
            .and_then(|(parent, _)| schema.pointer(parent))
        else {
            return self;
        };
        let parts: Vec<String> = BOUNDS
            .iter()
            .filter_map(|(keyword, phrase)| {
                let limit = node.get(*keyword).filter(|limit| limit.is_number())?;
                Some(format!("{phrase} {limit}"))
            })
            .collect();
        self.bounds = (!parts.is_empty()).then(|| parts.join(" and "));
        self
    }

    fn with_example(mut self, example: Option<&'static str>) -> Self {
        self.example = example;
        self
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Invalid tool arguments at JSON pointer {:?}: violates '{}' (schema pointer {:?})",
            self.pointer, self.keyword, self.schema_pointer
        )?;
        if let Some(bounds) = &self.bounds {
            write!(f, "; allowed values are {bounds}")?;
        }
        if let Some(example) = self.example {
            write!(f, "\nExample: {example}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Rejection {}

#[cfg(test)]
#[path = "tests/validation.rs"]
mod tests;

#[cfg(test)]
#[test]
fn journal_todo_phase_rejection_provides_an_accepted_example() {
    let validators = Validators::default();
    let tool = super::todo::TodoTool::new();
    let malformed = serde_json::json!({"phases":[{"lanes":[]}],"intent":"Set plan"});
    let error = validators
        .check_builtin(&tool, "todo", &malformed)
        .unwrap_err();
    let text = error.to_string();
    let example = text
        .split_once("\nExample: ")
        .expect("phase repair example")
        .1;
    let fixed: Value = serde_json::from_str(example).unwrap();
    validators.check_builtin(&tool, "todo", &fixed).unwrap();
}
