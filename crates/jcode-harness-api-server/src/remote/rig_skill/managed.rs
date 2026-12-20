//! The root ledger's authoritative skill manifests, owned by a rig and seat
//! across authorized generation changes.

use super::{Refusal, projection::Receipt, scope::Scope};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Skills = BTreeMap<String, Receipt>;
type Seats = BTreeMap<String, Skills>;
pub(super) const MAX_SKILLS: usize = 4096;

#[derive(Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct ManagedSkills(BTreeMap<String, Seats>);

impl ManagedSkills {
    pub(super) fn validate(&self) -> bool {
        self.0.iter().all(|(rig, seats)| {
            seats.iter().all(|(seat, skills)| {
                skills.len() <= MAX_SKILLS
                    && skills.iter().all(|(name, receipt)| {
                        receipt.scope.matches_tenant(Some(rig), seat)
                            && receipt.scope.validate(None).is_ok()
                            && receipt.name == *name
                            && receipt.validate().is_ok()
                    })
            })
        })
    }

    pub(super) fn before_install(
        &self,
        scope: &Scope,
        name: &str,
    ) -> Result<Option<&Receipt>, Refusal> {
        let Some(skills) = self.seat(scope) else {
            return Ok(None);
        };
        let existing = skills.get(name);
        if existing.is_none() && skills.len() >= MAX_SKILLS {
            return Err(Refusal::Invalid(
                "too many managed skills in this seat".into(),
            ));
        }
        Ok(existing)
    }

    fn seat(&self, scope: &Scope) -> Option<&Skills> {
        self.0.get(scope.rig()?)?.get(scope.seat())
    }

    pub(super) fn get(&self, scope: &Scope, name: &str) -> Option<&Receipt> {
        self.seat(scope)?.get(name)
    }

    pub(super) fn names(&self, scope: &Scope) -> Vec<String> {
        self.seat(scope)
            .map_or_else(Vec::new, |skills| skills.keys().cloned().collect())
    }

    pub(super) fn record(&mut self, receipt: Receipt) -> bool {
        let Some(rig) = receipt.scope.rig() else {
            return false;
        };
        let skills = self
            .0
            .entry(rig.into())
            .or_default()
            .entry(receipt.scope.seat().into())
            .or_default();
        if skills.get(&receipt.name) == Some(&receipt) {
            return false;
        }
        skills.insert(receipt.name.clone(), receipt);
        true
    }

    pub(super) fn forget(&mut self, scope: &Scope, name: &str) {
        if let Some(skills) = scope
            .rig()
            .and_then(|rig| self.0.get_mut(rig))
            .and_then(|seats| seats.get_mut(scope.seat()))
        {
            skills.remove(name);
        }
    }
}
