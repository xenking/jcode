use super::auth::{is_valid_hex_token, parse_bearer_token, ws_error_response};
use super::registry::DeviceCredential;
use super::{DeviceRegistry, DeviceScope};
use rand::Rng;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{
    HeaderMap, HeaderName, HeaderValue, StatusCode, header,
};

pub(super) const TICKET_PATH: &str = "/harness/v1/ticket";
const PROTOCOL: &str = "jcode-harness-v1";
const TICKET_PREFIX: &str = "jcode-ticket.";
const LIFETIME: Duration = Duration::from_secs(30);
const MAX_TICKETS: usize = 256;
const MAX_PER_DEVICE: usize = 8;
const FORWARDED_PROTO: &str = "x-forwarded-proto";

pub(super) struct BrowserTickets {
    origin: String,
    authority: String,
    https: bool,
    pending: Mutex<HashMap<String, Ticket>>,
}

struct Ticket {
    expires: Instant,
    credential: DeviceCredential,
}

impl BrowserTickets {
    pub(super) fn new(origin: &str, listen: SocketAddr) -> Option<Self> {
        let url = url::Url::parse(origin).ok()?;
        let https = url.scheme() == "https";
        let direct_loopback = url.scheme() == "http"
            && url
                .host_str()?
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .ok()
                == Some(listen.ip())
            && url.port_or_known_default() == Some(listen.port());
        if !listen.ip().is_loopback()
            || !(https || direct_loopback)
            || url.origin().ascii_serialization() != origin
        {
            return None;
        }
        Some(Self {
            origin: origin.to_owned(),
            authority: origin.split_once("://")?.1.to_owned(),
            https,
            pending: Mutex::default(),
        })
    }

    pub(super) fn accepts_asset(&self, head: &[u8]) -> bool {
        let mut entries = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut entries);
        if request.parse(head) != Ok(httparse::Status::Complete(head.len()))
            || request.method != Some("GET")
            || request.version != Some(1)
        {
            return false;
        }
        let Ok(headers) = parse_headers(request.headers) else {
            return false;
        };
        self.authority_matches(&headers)
            && (!headers.contains_key(header::ORIGIN)
                || single_header(&headers, header::ORIGIN.as_str()) == Some(self.origin.as_str()))
            && !headers.contains_key(header::TRANSFER_ENCODING)
            && !headers.contains_key(header::CONTENT_LENGTH)
    }

    fn authority_matches(&self, headers: &HeaderMap) -> bool {
        let scheme_matches = if self.https {
            single_header(headers, FORWARDED_PROTO) == Some("https")
        } else {
            !headers.contains_key(FORWARDED_PROTO)
        };
        scheme_matches
            && single_header(headers, header::HOST.as_str())
                .is_some_and(|host| host.eq_ignore_ascii_case(&self.authority))
    }

    fn origin_matches(&self, headers: &HeaderMap) -> bool {
        self.authority_matches(headers)
            && single_header(headers, header::ORIGIN.as_str()) == Some(self.origin.as_str())
    }

    pub(super) fn origin(&self) -> &str {
        &self.origin
    }

    fn issue(&self, credential: DeviceCredential, now: Instant) -> Option<String> {
        let mut pending = self.pending.lock().ok()?;
        pending.retain(|_, grant| grant.expires > now);
        if pending.len() >= MAX_TICKETS
            || pending
                .values()
                .filter(|grant| grant.credential == credential)
                .count()
                >= MAX_PER_DEVICE
        {
            return None;
        }
        loop {
            let id = hex::encode(rand::rng().random::<[u8; 32]>());
            if let std::collections::hash_map::Entry::Vacant(entry) = pending.entry(id.clone()) {
                entry.insert(Ticket {
                    expires: now + LIFETIME,
                    credential,
                });
                return Some(id);
            }
        }
    }

    fn redeem(&self, id: &str, now: impl FnOnce() -> Instant) -> Option<DeviceCredential> {
        let grant = self.pending.lock().ok()?.remove(id)?;
        (grant.expires > now()).then_some(grant.credential)
    }

    fn issue_from_request(&self, head: &[u8]) -> Result<String, StatusCode> {
        let mut entries = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut entries);
        let end = request.parse(head).map_err(|_| StatusCode::BAD_REQUEST)?;
        if end != httparse::Status::Complete(head.len())
            || request.path != Some(TICKET_PATH)
            || request.version != Some(1)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        if request.method != Some("POST") {
            return Err(StatusCode::METHOD_NOT_ALLOWED);
        }

        let headers = parse_headers(request.headers)?;
        if headers.contains_key(header::TRANSFER_ENCODING)
            || (headers.contains_key(header::CONTENT_LENGTH)
                && single_header(&headers, header::CONTENT_LENGTH.as_str()) != Some("0"))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        if !self.origin_matches(&headers) {
            return Err(StatusCode::FORBIDDEN);
        }
        let bearer = single_header(&headers, header::AUTHORIZATION.as_str())
            .and_then(parse_bearer_token)
            .filter(|token| is_valid_hex_token(token))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let credential = DeviceRegistry::load()
            .validate_token(bearer)
            .filter(|device| device.scope == DeviceScope::Harness)
            .map(DeviceCredential::from)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        self.issue(credential, Instant::now())
            .ok_or(StatusCode::TOO_MANY_REQUESTS)
    }

    #[expect(
        clippy::result_large_err,
        reason = "Tungstenite requires ErrorResponse"
    )]
    pub(super) fn authorize_upgrade(
        &self,
        request: &Request,
        response: &mut Response,
    ) -> Result<DeviceCredential, ErrorResponse> {
        let headers = request.headers();
        if !self.origin_matches(headers) {
            return Err(ws_error_response(
                403,
                "Forbidden",
                "Browser origin not allowed",
            ));
        }
        if request.uri().query().is_some()
            || request.uri().authority().is_some()
            || headers.contains_key(header::AUTHORIZATION)
        {
            return Err(invalid_ticket());
        }

        let offer =
            single_header(headers, header::SEC_WEBSOCKET_PROTOCOL.as_str()).unwrap_or_default();
        let mut protocols = offer.split(',').map(str::trim);
        let ticket = match (protocols.next(), protocols.next(), protocols.next()) {
            (Some(PROTOCOL), Some(ticket), None) | (Some(ticket), Some(PROTOCOL), None) => ticket,
            _ => return Err(invalid_ticket()),
        };
        let id = ticket
            .strip_prefix(TICKET_PREFIX)
            .filter(|id| is_valid_hex_token(id))
            .ok_or_else(invalid_ticket)?;
        let credential = self.redeem(id, Instant::now).ok_or_else(invalid_ticket)?;
        response.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(PROTOCOL),
        );
        Ok(credential)
    }
}

fn parse_headers(entries: &[httparse::Header<'_>]) -> Result<HeaderMap, StatusCode> {
    let mut headers = HeaderMap::new();
    for entry in entries {
        let name =
            HeaderName::from_bytes(entry.name.as_bytes()).map_err(|_| StatusCode::BAD_REQUEST)?;
        let value = HeaderValue::from_bytes(entry.value).map_err(|_| StatusCode::BAD_REQUEST)?;
        headers.append(name, value);
    }
    Ok(headers)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

pub(super) fn offers_ticket(request: &Request) -> bool {
    request
        .headers()
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .any(|offer| offer == PROTOCOL || offer.starts_with(TICKET_PREFIX))
}

fn invalid_ticket() -> ErrorResponse {
    ws_error_response(401, "Unauthorized", "Invalid or expired browser ticket")
}

pub(super) fn ticket_response(browser: Option<&BrowserTickets>, head: &[u8]) -> Vec<u8> {
    let (status, body) = match browser
        .ok_or(StatusCode::NOT_FOUND)
        .and_then(|browser| browser.issue_from_request(head))
    {
        Ok(ticket) => (
            StatusCode::OK,
            serde_json::json!({"ticket": ticket, "expires_in": LIFETIME.as_secs()}),
        ),
        Err(status) => (
            status,
            serde_json::json!({"error": status.canonical_reason().unwrap_or("Request failed")}),
        ),
    };
    let body = body.to_string();
    format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        status, body.len(), body
    ).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_origin_only_allows_direct_literal_loopback_at_the_listening_port() {
        let local = "127.0.0.1:7643".parse().unwrap();
        assert!(BrowserTickets::new("http://127.0.0.1:7643", local).is_some());
        for origin in [
            "http://127.0.0.1:7644",
            "http://localhost:7643",
            "http://10.0.0.1:7643",
            "https://example.test/",
            "https://example.test/path",
            "https://user@example.test",
            "https://example.test?query",
            "https://example.test#fragment",
        ] {
            assert!(
                BrowserTickets::new(origin, local).is_none(),
                "accepted {origin}"
            );
        }
        assert!(
            BrowserTickets::new("https://example.test", "0.0.0.0:7643".parse().unwrap()).is_none()
        );
    }

    #[test]
    fn outstanding_tickets_expire_and_free_bounded_capacity() {
        fn credential(hash: &str) -> DeviceCredential {
            DeviceCredential::from(&super::super::PairedDevice {
                scope: DeviceScope::Harness,
                id: hash.into(),
                name: hash.into(),
                apns_token: None,
                token_hash: hash.into(),
                paired_at: String::new(),
                last_seen: String::new(),
            })
        }
        let store =
            BrowserTickets::new("https://example.test", "127.0.0.1:7643".parse().unwrap()).unwrap();
        let now = Instant::now();
        let first = store.issue(credential("first"), now).unwrap();
        for _ in 1..8 {
            assert!(store.issue(credential("first"), now).is_some());
        }
        assert!(store.issue(credential("first"), now).is_none());
        for index in 8..256 {
            assert!(
                store
                    .issue(credential(&format!("device-{index}")), now)
                    .is_some()
            );
        }
        assert!(store.issue(credential("overflow"), now).is_none());
        let deadline = now + Duration::from_secs(30);
        assert!(store.redeem(&first, || deadline).is_none());
        let fresh = store.issue(credential("overflow"), deadline).unwrap();
        assert!(store.redeem(&fresh, || deadline) == Some(credential("overflow")));
        assert!(store.redeem(&fresh, || deadline).is_none());
    }
}
