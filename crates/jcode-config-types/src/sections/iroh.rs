use std::{collections::BTreeSet, fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize};

/// The config key that names the relay list, used in every rejection message.
const RELAY_URLS_KEY: &str = "iroh.relay_urls";

/// One relay URL from `[iroh] relay_urls`, validated when the config loads.
///
/// Only HTTPS URLs with a host are accepted. The path gets a trailing slash
/// the way iroh's `RelayUrl` stores it, so `https://relay.example/prefix` and
/// `https://relay.example/prefix/` are the same relay and keep their prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct IrohRelayUrl(String);

impl IrohRelayUrl {
    /// Parse and normalize a relay URL, naming the config key on failure.
    pub fn parse(value: &str) -> Result<Self, String> {
        let mut url = url::Url::parse(value)
            .map_err(|error| format!("{RELAY_URLS_KEY}: {value:?} is not a valid URL: {error}"))?;
        if url.scheme() != "https" {
            return Err(format!(
                "{RELAY_URLS_KEY}: {value:?} must use https, not {}",
                url.scheme()
            ));
        }
        if url.host_str().is_none() {
            return Err(format!("{RELAY_URLS_KEY}: {value:?} has no host"));
        }
        if !url.cannot_be_a_base() && !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(Self(url.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IrohRelayUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for IrohRelayUrl {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl<'de> Deserialize<'de> for IrohRelayUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// The validated `[iroh] relay_urls` list.
///
/// An empty list keeps iroh's default public relays. A non-empty list
/// replaces them with exactly these relays.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(transparent)]
pub struct IrohRelays(Vec<IrohRelayUrl>);

impl IrohRelays {
    pub fn as_slice(&self) -> &[IrohRelayUrl] {
        &self.0
    }

    pub fn iter(&self) -> std::slice::Iter<'_, IrohRelayUrl> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl<'de> Deserialize<'de> for IrohRelays {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Vec::<String>::deserialize(deserializer)?;
        let mut seen = BTreeSet::new();
        let mut relays = Vec::with_capacity(raw.len());
        for value in raw {
            let relay = IrohRelayUrl::parse(&value).map_err(serde::de::Error::custom)?;
            if !seen.insert(relay.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "{RELAY_URLS_KEY}: duplicate relay URL {relay:?}"
                )));
            }
            relays.push(relay);
        }
        Ok(Self(relays))
    }
}

/// Public-key Harness API and daemon federation listener (requires the `iroh`
/// build feature).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
    /// Reach peers only through the relay, never by direct IP paths. For
    /// networks that block direct UDP, and to test the relayed path.
    pub relay_only: bool,
    /// Aggregate sender limit for federated blobs on relay paths, in KiB/s.
    pub relay_blob_kib_per_sec: NonZeroU32,
    /// Relay servers for iroh connections. Empty uses iroh's public relays.
    /// A non-empty list replaces them with these HTTPS URLs.
    pub relay_urls: IrohRelays,
}

impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_only: false,
            relay_blob_kib_per_sec: NonZeroU32::new(64).unwrap_or(NonZeroU32::MIN),
            relay_urls: IrohRelays::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_list(values: &[&str]) -> Result<IrohRelays, toml::de::Error> {
        let list = values
            .iter()
            .map(|value| format!("{value:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        toml::from_str(&format!("relay_urls = [{list}]\n"))
            .map(|config: IrohConfig| config.relay_urls)
    }

    #[test]
    fn empty_list_is_the_default_and_keeps_public_relays() {
        let config: IrohConfig = toml::from_str("").unwrap();
        assert!(config.relay_urls.is_empty());
        assert_eq!(config.relay_urls, IrohConfig::default().relay_urls);
        let empty: IrohConfig = toml::from_str("relay_urls = []\n").unwrap();
        assert!(empty.relay_urls.is_empty());
    }

    #[test]
    fn relay_url_keeps_a_path_prefix() {
        let relays = parse_list(&["https://relay.example/prefix"]).unwrap();
        assert_eq!(
            relays.as_slice(),
            &[IrohRelayUrl::parse("https://relay.example/prefix/").unwrap()]
        );
        assert_eq!(
            relays.as_slice()[0].as_str(),
            "https://relay.example/prefix/"
        );
    }

    #[test]
    fn non_https_relay_url_is_rejected_with_the_key_name() {
        let error = parse_list(&["http://relay.example/prefix"]).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("iroh.relay_urls"), "{text}");
        assert!(text.contains("https"), "{text}");
    }

    #[test]
    fn unparseable_relay_url_is_rejected_with_the_key_name() {
        for value in ["not a url", "https://", "https://relay example/"] {
            let error = parse_list(&[value]).unwrap_err();
            let text = error.to_string();
            assert!(text.contains("iroh.relay_urls"), "{value:?}: {text}");
        }
    }

    #[test]
    fn duplicate_relay_urls_are_rejected_with_the_key_name() {
        for pair in [
            [
                "https://relay.example/prefix",
                "https://relay.example/prefix",
            ],
            [
                "https://relay.example/prefix",
                "https://relay.example/prefix/",
            ],
            ["https://Relay.Example", "https://relay.example/"],
        ] {
            let error = parse_list(&pair).unwrap_err();
            let text = error.to_string();
            assert!(text.contains("iroh.relay_urls"), "{pair:?}: {text}");
            assert!(text.contains("duplicate"), "{pair:?}: {text}");
        }
    }

    #[test]
    fn relay_urls_roundtrip_through_toml() {
        let config: IrohConfig =
            toml::from_str("relay_urls = [\"https://relay.example/prefix\"]\n").unwrap();
        let encoded = toml::to_string(&config).unwrap();
        let decoded: IrohConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.relay_urls, config.relay_urls);
        assert_eq!(
            decoded.relay_urls.as_slice()[0].as_str(),
            "https://relay.example/prefix/"
        );
    }
}
