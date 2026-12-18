//! Route offers: what an executing daemon W can run, and the exact placement
//! the owning daemon R resolved from it.
//!
//! Every route has one canonical spelling `<provider>:<model>`. The provider
//! is the canonical short provider key (`openai`, `openai-api`, `claude`,
//! `claude-api`, `openrouter`, `openai-compatible`, a compatible profile id,
//! ...). Credential variants collapse here: `openai` and `openai-oauth` are
//! both `openai`, `claude-api` and `anthropic-api-key` are both `claude-api`.
//! An `@account` suffix names a W-local login and is never part of a route.
//!
//! An offer carries no token, account name or filesystem path: the route id
//! is an opaque value that means nothing off the daemon that minted it, and
//! the API method, provider and model are the only route fields on the wire.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Digest;

/// Highest minor version this build speaks for route offers.
pub const MINOR: u16 = 2;

/// Why a route or offer wire value failed to parse or validate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteError(&'static str);

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RouteError {}

/// Canonical provider key for an API method token or provider alias.
///
/// The dual-auth aliases of `jcode_provider_core::AuthRoute` collapse to the
/// short runtime provider keys. Anything else stays lowercased and is
/// validated as a provider key.
pub fn canonical_provider(raw: &str) -> Result<String, RouteError> {
    let raw = raw.trim();
    let base = raw.split_once('@').map_or(raw, |(base, _)| base);
    let lower = base.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "openai" | "openai-oauth" => "openai",
        "openai-api" | "openai-api-key" | "openai-key" | "openai-apikey" | "openai-platform"
        | "platform-openai" => "openai-api",
        "claude" | "anthropic" | "claude-oauth" | "anthropic-oauth" => "claude",
        "claude-api" | "claude-api-key" | "anthropic-api" | "anthropic-api-key"
        | "anthropic-key" | "claude-key" | "api-key" => "claude-api",
        "jcode" | "jcode-subscription" => "jcode",
        "code-assist-oauth" | "gemini" => "gemini",
        "https" | "antigravity" => "antigravity",
        "grok-build" | "grok-build-acp" => "grok-build",
        other => other,
    };
    validate_provider_key(canonical)?;
    Ok(canonical.to_owned())
}

fn validate_provider_key(key: &str) -> Result<(), RouteError> {
    if key.is_empty() || key.len() > 64 {
        return Err(RouteError("provider key must be 1 to 64 characters"));
    }
    if !key.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    }) {
        return Err(RouteError(
            "provider key may hold lowercase letters, digits, '.', '_' and '-' only",
        ));
    }
    Ok(())
}

/// Canonical API method token: account labels are stripped and aliases fold.
pub fn canonical_api_method(raw: &str) -> String {
    let raw = raw.trim();
    let base = raw.split_once('@').map_or(raw, |(base, _)| base);
    let lower = base.trim().to_ascii_lowercase();
    match lower.as_str() {
        "openai" | "openai-oauth" => "openai-oauth".to_owned(),
        "openai-api" | "openai-api-key" | "openai-key" | "openai-apikey" | "openai-platform"
        | "platform-openai" => "openai-api-key".to_owned(),
        "claude" | "anthropic" | "claude-oauth" | "anthropic-oauth" => "claude-oauth".to_owned(),
        "claude-api" | "claude-api-key" | "anthropic-api" | "anthropic-api-key"
        | "anthropic-key" | "claude-key" | "api-key" => "anthropic-api-key".to_owned(),
        "jcode" | "jcode-subscription" => "jcode-subscription".to_owned(),
        "https" | "antigravity" => "antigravity".to_owned(),
        "grok-build-acp" | "grok-build" => "grok-build".to_owned(),
        "openai-compatible" => "openai-compatible".to_owned(),
        other => other.to_owned(),
    }
}

/// The canonical provider key an API method belongs to.
pub fn provider_for_api_method(api_method: &str) -> Result<String, RouteError> {
    let method = canonical_api_method(api_method);
    if let Some(profile) = method.strip_prefix("openai-compatible:") {
        let profile = profile.trim();
        if profile.is_empty() || profile == "openai-compatible" {
            return Ok("openai-compatible".to_owned());
        }
        validate_provider_key(profile)?;
        return Ok(profile.to_owned());
    }
    canonical_provider(&method)
}

fn validate_model(raw: &str) -> Result<String, RouteError> {
    let model = raw.trim();
    // An account pin is a local login selector, not part of the model.
    let model = model
        .split_once('@')
        .map_or(model, |(model, _)| model)
        .trim();
    if model.is_empty() || model.len() > 192 {
        return Err(RouteError("model must be 1 to 192 characters"));
    }
    if model
        .chars()
        .any(|chr| chr.is_whitespace() || chr.is_control())
    {
        return Err(RouteError(
            "model may not contain whitespace or control characters",
        ));
    }
    Ok(model.to_owned())
}

/// One exact canonical route: `<provider>:<model>`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RouteSpec {
    provider: String,
    model: String,
}

impl RouteSpec {
    pub fn new(provider: &str, model: &str) -> Result<Self, RouteError> {
        Ok(Self {
            provider: canonical_provider(provider)?,
            model: validate_model(model)?,
        })
    }

    pub fn parse(text: &str) -> Result<Self, RouteError> {
        let text = text.trim();
        let (provider, model) = text
            .split_once(':')
            .ok_or(RouteError("a route needs the form <provider>:<model>"))?;
        Self::new(provider, model)
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn model(&self) -> &str {
        &self.model
    }
}

impl FromStr for RouteSpec {
    type Err = RouteError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for RouteSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.provider, self.model)
    }
}

impl From<RouteSpec> for String {
    fn from(route: RouteSpec) -> Self {
        route.to_string()
    }
}

impl TryFrom<String> for RouteSpec {
    type Error = RouteError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

/// An allowlist entry: either one exact route or a bare model that accepts any
/// provider. Bare model entries match the local spawn rule.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RoutePattern {
    provider: Option<String>,
    model: String,
}

impl RoutePattern {
    pub fn exact(route: &RouteSpec) -> Self {
        Self {
            provider: Some(route.provider.clone()),
            model: route.model.clone(),
        }
    }

    pub fn model_only(model: &str) -> Result<Self, RouteError> {
        Ok(Self {
            provider: None,
            model: validate_model(model)?,
        })
    }

    pub fn parse(text: &str) -> Result<Self, RouteError> {
        let text = text.trim();
        match text.split_once(':') {
            Some((provider, model)) => {
                let provider = canonical_provider(provider)?;
                let model = validate_model(model)?;
                Ok(Self {
                    provider: Some(provider),
                    model,
                })
            }
            None => Self::model_only(text),
        }
    }

    pub fn matches(&self, route: &RouteSpec) -> bool {
        self.model == route.model
            && self
                .provider
                .as_deref()
                .is_none_or(|provider| provider == route.provider)
    }

    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    pub fn model(&self) -> &str {
        &self.model
    }
}

impl FromStr for RoutePattern {
    type Err = RouteError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for RoutePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.provider {
            Some(provider) => write!(f, "{provider}:{}", self.model),
            None => f.write_str(&self.model),
        }
    }
}

impl From<RoutePattern> for String {
    fn from(pattern: RoutePattern) -> Self {
        pattern.to_string()
    }
}

impl TryFrom<String> for RoutePattern {
    type Error = RouteError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

/// An opaque route identifier minted by W. It carries no provider, account or
/// path; off W it is only a lookup key against the offer table that minted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RouteId([u8; 16]);

impl RouteId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl FromStr for RouteId {
    type Err = RouteError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.as_bytes();
        if digits.len() != 32 {
            return Err(RouteError("route id must be 32 lowercase hex digits"));
        }
        let nibble = |digit: u8| match digit {
            b'0'..=b'9' => Ok(digit - b'0'),
            b'a'..=b'f' => Ok(digit - b'a' + 10),
            _ => Err(RouteError("route id must be 32 lowercase hex digits")),
        };
        let mut out = [0; 16];
        for (byte, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = nibble(*high)? << 4 | nibble(*low)?;
        }
        Ok(Self(out))
    }
}

impl fmt::Display for RouteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl From<RouteId> for String {
    fn from(id: RouteId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for RouteId {
    type Error = RouteError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

/// The revision of one offer table. A placement names the revision it was
/// resolved against, never nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OfferRevision(pub Digest);

/// Price bounds known for a route, in USD micros per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_mtok_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_mtok_micros: Option<u64>,
}

impl PriceBounds {
    pub fn is_empty(&self) -> bool {
        self.input_per_mtok_micros.is_none() && self.output_per_mtok_micros.is_none()
    }
}

/// One route W offers. The canonical route spelling holds provider and model;
/// `api_method` is the canonical method token (no account label).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteOffer {
    pub route_id: RouteId,
    pub route: RouteSpec,
    pub api_method: String,
    /// Effort levels W host policy permits for this route, in the order W
    /// lists them. Empty means the route declares no effort ladder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// Highest effort W host policy permits, independent of the declared
    /// ladder. Present when W caps the route even without a declared ladder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<PriceBounds>,
}

impl RouteOffer {
    /// Build a validated offer from its public fields.
    pub fn new(
        route_id: RouteId,
        api_method: &str,
        model: &str,
        efforts: Vec<String>,
        prices: Option<PriceBounds>,
    ) -> Result<Self, RouteError> {
        let api_method = canonical_api_method(api_method);
        let provider = provider_for_api_method(&api_method)?;
        let route = RouteSpec::new(&provider, model)?;
        let offer = Self {
            route_id,
            route,
            api_method,
            efforts: normalize_efforts(efforts)?,
            effort_cap: None,
            prices: prices.filter(|bounds| !bounds.is_empty()),
        };
        offer.validate()?;
        Ok(offer)
    }

    /// Bind W's host effort cap to the offer.
    pub fn with_effort_cap(mut self, cap: Option<String>) -> Result<Self, RouteError> {
        self.effort_cap = match cap {
            None => None,
            Some(cap) => {
                let cap = cap.trim().to_ascii_lowercase();
                if !is_canonical_effort(&cap) {
                    return Err(RouteError(
                        "offer effort cap must be lowercase without whitespace",
                    ));
                }
                Some(cap)
            }
        };
        self.validate()?;
        Ok(self)
    }

    fn validate(&self) -> Result<(), RouteError> {
        if self.api_method != canonical_api_method(&self.api_method) {
            return Err(RouteError("offer api_method is not in canonical spelling"));
        }
        if self.route.provider() != provider_for_api_method(&self.api_method)? {
            return Err(RouteError(
                "offer route provider does not match its api_method",
            ));
        }
        if !self
            .efforts
            .iter()
            .all(|effort| is_canonical_effort(effort))
        {
            return Err(RouteError(
                "offer efforts must be lowercase without whitespace",
            ));
        }
        if self.efforts.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(RouteError("offer efforts must not repeat"));
        }
        if self
            .effort_cap
            .as_deref()
            .is_some_and(|cap| !is_canonical_effort(cap))
        {
            return Err(RouteError(
                "offer effort cap must be lowercase without whitespace",
            ));
        }
        Ok(())
    }
}

fn normalize_efforts(efforts: Vec<String>) -> Result<Vec<String>, RouteError> {
    let mut out = Vec::with_capacity(efforts.len());
    for effort in efforts {
        let effort = effort.trim().to_ascii_lowercase();
        if effort.is_empty()
            || effort
                .chars()
                .any(|chr| chr.is_whitespace() || chr.is_control())
        {
            return Err(RouteError(
                "effort level must be non-empty without whitespace",
            ));
        }
        if !out.contains(&effort) {
            out.push(effort);
        }
    }
    Ok(out)
}

fn is_canonical_effort(effort: &str) -> bool {
    !effort.is_empty()
        && effort == effort.to_ascii_lowercase()
        && !effort
            .chars()
            .any(|chr| chr.is_whitespace() || chr.is_control())
}

/// One tool W can run, with the digest of its input schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolManifestEntry {
    pub name: String,
    pub schema_digest: Digest,
    pub needs_local_account: bool,
}

impl ToolManifestEntry {
    /// Hash a tool's input schema in its JSON serialization.
    pub fn new(
        name: &str,
        schema: &serde_json::Value,
        needs_local_account: bool,
    ) -> Result<Self, RouteError> {
        let bytes = serde_json::to_vec(schema).map_err(|_| RouteError("schema is not JSON"))?;
        Self::from_digest(name, Digest::of(&bytes), needs_local_account)
    }

    pub fn from_digest(
        name: &str,
        schema_digest: Digest,
        needs_local_account: bool,
    ) -> Result<Self, RouteError> {
        let name = canonical_tool_name(name)?;
        Ok(Self {
            name,
            schema_digest,
            needs_local_account,
        })
    }
}

fn canonical_tool_name(raw: &str) -> Result<String, RouteError> {
    let trimmed = raw.trim();
    let name = trimmed.strip_prefix("functions.").unwrap_or(trimmed);
    if name.is_empty() || name.len() > 96 {
        return Err(RouteError("tool name must be 1 to 96 characters"));
    }
    if name
        .chars()
        .any(|chr| chr.is_whitespace() || chr.is_control())
    {
        return Err(RouteError(
            "tool name may not contain whitespace or control characters",
        ));
    }
    Ok(name.to_owned())
}

/// W's tool list: canonical names, schema digests and account hints. The
/// digest is always derived from the entries, never accepted apart from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolManifest {
    digest: Digest,
    entries: Vec<ToolManifestEntry>,
}

impl ToolManifest {
    pub fn from_entries(mut entries: Vec<ToolManifestEntry>) -> Result<Self, RouteError> {
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        if entries.windows(2).any(|pair| pair[0].name == pair[1].name) {
            return Err(RouteError("tool manifest repeats a tool name"));
        }
        let digest = manifest_digest(&entries);
        Ok(Self { digest, entries })
    }

    pub fn digest(&self) -> Digest {
        self.digest
    }

    pub fn entries(&self) -> &[ToolManifestEntry] {
        &self.entries
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.iter().any(|entry| entry.name == name)
    }
}

fn manifest_digest(entries: &[ToolManifestEntry]) -> Digest {
    let mut bytes = Vec::new();
    for entry in entries {
        bytes.extend_from_slice(entry.name.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(entry.schema_digest.as_bytes());
        bytes.push(u8::from(entry.needs_local_account));
    }
    Digest::of(&bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolManifestWire {
    digest: Digest,
    entries: Vec<ToolManifestEntry>,
}

impl Serialize for ToolManifest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ToolManifestWire {
            digest: self.digest,
            entries: self.entries.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolManifest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ToolManifestWire::deserialize(deserializer)?;
        let manifest = Self::from_entries(wire.entries).map_err(serde::de::Error::custom)?;
        if manifest.digest != wire.digest {
            return Err(serde::de::Error::custom(
                "tool manifest digest does not match its entries",
            ));
        }
        Ok(manifest)
    }
}

/// W's complete offer table: routes, tool manifest and the revision that
/// binds both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferTable {
    revision: OfferRevision,
    offers: Vec<RouteOffer>,
    tools: ToolManifest,
}

impl OfferTable {
    /// Build a table and derive its revision and tool manifest digest.
    pub fn build(
        offers: Vec<RouteOffer>,
        entries: Vec<ToolManifestEntry>,
    ) -> Result<Self, RouteError> {
        for offer in &offers {
            offer.validate()?;
        }
        // Duplicate route ids make a placement ambiguous.
        for (index, offer) in offers.iter().enumerate() {
            if offers[..index]
                .iter()
                .any(|earlier| earlier.route_id == offer.route_id)
            {
                return Err(RouteError("offer table repeats a route id"));
            }
        }
        let tools = ToolManifest::from_entries(entries)?;
        let revision = OfferRevision(table_revision(&offers, tools.digest()));
        Ok(Self {
            revision,
            offers,
            tools,
        })
    }

    pub fn revision(&self) -> OfferRevision {
        self.revision
    }

    pub fn offers(&self) -> &[RouteOffer] {
        &self.offers
    }

    pub fn tools(&self) -> &ToolManifest {
        &self.tools
    }

    pub fn offer(&self, route_id: RouteId) -> Option<&RouteOffer> {
        self.offers.iter().find(|offer| offer.route_id == route_id)
    }
}

fn table_revision(offers: &[RouteOffer], tools: Digest) -> Digest {
    match serde_json::to_vec(&(offers, tools)) {
        Ok(bytes) => Digest::of(&bytes),
        Err(_) => Digest::of(&[]),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferTableWire {
    revision: OfferRevision,
    offers: Vec<RouteOffer>,
    tools: ToolManifest,
}

impl Serialize for OfferTable {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        OfferTableWire {
            revision: self.revision,
            offers: self.offers.clone(),
            tools: self.tools.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for OfferTable {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = OfferTableWire::deserialize(deserializer)?;
        let table = Self::build(wire.offers, wire.tools.entries().to_vec())
            .map_err(serde::de::Error::custom)?;
        if table.revision != wire.revision || table.tools.digest() != wire.tools.digest() {
            return Err(serde::de::Error::custom(
                "offer table revision does not match its contents",
            ));
        }
        Ok(table)
    }
}

/// The exact placement R chose and W confirmed: a concrete route, effort and
/// tool set bound to the offer revision and tool manifest digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedPlacement {
    pub offer_revision: OfferRevision,
    pub manifest_digest: Digest,
    pub route_id: RouteId,
    pub route: RouteSpec,
    pub api_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_optional_tools: Vec<String>,
}

/// Why R or W refused a placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementCause {
    /// No route W offers matches the requested model.
    ModelNotOffered,
    /// The owner allowlist on R excludes every offered match.
    ModelNotAllowedByOwner,
    /// An ancestor seat's grant excludes every offered match.
    ModelNotAllowedByGrant,
    /// The budget can meter only the OpenAI-compatible transport.
    TransportNotMetered,
    /// The chosen effort still exceeds an ancestor grant's effort cap.
    GrantEffortCap,
    /// The route ladder has no level within the requested cap.
    EffortUnsupported,
    /// A mandatory tool is outside R's tool policy or the grant.
    RequiredToolNotPermitted,
    /// A mandatory tool is not in W's manifest and host policy.
    RequiredToolNotOffered,
    /// W no longer serves the offer revision the placement names.
    OfferRevisionStale,
    /// W no longer offers the route id, or its canonical route changed.
    RouteWithdrawn,
    /// W cannot build an offer table right now.
    OffersUnavailable,
}

impl PlacementCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelNotOffered => "model_not_offered",
            Self::ModelNotAllowedByOwner => "model_not_allowed_by_owner",
            Self::ModelNotAllowedByGrant => "model_not_allowed_by_grant",
            Self::TransportNotMetered => "transport_not_metered",
            Self::GrantEffortCap => "grant_effort_cap",
            Self::EffortUnsupported => "effort_unsupported",
            Self::RequiredToolNotPermitted => "required_tool_not_permitted",
            Self::RequiredToolNotOffered => "required_tool_not_offered",
            Self::OfferRevisionStale => "offer_revision_stale",
            Self::RouteWithdrawn => "route_withdrawn",
            Self::OffersUnavailable => "offers_unavailable",
        }
    }
}

/// What each side made available when a placement was refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAvailability {
    /// Every route W offers, in W's order.
    pub offered: Vec<RouteSpec>,
    /// Canonical entries of R's owner allowlist. Empty means unrestricted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_allowlist: Vec<RoutePattern>,
    /// Canonical entries of the ancestor grant allowlists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grant_allowlists: Vec<Vec<RoutePattern>>,
    /// Tools W's manifest lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered_tools: Vec<String>,
}

/// A typed refusal with what was available.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementRefusal {
    pub cause: PlacementCause,
    pub detail: Box<str>,
    pub available: Box<RouteAvailability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_tools: Vec<String>,
}

impl PlacementRefusal {
    pub fn new(
        cause: PlacementCause,
        detail: impl Into<String>,
        available: RouteAvailability,
    ) -> Self {
        Self {
            cause,
            detail: detail.into().into_boxed_str(),
            available: Box::new(available),
            missing_tools: Vec::new(),
        }
    }

    pub fn with_missing_tools(mut self, missing_tools: Vec<String>) -> Self {
        self.missing_tools = missing_tools;
        self
    }
}

/// R asks W to confirm a placement it resolved from the offer table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    pub placement: ResolvedPlacement,
}

/// W's answer to `Resolve`: the confirmed placement or a typed refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResolveReply {
    Confirmed { placement: ResolvedPlacement },
    Refused { refusal: PlacementRefusal },
}

#[cfg(test)]
#[path = "offers_tests.rs"]
mod tests;
