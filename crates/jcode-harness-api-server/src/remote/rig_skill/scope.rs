//! The authorization and replay identity of a seat mutation.

use super::Refusal;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Scope {
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "rig")]
    rig_id: Option<String>,
    #[serde(alias = "seat_id")]
    seat: String,
    #[serde(alias = "seat_generation")]
    generation: String,
}

impl Scope {
    pub(super) fn new(rig_id: Option<String>, seat: String, generation: String) -> Self {
        Self {
            rig_id,
            seat,
            generation,
        }
    }

    pub(super) fn validate(&self, operation_id: Option<&str>) -> Result<(), Refusal> {
        check_label("seat", &self.seat)?;
        check_label("generation", &self.generation)?;
        if let Some(rig_id) = &self.rig_id {
            check_label("rig_id", rig_id)?;
        }
        if let Some(id) = operation_id {
            check_label("operation_id", id)?;
            if self.rig_id.is_none() {
                return Err(Refusal::Invalid("operation_id requires rig_id".into()));
            }
        }
        Ok(())
    }

    pub(super) fn rig(&self) -> Option<&str> {
        self.rig_id.as_deref()
    }

    pub(super) fn seat(&self) -> &str {
        &self.seat
    }

    pub(super) fn generation(&self) -> &str {
        &self.generation
    }

    pub(super) fn matches_tenant(&self, rig_id: Option<&str>, seat: &str) -> bool {
        self.rig() == rig_id && self.seat == seat
    }
}

fn check_label(field: &str, value: &str) -> Result<(), Refusal> {
    const MAX_BYTES: usize = 256;
    if value.is_empty() || value.len() > MAX_BYTES || value.chars().any(char::is_control) {
        return Err(Refusal::Invalid(format!(
            "{field} must be 1 to {MAX_BYTES} bytes without control characters"
        )));
    }
    Ok(())
}
