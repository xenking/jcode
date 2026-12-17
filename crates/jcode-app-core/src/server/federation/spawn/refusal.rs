use jcode_federation_types::spawn::{SpawnRefusal, SpawnRefusalKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) kind: SpawnRefusalKind,
    pub(crate) detail: String,
    pub(crate) choices: Vec<String>,
}

impl Refusal {
    pub(super) fn new(kind: SpawnRefusalKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            choices: Vec::new(),
        }
    }

    pub(super) fn with_choices(mut self, choices: Vec<String>) -> Self {
        self.choices = choices;
        self
    }

    pub(super) fn wire(self) -> SpawnRefusal {
        SpawnRefusal {
            kind: self.kind,
            detail: self.detail,
            choices: self.choices,
        }
    }
}
