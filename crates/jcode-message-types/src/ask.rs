//! Interactive `ask` tool payloads: the model asks the user 1-4 questions.

use serde::{Deserialize, Serialize};

pub const ASK_MAX_QUESTIONS: usize = 4;
pub const ASK_MIN_OPTIONS: usize = 2;
pub const ASK_MAX_OPTIONS: usize = 6;
/// Tool output returned when the user dismisses the prompt.
pub const ASK_DECLINED_MESSAGE: &str = "User declined to answer the questions.";

/// The `ask` tool's name.
pub const ASK_TOOL_NAME: &str = "ask";

/// Whether a tool call is the `ask` tool.
pub fn is_ask_tool(name: &str) -> bool {
    name == ASK_TOOL_NAME
}

/// Who a pending ask may be answered by, and how. Carried with the ask so no
/// consumer has to infer authority from the shape of its request id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    /// A question the model asked; a typed message may answer it.
    #[default]
    Question,
    /// An MCP call approval for the session's own tool call.
    McpApproval,
    /// An MCP call approval for a swarm worker, shown on its root's client.
    WorkerMcpApproval,
    /// Approval to run a call a `pre_tool` hook asked the owner about.
    HookApproval,
    /// Approval to spend on a premium worker or to nest a swarm deeper; only
    /// the owner's local UI answers.
    PremiumSpawn,
    /// Whether a message may wake a cold session.
    ColdWake,
    /// Permission for the session to read and control its local Desktop's Mac.
    ComputerUse,
}

impl AskKind {
    pub fn is_question(&self) -> bool {
        *self == Self::Question
    }

    /// Approvals only a person may answer: never the model, automation tools,
    /// key injection or a plain-text stdin reply.
    pub fn is_human_approval(self) -> bool {
        self != Self::Question
    }

    /// Only the owner's local UI, the TUI or a Desktop panel, may answer.
    pub fn is_owner_approval(self) -> bool {
        matches!(self, Self::PremiumSpawn | Self::HookApproval)
    }

    /// Chat sends never decide a human approval.
    pub fn accepts_typed_text(self) -> bool {
        self.is_question()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub question: String,
    /// Short chip label (e.g. "Auth method").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub options: Vec<AskOption>,
    #[serde(default)]
    pub multi_select: bool,
    /// Offer a free-text "Other" answer.
    #[serde(default)]
    pub allow_other: bool,
    /// Set when this question asks permission to run a tool call. Clients
    /// render the approval from it; `question` stays as the prose fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ToolApproval>,
}

/// A tool call waiting on a person's permission, carried as data so a client
/// never parses it back out of the question's prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApproval {
    /// MCP server the tool belongs to, or the Mac name for Computer use.
    pub server: String,
    /// Tool name, as the server lists it.
    pub tool: String,
    /// The arguments the call will send, minus the harness's own flags.
    pub arguments: serde_json::Value,
    /// The swarm worker that made the call, when not the session itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    /// The answers offered, in the order of the question's options.
    pub choices: Vec<ApprovalChoice>,
}

/// One answer to a tool approval. Its [`label`](Self::label) is the option
/// label a client selects to give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalChoice {
    Deny,
    AllowOnce,
    AlwaysAllowTool,
    AlwaysAllowServer,
    AllowForSession,
    NotNow,
}

impl ApprovalChoice {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Deny => "Deny",
            Self::AllowOnce => "Allow once",
            Self::AlwaysAllowTool => "Always allow this tool",
            Self::AlwaysAllowServer => "Always allow every tool on this server",
            Self::AllowForSession => "Allow for this session",
            Self::NotNow => "Not now",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        [
            Self::Deny,
            Self::AllowOnce,
            Self::AlwaysAllowTool,
            Self::AlwaysAllowServer,
            Self::AllowForSession,
            Self::NotNow,
        ]
        .into_iter()
        .find(|choice| choice.label() == label)
    }
}

/// One question's answer: chosen labels plus optional free text. An empty
/// answer at this question's position means the user skipped it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AskAnswer {
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    /// Optional notes keyed by the selected option label. Older clients omit this.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub comments: std::collections::BTreeMap<String, String>,
    /// Images attached to the free-text answer, as (media type, base64).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_images: Vec<(String, String)>,
    /// Images attached to option comments, keyed by option label.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub comment_images: std::collections::BTreeMap<String, Vec<(String, String)>>,
}

/// Client reply. `answers` is `None` when the user declined (Esc/cancel).
/// A submitted list is positional and may contain unanswered entries.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AskResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<AskAnswer>>,
    /// Native form values keyed by the View's bind IDs. An empty map is a
    /// submission, not a decline. Legacy clients send positional answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// Revision of the card the person answered. Older clients omit revision zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

pub const APPROVAL_NOTE_FIELD: &str = "approval_note";

impl AskResponse {
    pub fn approval_note(&self) -> Option<&str> {
        self.fields
            .as_ref()?
            .get(APPROVAL_NOTE_FIELD)?
            .as_str()
            .filter(|note| !note.is_empty())
    }

    pub fn declined() -> Self {
        Self::default()
    }

    pub fn is_declined(&self) -> bool {
        self.answers.is_none() && self.fields.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskAnswerRejection {
    NotPending,
    RevisionChanged,
    FieldInvalid { field_id: String, message: String },
}

/// Why an ask shown on a client stopped waiting for that client's answer. Sent to
/// every other client still showing it, so no card stays answerable after the
/// question is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AskClosure {
    /// A person answered it elsewhere. `by` names where, as a noun phrase such
    /// as "Jcode Desktop on another machine".
    Answered { by: String },
    /// The call that asked stopped before anyone answered; `reason` is one
    /// sentence for the user.
    Withdrawn { reason: String },
}

impl AskClosure {
    /// The sentence a client shows in place of the card.
    pub fn notice(&self, kind: AskKind) -> String {
        match self {
            Self::Answered { by } if kind.is_human_approval() => {
                format!("This approval was answered from {by}.")
            }
            Self::Answered { by } => format!("This question was answered from {by}."),
            Self::Withdrawn { reason } => reason.clone(),
        }
    }
}

/// Validate question shape; returns a model-facing error message.
pub fn validate_ask_questions(questions: &[AskQuestion]) -> Result<(), String> {
    if questions.is_empty() || questions.len() > ASK_MAX_QUESTIONS {
        return Err(format!(
            "ask needs 1-{ASK_MAX_QUESTIONS} questions, got {}",
            questions.len()
        ));
    }
    for (i, q) in questions.iter().enumerate() {
        if q.question.trim().is_empty() {
            return Err(format!("question {} is empty", i + 1));
        }
        let n = q.options.len();
        if !(ASK_MIN_OPTIONS..=ASK_MAX_OPTIONS).contains(&n) {
            return Err(format!(
                "question {} needs {ASK_MIN_OPTIONS}-{ASK_MAX_OPTIONS} options, got {n}",
                i + 1
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for o in &q.options {
            if o.label.trim().is_empty() {
                return Err(format!("question {} has an empty option label", i + 1));
            }
            if !seen.insert(o.label.as_str()) {
                return Err(format!(
                    "question {} has duplicate option '{}'",
                    i + 1,
                    o.label
                ));
            }
        }
    }
    Ok(())
}

impl AskAnswer {
    /// One line of prose for this answer, as the model reads it.
    fn summary(&self) -> String {
        let mut parts: Vec<String> = self
            .selected
            .iter()
            .map(|label| {
                match self
                    .comments
                    .get(label)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    Some(comment) => format!("{label} (comment: {comment})"),
                    None => label.clone(),
                }
            })
            .collect();
        if let Some(other) = self
            .other
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("Other: {other}"));
        }
        if !parts.is_empty() {
            parts.join("; ")
        } else if !self.other_images.is_empty() {
            "Other: (image attached)".to_string()
        } else {
            "unanswered (user skipped)".to_string()
        }
    }
}

/// The typed record of one answered `ask` call: the questions as asked and
/// the reply. This is what is stored and sent to clients; the prose the model
/// reads is derived from it by [`AskRecord::model_text`] and never parsed back,
/// except for sessions saved before records existed ([`AskRecord::from_legacy`]).
///
/// Image payloads live in the message's image blocks, so the record keeps only
/// each image's media type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskRecord {
    pub questions: Vec<AskQuestion>,
    pub response: AskResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawal_reason: Option<String>,
    /// Set when an attached client, not the session's agent, opened the ask.
    /// Such a record is a transcript row of its own, never a tool result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<AskOpener>,
    /// Where the person answered, as a noun phrase ("Jcode Desktop on the
    /// host machine"). Recorded for client-opened asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
}

/// The attached client that put an ask in front of a person instead of the
/// session's agent, such as an automation driving the session over the
/// Harness API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOpener {
    /// The name the client gave itself. Cards and records say "From" it.
    pub client: String,
    /// The client's own key for the ask, unique among the session's open
    /// asks. Opening the same key again while it is open returns that ask.
    pub key: String,
}

/// Longest accepted [`AskOpener::client`] and [`AskOpener::key`], in bytes.
pub const ASK_OPENER_CLIENT_MAX: usize = 64;
pub const ASK_OPENER_KEY_MAX: usize = 200;

impl AskOpener {
    /// Reject an empty, oversized or control-character name or key.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value, max) in [
            ("client", &self.client, ASK_OPENER_CLIENT_MAX),
            ("key", &self.key, ASK_OPENER_KEY_MAX),
        ] {
            if value.trim().is_empty() || value.trim() != value {
                return Err(format!("{field} must be non-empty and trimmed"));
            }
            if value.len() > max || value.chars().any(char::is_control) {
                return Err(format!(
                    "{field} must be at most {max} bytes without control characters"
                ));
            }
        }
        Ok(())
    }
}

/// How an ask a client opened ended. Sent to every client attached to the
/// session, so the opener learns it even from a new connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ClientAskResolution {
    /// A person answered or declined it. `record` is the transcript record,
    /// stored before this is sent; `response.is_declined()` tells a decline.
    Answered { record: Box<AskRecord> },
    /// The opener withdrew it; `reason` is the sentence its card showed.
    Withdrawn { reason: String },
    /// The session stopped before anyone answered.
    SessionGone,
}

/// An ask a client opened that still waits for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenClientAsk {
    pub request_id: String,
    pub opened_by: AskOpener,
    pub revision: u64,
    pub questions: Vec<AskQuestion>,
}

impl AskRecord {
    /// Text shown in a historical decision preview, independent of the tool receipt.
    pub fn preview_text(&self) -> String {
        fn field_text(value: &serde_json::Value) -> String {
            match value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Array(values) => {
                    values.iter().map(field_text).collect::<Vec<_>>().join(", ")
                }
                serde_json::Value::Bool(_) | serde_json::Value::Number(_) => value.to_string(),
                _ => String::new(),
            }
        }
        if let Some(reason) = &self.withdrawal_reason {
            return format!("Withdrawn: {reason}");
        }
        if self.declined() {
            return ASK_DECLINED_MESSAGE.into();
        }
        if self.questions.is_empty() {
            return self
                .response
                .fields
                .as_ref()
                .map(|fields| {
                    fields
                        .iter()
                        .filter_map(|(name, value)| {
                            let value = field_text(value);
                            (!value.is_empty()).then(|| format!("{name}: {value}"))
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                })
                .unwrap_or_else(|| "Decision".into());
        }
        self.questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let mut lines = vec![question.question.clone()];
                if let Some(answer) = self
                    .response
                    .answers
                    .as_ref()
                    .and_then(|answers| answers.get(index))
                {
                    for selected in &answer.selected {
                        lines.push(selected.clone());
                        if let Some(comment) = answer
                            .comments
                            .get(selected)
                            .filter(|s| !s.trim().is_empty())
                        {
                            lines.push(format!("Note: {comment}"));
                        }
                    }
                    if let Some(other) = answer.other.as_ref().filter(|s| !s.trim().is_empty()) {
                        lines.push(other.clone());
                    }
                    if !answer.other_images.is_empty() || !answer.comment_images.is_empty() {
                        lines.push("Image attached".into());
                    }
                } else if let Some(value) = self
                    .response
                    .fields
                    .as_ref()
                    .and_then(|fields| fields.get(&format!("question_{}", index + 1)))
                {
                    lines.push(field_text(value));
                }
                if lines.len() == 1 {
                    lines.push("Unanswered".into());
                }
                lines.join("\n")
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn new(questions: Vec<AskQuestion>, mut response: AskResponse) -> Self {
        for answer in response.answers.iter_mut().flatten() {
            for (_, data) in answer
                .other_images
                .iter_mut()
                .chain(answer.comment_images.values_mut().flatten())
            {
                data.clear();
            }
        }
        Self {
            questions,
            response,
            withdrawal_reason: None,
            opened_by: None,
            answered_by: None,
        }
    }

    pub fn withdrawn(questions: Vec<AskQuestion>, reason: String) -> Self {
        Self {
            withdrawal_reason: Some(reason),
            ..Self::new(questions, AskResponse::declined())
        }
    }

    /// The record of an ask `opened_by` a client, answered from `answered_by`.
    pub fn opened_by_client(
        questions: Vec<AskQuestion>,
        response: AskResponse,
        opened_by: AskOpener,
        answered_by: String,
    ) -> Self {
        Self {
            opened_by: Some(opened_by),
            answered_by: Some(answered_by),
            ..Self::new(questions, response)
        }
    }

    pub fn declined(&self) -> bool {
        self.withdrawal_reason.is_none() && self.response.is_declined()
    }

    pub fn answered(&self) -> bool {
        self.withdrawal_reason.is_none() && !self.response.is_declined()
    }

    /// The one field-keyed answer model. Both the original question UI and
    /// native fields project into it, while notes and images stay annotations.
    pub fn values(&self) -> std::collections::BTreeMap<String, serde_json::Value> {
        use serde_json::json;
        let mut values = std::collections::BTreeMap::new();
        if let Some(fields) = &self.response.fields {
            values.clone_from(fields);
        }
        for (i, answer) in self.response.answers.iter().flatten().enumerate() {
            let Some(question) = self.questions.get(i) else {
                break;
            };
            let value = if question.multi_select || answer.selected.len() > 1 {
                let choices: Vec<_> = answer.selected.iter().chain(answer.other.iter()).collect();
                (!choices.is_empty()).then(|| json!(choices))
            } else {
                answer
                    .other
                    .as_ref()
                    .or_else(|| answer.selected.first())
                    .map(|choice| json!(choice))
            };
            if let Some(value) = value {
                values.insert(format!("question_{}", i + 1), value);
            }
        }
        values
    }

    /// The tool result text the model reads. For a client-opened ask, the
    /// context message the model reads instead: who asked, the questions and
    /// the answers, labelled so it is never mistaken for its own question.
    pub fn model_text(&self) -> String {
        if let Some(reason) = &self.withdrawal_reason {
            return format!("Ask withdrawn: {reason}");
        }
        if let Some(opener) = &self.opened_by {
            return self.client_text(opener);
        }
        if self.declined() {
            return ASK_DECLINED_MESSAGE.to_string();
        }
        let answers = match serde_json::to_string_pretty(&self.values()) {
            Ok(answers) => answers,
            Err(error) => return format!("User answers could not be encoded: {error}"),
        };
        let mut out = format!("User answers:\n{answers}");
        let Some(answers) = &self.response.answers else {
            return out;
        };
        let empty = AskAnswer::default();
        out.push_str("\n\nQuestions and notes:\n");
        for (i, question) in self.questions.iter().enumerate() {
            let answer = answers.get(i).unwrap_or(&empty);
            out.push_str(&format!(
                "{}. {} -> {}\n",
                i + 1,
                question.question,
                answer.summary()
            ));
        }
        out
    }

    fn client_text(&self, opener: &AskOpener) -> String {
        let mut out = format!(
            "[Decision asked by {} (an attached client, not you) in this session; key {}]\n",
            opener.client, opener.key
        );
        if self.declined() {
            out.push_str("The user dismissed it without answering.\n");
        } else if self.questions.is_empty() {
            out.push_str(&self.model_text_values());
            out.push('\n');
        } else {
            let empty = AskAnswer::default();
            let answers = self.response.answers.as_deref().unwrap_or_default();
            for (i, question) in self.questions.iter().enumerate() {
                out.push_str(&format!(
                    "Q: {} -> {}\n",
                    question.question,
                    answers.get(i).unwrap_or(&empty).summary()
                ));
            }
        }
        if let Some(by) = &self.answered_by {
            out.push_str(&format!("Answered from {by}.\n"));
        }
        out
    }

    fn model_text_values(&self) -> String {
        serde_json::to_string_pretty(&self.values())
            .unwrap_or_else(|error| format!("answers could not be encoded: {error}"))
    }

    /// A compact human turn for search and history. `None` when no question
    /// has an answer line to show.
    pub fn human_turn(&self) -> Option<String> {
        if self.withdrawal_reason.is_some() {
            return None;
        }
        if self.response.fields.is_some() && self.response.answers.is_none() {
            return Some(self.model_text());
        }
        let answers = match &self.response.answers {
            None => return Some(ASK_DECLINED_MESSAGE.to_string()),
            Some(answers) => answers,
        };
        let empty = AskAnswer::default();
        let lines: Vec<String> = self
            .questions
            .iter()
            .enumerate()
            .map(|(i, question)| {
                format!(
                    "Q: {} → {}",
                    question.question,
                    answers.get(i).unwrap_or(&empty).summary()
                )
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The record of a stored ask result: the typed record when the message has
    /// one, else rebuilt from the prose of a session saved before records
    /// existed. Callers must already know the content is an `ask` result.
    pub fn resolve(stored: Option<&AskRecord>, legacy_content: &str) -> Option<Self> {
        stored
            .cloned()
            .or_else(|| Self::from_legacy(legacy_content))
    }

    /// Rebuild a record from the prose a session saved before records existed.
    /// Options are not recoverable, so every non-"Other:" part counts as
    /// selected. This is the only reader of that format.
    pub fn from_legacy(content: &str) -> Option<Self> {
        let content = content.trim();
        if content == ASK_DECLINED_MESSAGE {
            return Some(Self::new(Vec::new(), AskResponse::declined()));
        }
        let body = content
            .strip_prefix("User answers:\n")
            .or_else(|| content.strip_prefix("Assumed answers:\n"))?;
        let body = if body.starts_with('{') {
            if let Some((_, notes)) = body.split_once("\n\nQuestions and notes:\n") {
                notes
            } else {
                let fields = match serde_json::from_str(body) {
                    Ok(fields) => fields,
                    Err(_) => return None,
                };
                return Some(Self::new(
                    Vec::new(),
                    AskResponse {
                        fields: Some(fields),
                        ..AskResponse::default()
                    },
                ));
            }
        } else {
            body
        };
        let mut questions: Vec<AskQuestion> = Vec::new();
        let mut answers: Vec<String> = Vec::new();
        for line in body.lines() {
            let numbered = line.split_once(". ").and_then(|(number, rest)| {
                number.parse::<usize>().ok()?;
                rest.split_once(" -> ")
            });
            match numbered {
                Some((question, answer)) => {
                    questions.push(AskQuestion {
                        question: question.to_owned(),
                        header: None,
                        options: Vec::new(),
                        multi_select: false,
                        allow_other: false,
                        approval: None,
                    });
                    answers.push(answer.to_owned());
                }
                // A continuation of a multi-line answer.
                None => {
                    let last = answers.last_mut()?;
                    last.push('\n');
                    last.push_str(line);
                }
            }
        }
        if questions.is_empty() {
            return None;
        }
        let answers = answers.iter().map(|text| legacy_answer(text)).collect();
        Some(Self::new(
            questions,
            AskResponse {
                revision: None,
                answers: Some(answers),
                fields: None,
            },
        ))
    }
}

/// One answer's prose, split into parts at the semicolons outside parentheses.
fn legacy_answer(text: &str) -> AskAnswer {
    let mut answer = AskAnswer::default();
    if matches!(text, "unanswered (user skipped)" | "(no answer)") {
        return answer;
    }
    let mut parts = Vec::new();
    let (mut start, mut depth) = (0, 0usize);
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ';' if depth == 0 && text[i..].starts_with("; ") => {
                parts.push(&text[start..i]);
                start = i + 2;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    for part in parts {
        if part == "Other: (image attached)" {
            answer.other_images.push((String::new(), String::new()));
        } else if let Some(other) = part.strip_prefix("Other: ") {
            answer.other = Some(other.to_owned());
        } else if let Some((label, comment)) = part.split_once(" (comment: ") {
            let comment = comment.strip_suffix(')').unwrap_or(comment);
            answer.selected.push(label.to_owned());
            answer.comments.insert(label.to_owned(), comment.to_owned());
        } else {
            answer.selected.push(part.to_owned());
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(text: &str) -> AskQuestion {
        AskQuestion {
            question: text.into(),
            header: None,
            options: vec![
                AskOption {
                    label: "A".into(),
                    description: None,
                },
                AskOption {
                    label: "B".into(),
                    description: None,
                },
            ],
            multi_select: true,
            allow_other: true,
            approval: None,
        }
    }

    fn record(response: &str) -> AskRecord {
        AskRecord::new(
            vec![question("First?"), question("Second?")],
            serde_json::from_str(response).unwrap(),
        )
    }

    #[test]
    fn a_client_record_names_its_opener_and_answerer_for_the_model() {
        let opener = AskOpener {
            client: "Review hub".into(),
            key: "merge:1".into(),
        };
        let client = AskRecord::opened_by_client(
            vec![question("Merge the batch?")],
            serde_json::from_str(r#"{"answers":[{"selected":["A"]}]}"#).unwrap(),
            opener.clone(),
            "Jcode Desktop on the host machine".into(),
        );
        assert_eq!(
            client.model_text(),
            "[Decision asked by Review hub (an attached client, not you) in this session; key merge:1]\nQ: Merge the batch? -> A\nAnswered from Jcode Desktop on the host machine.\n"
        );
        let restored: AskRecord =
            serde_json::from_str(&serde_json::to_string(&client).unwrap()).unwrap();
        assert_eq!(restored.opened_by, Some(opener));
        // A tool ask's record keeps its old wire shape.
        let tool = serde_json::to_value(record("{}")).unwrap();
        assert!(tool.get("opened_by").is_none() && tool.get("answered_by").is_none());
        assert!(
            AskOpener {
                client: "x".into(),
                key: " padded".into()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn skipped_answers_are_explicit_in_model_text_and_history() {
        let record = record(r#"{"answers":[{},{"selected":["B"]}]}"#);
        assert_eq!(
            record.model_text(),
            "User answers:\n{\n  \"question_2\": [\n    \"B\"\n  ]\n}\n\nQuestions and notes:\n1. First? -> unanswered (user skipped)\n2. Second? -> B\n"
        );
        assert_eq!(
            record.human_turn().as_deref(),
            Some("Q: First? → unanswered (user skipped)\nQ: Second? → B")
        );
    }

    #[test]
    fn a_declined_ask_is_the_same_in_every_projection() {
        let record = record("{}");
        assert!(record.declined());
        assert_eq!(record.model_text(), ASK_DECLINED_MESSAGE);
        assert_eq!(record.human_turn().as_deref(), Some(ASK_DECLINED_MESSAGE));
    }

    #[test]
    fn multi_select_comments_and_other_text_round_trip_through_the_record() {
        let record = record(
            r#"{"answers":[{"selected":["A","B"],"comments":{"A":"because; really"},"other":"neither"},{"other_images":[["image/png","aGk="]]}]}"#,
        );
        let json = serde_json::to_string(&record).unwrap();
        let restored: AskRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, record);
        let answers = restored.response.answers.as_ref().unwrap();
        assert_eq!(answers[0].selected, ["A", "B"]);
        assert_eq!(answers[0].comments["A"], "because; really");
        assert_eq!(
            serde_json::to_value(restored.values()).unwrap(),
            serde_json::json!({"question_1":["A","B","neither"]}),
        );
        assert!(restored.model_text().ends_with("1. First? -> A (comment: because; really); B; Other: neither\n2. Second? -> Other: (image attached)\n"));
        // Image bytes live in the message's image blocks, not in the record.
        assert_eq!(
            answers[1].other_images,
            [("image/png".into(), String::new())]
        );
    }

    #[test]
    fn prose_saved_before_records_existed_rebuilds_the_same_record_projections() {
        for prose in [
            "User answers:\n1. First? -> unanswered (user skipped)\n2. Second? -> B\n",
            "User answers:\n1. First? -> A (comment: because; really); B; Other: neither\n2. Second? -> Other: (image attached)\n",
            "User answers:\n1. First? -> Other: line one\nline two\n",
        ] {
            let record = AskRecord::from_legacy(prose).expect(prose);
            assert!(
                record
                    .model_text()
                    .ends_with(prose.strip_prefix("User answers:\n").unwrap())
            );
        }
        assert!(
            AskRecord::from_legacy(ASK_DECLINED_MESSAGE)
                .unwrap()
                .declined()
        );
        assert!(AskRecord::from_legacy("Error: no client").is_none());
        let assumed = AskRecord::from_legacy("Assumed answers:\n1. First? -> A\n").unwrap();
        assert_eq!(assumed.response.answers.unwrap()[0].selected, ["A"]);
    }
}
