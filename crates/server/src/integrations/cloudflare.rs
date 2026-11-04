use docktornet_core::labels::CloudflareDns;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::CloudflareConfig;

/// Per-request timeout for Cloudflare API calls.  Without it a hung Cloudflare
/// edge (as opposed to a refused connection) would block a reconcile
/// indefinitely, holding the global reconcile lock and stalling every machine's
/// updates.  Mirrors the protection already applied to the NPM client.
const CF_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Fallback back-off after a 429 that carries no (or an unparseable) Retry-After
/// header, so we still stop hammering the API for a sensible interval.
const DEFAULT_CF_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);

/// Prefix of the ownership marker docktornet writes as a record's `comment`,
/// followed by the owning service ID (ADR 0001).
pub const MARKER_PREFIX: &str = "docktornet:";

/// Longest comment Cloudflare accepts on the Free plan. Docktornet uses it on
/// every plan.
pub const COMMENT_MAX_CHARS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DnsRecordPayload {
    #[serde(rename = "type")]
    pub record_type: String,
    pub name: String,
    pub content: String,
    pub proxied: bool,
    pub ttl: u32,
    /// The ownership marker. A PUT overwrites the whole record, so every
    /// create and update carries `comment`. It is `None` only when the service
    /// ID is too long for a marker, and is then sent empty, leaving no comment.
    #[serde(serialize_with = "comment_or_empty")]
    pub comment: Option<String>,
}

fn comment_or_empty<S: serde::Serializer>(
    comment: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(comment.as_deref().unwrap_or_default())
}

#[derive(Clone)]
pub struct CloudflareClient {
    api_token: String,
    /// Every managed zone ID, the default zone first.
    zone_ids: Vec<String>,
    base_url: String,
    http: Client,
    /// Instant until which further calls are suppressed after a 429.  Shared
    /// across clones so every reconcile honours the same back-off window.
    rate_limited_until: Arc<Mutex<Option<Instant>>>,
    /// Each managed zone, by ID, once a fetch of it has succeeded. A zone
    /// never changes for its ID, so every later call, on every clone, reads it
    /// from here.
    zones: Arc<Mutex<HashMap<String, Zone>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum CloudflareError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("cloudflare api error")]
    Api,
    #[error("cloudflare rate limited")]
    RateLimited { retry_after: Option<Duration> },
}

impl CloudflareError {
    /// Whether asking again later cannot help: Cloudflare answered, and the
    /// answer was a refusal other than a rate limit.
    fn is_definitive(&self) -> bool {
        match self {
            Self::Api => true,
            Self::Http(err) => err
                .status()
                .is_some_and(|status| status.is_client_error() && status.as_u16() != 429),
            Self::RateLimited { .. } => false,
        }
    }
}

/// Why the managed zones could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ZoneError {
    #[error("cannot read Cloudflare zone '{zone_id}': {source}")]
    Unreadable {
        zone_id: String,
        source: CloudflareError,
    },
    #[error("Cloudflare zones '{first}' and '{second}' are both named '{name}'")]
    SameName {
        first: String,
        second: String,
        name: String,
    },
}

impl ZoneError {
    /// Whether the configuration itself is wrong, so the server cannot start,
    /// rather than Cloudflare being out of reach for now.
    pub fn is_definitive(&self) -> bool {
        match self {
            Self::Unreadable { source, .. } => source.is_definitive(),
            Self::SameName { .. } => true,
        }
    }
}

/// The managed zones with their names, the default zone first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedZones {
    zones: Vec<Zone>,
}

impl ManagedZones {
    pub fn default_zone(&self) -> &Zone {
        &self.zones[0]
    }

    pub fn all(&self) -> &[Zone] {
        &self.zones
    }

    /// The managed zone named `name`, ignoring case and a trailing dot.
    pub fn by_name(&self, name: &str) -> Option<&Zone> {
        self.zones.iter().find(|zone| zone.is_named(name))
    }

    /// The zone a `cf.dns` label set asks for: the one its zone label names,
    /// or the default zone without one. A name that is no managed zone is a
    /// label error, returned as its reason.
    pub fn for_labels(&self, dns: &CloudflareDns) -> Result<&Zone, String> {
        match &dns.zone {
            None => Ok(self.default_zone()),
            Some(name) => self
                .by_name(name)
                .ok_or_else(|| format!("cf.dns: zone '{name}' is not a managed zone")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ZoneResponse {
    pub success: bool,
    pub result: Zone,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Zone {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DnsRecordResponse {
    pub success: bool,
    pub result: DnsRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DnsRecord {
    pub id: String,
    #[serde(rename = "type", default)]
    pub record_type: String,
    pub name: String,
    // Defaults, so one unusual record in a whole-zone listing cannot fail it.
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub proxied: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

impl Zone {
    /// Whether the zone is called `name`, ignoring case and a trailing dot.
    fn is_named(&self, name: &str) -> bool {
        self.name
            .trim_end_matches('.')
            .eq_ignore_ascii_case(name.trim_end_matches('.'))
    }
}

impl DnsRecord {
    /// The record's comment, with an empty one read as none.
    pub fn comment(&self) -> Option<&str> {
        self.comment
            .as_deref()
            .filter(|comment| !comment.is_empty())
    }

    /// The service ID the record's ownership marker names, if it has one.
    pub fn marker_owner(&self) -> Option<&str> {
        self.comment()?.strip_prefix(MARKER_PREFIX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DnsRecordListResponse {
    pub success: bool,
    pub result: Vec<DnsRecord>,
    #[serde(default)]
    pub result_info: Option<ResultInfo>,
}

/// The page a list response holds, out of how many.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResultInfo {
    pub page: u32,
    pub total_pages: u32,
}

/// Records asked for per page when listing the whole zone.
const LIST_PAGE_SIZE: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct DeleteResponse {
    pub success: bool,
}

impl CloudflareClient {
    pub fn new(config: CloudflareConfig) -> Self {
        Self::with_base_url(config, crate::config::CLOUDFLARE_API_URL)
    }

    pub fn with_base_url(config: CloudflareConfig, base_url: impl Into<String>) -> Self {
        Self::with_base_url_and_timeout(config, base_url, CF_REQUEST_TIMEOUT)
    }

    pub fn with_base_url_and_timeout(
        config: CloudflareConfig,
        base_url: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let http = Client::builder()
            .timeout(timeout)
            .build()
            .expect("failed to build Cloudflare HTTP client");

        Self {
            api_token: config.api_token.expose().to_owned(),
            zone_ids: config.zone_ids().map(str::to_string).collect(),
            base_url,
            http,
            rate_limited_until: Arc::new(Mutex::new(None)),
            zones: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Every managed zone ID, the default zone first.
    pub fn zone_ids(&self) -> &[String] {
        &self.zone_ids
    }

    /// Whether `zone_id` is a managed zone. Docktornet never writes to a zone
    /// that is not.
    pub fn manages(&self, zone_id: &str) -> bool {
        self.zone_ids.iter().any(|id| id == zone_id)
    }

    /// Reject a call locally if we are still inside a 429 back-off window, so a
    /// rate-limited state does not turn every push and resync into another
    /// request fired straight into the limit.
    fn check_rate_limit(&self) -> Result<(), CloudflareError> {
        let guard = self
            .rate_limited_until
            .lock()
            .expect("cloudflare rate-limit mutex poisoned");
        if let Some(until) = *guard
            && let Some(remaining) = until.checked_duration_since(Instant::now())
        {
            return Err(CloudflareError::RateLimited {
                retry_after: Some(remaining),
            });
        }
        Ok(())
    }

    /// Open the back-off window after a 429, honouring Retry-After when present.
    fn trip_rate_limit(&self, retry_after: Option<Duration>) {
        let backoff = retry_after.unwrap_or(DEFAULT_CF_RATE_LIMIT_BACKOFF);
        let mut guard = self
            .rate_limited_until
            .lock()
            .expect("cloudflare rate-limit mutex poisoned");
        *guard = Some(Instant::now() + backoff);
    }

    /// Convert a 429 response into a typed RateLimited error and trip the
    /// back-off gate; pass every other response through untouched.
    fn guard_rate_limit(
        &self,
        resp: reqwest::Response,
    ) -> Result<reqwest::Response, CloudflareError> {
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(resp.headers());
            self.trip_rate_limit(retry_after);
            return Err(CloudflareError::RateLimited { retry_after });
        }
        Ok(resp)
    }

    /// Every managed zone with its name, the default zone first. Each zone
    /// reaches Cloudflare only until a fetch of it succeeds; a failed fetch is
    /// not cached, so the next call tries again. Two zones with one name are
    /// refused, since a zone label could not tell them apart.
    pub async fn zones(&self) -> Result<ManagedZones, ZoneError> {
        let mut zones: Vec<Zone> = Vec::with_capacity(self.zone_ids.len());
        for zone_id in &self.zone_ids {
            let zone = self
                .zone(zone_id)
                .await
                .map_err(|source| ZoneError::Unreadable {
                    zone_id: zone_id.clone(),
                    source,
                })?;
            if let Some(first) = zones.iter().find(|seen| seen.is_named(&zone.name)) {
                return Err(ZoneError::SameName {
                    first: first.id.clone(),
                    second: zone_id.clone(),
                    name: first.name.trim_end_matches('.').to_string(),
                });
            }
            zones.push(zone);
        }
        Ok(ManagedZones { zones })
    }

    /// The zone `zone_id`, from the cache once a fetch has succeeded.
    pub async fn zone(&self, zone_id: &str) -> Result<Zone, CloudflareError> {
        if let Some(zone) = self
            .zones
            .lock()
            .expect("cloudflare zone mutex poisoned")
            .get(zone_id)
            .cloned()
        {
            return Ok(zone);
        }
        self.check_rate_limit()?;
        let resp = self
            .http
            .get(self.endpoint(&format!("zones/{zone_id}")))
            .bearer_auth(&self.api_token)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?.error_for_status()?;

        let response = resp.json::<ZoneResponse>().await?;
        let mut zone = response.result_if_success()?;
        // The cache and every caller key a zone by the ID they asked for.
        zone.id = zone_id.to_string();
        self.zones
            .lock()
            .expect("cloudflare zone mutex poisoned")
            .insert(zone_id.to_string(), zone.clone());
        Ok(zone)
    }

    pub async fn find_record_by_name(
        &self,
        zone_id: &str,
        name: &str,
    ) -> Result<Option<DnsRecord>, CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .get(self.endpoint(&format!("zones/{zone_id}/dns_records")))
            .query(&[("type", "CNAME"), ("name", name)])
            .bearer_auth(&self.api_token)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?.error_for_status()?;

        let response = resp.json::<DnsRecordListResponse>().await?;
        if !response.success {
            return Err(CloudflareError::Api);
        }

        Ok(response.result.into_iter().next())
    }

    /// The record whose comment is exactly `comment`. Cloudflare's
    /// `comment.exact` filter ignores case, so the match is checked again here.
    pub async fn find_record_by_marker(
        &self,
        zone_id: &str,
        comment: &str,
    ) -> Result<Option<DnsRecord>, CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .get(self.endpoint(&format!("zones/{zone_id}/dns_records")))
            .query(&[("comment.exact", comment)])
            .bearer_auth(&self.api_token)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?.error_for_status()?;

        let response = resp.json::<DnsRecordListResponse>().await?;
        if !response.success {
            return Err(CloudflareError::Api);
        }

        Ok(response
            .result
            .into_iter()
            .find(|record| record.comment() == Some(comment)))
    }

    /// Every DNS record in the zone, of any type, following Cloudflare's
    /// pagination. A response without `result_info` is read as the only page.
    pub async fn list_records(&self, zone_id: &str) -> Result<Vec<DnsRecord>, CloudflareError> {
        let mut records = Vec::new();
        let mut page = 1u32;
        loop {
            self.check_rate_limit()?;
            let resp = self
                .http
                .get(self.endpoint(&format!("zones/{zone_id}/dns_records")))
                .query(&[
                    ("page", page.to_string()),
                    ("per_page", LIST_PAGE_SIZE.to_string()),
                ])
                .bearer_auth(&self.api_token)
                .send()
                .await?;
            let resp = self.guard_rate_limit(resp)?.error_for_status()?;

            let response = resp.json::<DnsRecordListResponse>().await?;
            if !response.success {
                return Err(CloudflareError::Api);
            }
            let empty = response.result.is_empty();
            records.extend(response.result);
            match response.result_info {
                Some(info) if !empty && info.page < info.total_pages => page = info.page + 1,
                _ => return Ok(records),
            }
        }
    }

    pub async fn create_record(
        &self,
        zone_id: &str,
        payload: &DnsRecordPayload,
    ) -> Result<DnsRecord, CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .post(self.endpoint(&format!("zones/{zone_id}/dns_records")))
            .bearer_auth(&self.api_token)
            .json(payload)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?.error_for_status()?;

        let response = resp.json::<DnsRecordResponse>().await?;
        response.result_if_success()
    }

    pub async fn update_record(
        &self,
        zone_id: &str,
        id: &str,
        payload: &DnsRecordPayload,
    ) -> Result<DnsRecord, CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .put(self.endpoint(&format!("zones/{zone_id}/dns_records/{id}")))
            .bearer_auth(&self.api_token)
            .json(payload)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?.error_for_status()?;

        let response = resp.json::<DnsRecordResponse>().await?;
        response.result_if_success()
    }

    pub async fn get_record(
        &self,
        zone_id: &str,
        id: &str,
    ) -> Result<Option<DnsRecord>, CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .get(self.endpoint(&format!("zones/{zone_id}/dns_records/{id}")))
            .bearer_auth(&self.api_token)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let response = resp.json::<DnsRecordResponse>().await?;
        Ok(Some(response.result_if_success()?))
    }

    pub async fn delete_record(&self, zone_id: &str, id: &str) -> Result<(), CloudflareError> {
        self.check_rate_limit()?;
        let resp = self
            .http
            .delete(self.endpoint(&format!("zones/{zone_id}/dns_records/{id}")))
            .bearer_auth(&self.api_token)
            .send()
            .await?;
        let resp = self.guard_rate_limit(resp)?;
        // An already-absent record is the desired end state: treat 404 as a
        // successful delete so the caller can clear its DB pointer and cache the
        // intent hash instead of retrying forever.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let resp = resp.error_for_status()?;

        let response = resp.json::<DeleteResponse>().await?;
        if response.success {
            Ok(())
        } else {
            Err(CloudflareError::Api)
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path)
    }
}

impl ZoneResponse {
    fn result_if_success(self) -> Result<Zone, CloudflareError> {
        if self.success {
            Ok(self.result)
        } else {
            Err(CloudflareError::Api)
        }
    }
}

impl DnsRecordResponse {
    fn result_if_success(self) -> Result<DnsRecord, CloudflareError> {
        if self.success {
            Ok(self.result)
        } else {
            Err(CloudflareError::Api)
        }
    }
}

/// Parse a Retry-After header expressed as delta-seconds (the form Cloudflare
/// uses).  The HTTP-date form is not honoured and falls back to the default
/// back-off.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs: u64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

/// The ownership marker comment for `service_id`, or `None` with a warning
/// when it would be longer than Cloudflare accepts.
pub fn marker_comment(service_id: &str) -> Option<String> {
    let comment = format!("{MARKER_PREFIX}{service_id}");
    if comment.chars().count() > COMMENT_MAX_CHARS {
        tracing::warn!(
            service_id,
            max_chars = COMMENT_MAX_CHARS,
            "service ID too long for a Cloudflare ownership marker; the record gets no comment"
        );
        return None;
    }
    Some(comment)
}

pub fn dns_payload(dns: &CloudflareDns, zone_name: &str, service_id: &str) -> DnsRecordPayload {
    let name = format!(
        "{}.{}",
        dns.name.trim_end_matches('.'),
        zone_name.trim_end_matches('.')
    );

    DnsRecordPayload {
        record_type: "CNAME".to_string(),
        name,
        content: dns.target.clone(),
        proxied: dns.proxied,
        ttl: 1,
        comment: marker_comment(service_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    #[test]
    fn builds_cname_payload() {
        let dns = CloudflareDns {
            name: "app".to_string(),
            target: "home.example.com".to_string(),
            proxied: true,
            zone: None,
        };

        let payload = dns_payload(&dns, "example.com", "m1/app");

        assert_eq!(
            payload,
            DnsRecordPayload {
                record_type: "CNAME".to_string(),
                name: "app.example.com".to_string(),
                content: "home.example.com".to_string(),
                proxied: true,
                ttl: 1,
                comment: Some("docktornet:m1/app".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn zone_retries_a_failed_fetch_and_then_serves_the_cached_zone() {
        let mut server = Server::new_async().await;
        let failing = server
            .mock("GET", "/zones/z")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;
        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "z".to_string(),
                extra_zone_ids: Vec::new(),
            },
            server.url(),
        );

        client.zone("z").await.unwrap_err();
        failing.assert_async().await;
        failing.remove_async().await;

        let working = server
            .mock("GET", "/zones/z")
            .with_status(200)
            .with_body(r#"{"success":true,"result":{"id":"z","name":"example.com"}}"#)
            .expect(1)
            .create_async()
            .await;
        let expected = Zone {
            id: "z".to_string(),
            name: "example.com".to_string(),
        };
        assert_eq!(client.zone("z").await.unwrap(), expected);
        assert_eq!(client.clone().zone("z").await.unwrap(), expected);
        working.assert_async().await;
    }

    #[tokio::test]
    async fn find_record_by_name_uses_injected_base_url_and_auth_headers() {
        let mut server = Server::new_async().await;
        let _mock = server
            .mock("GET", "/client/v4/zones/zone-123/dns_records")
            .match_header("authorization", "Bearer token-abc")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("type".into(), "CNAME".into()),
                Matcher::UrlEncoded("name".into(), "app.example.com".into()),
            ]))
            .with_status(200)
            .with_body(
                serde_json::json!({
                    "success": true,
                    "result": [{
                        "id": "rec-1",
                        "name": "app.example.com",
                        "content": "target.example.com",
                        "proxied": true
                    }]
                })
                .to_string(),
            )
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "token-abc".into(),
                zone_id: "zone-123".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        let record = client
            .find_record_by_name("zone-123", "app.example.com")
            .await
            .unwrap();

        assert_eq!(
            record,
            Some(DnsRecord {
                id: "rec-1".to_string(),
                record_type: String::new(),
                name: "app.example.com".to_string(),
                content: "target.example.com".to_string(),
                proxied: true,
                comment: None,
            })
        );
    }

    #[tokio::test]
    async fn list_records_follows_every_page() {
        let mut server = Server::new_async().await;
        let page = |n: u32, id: &str, name: &str| {
            serde_json::json!({
                "success": true,
                "result": [{
                    "id": id,
                    "type": "A",
                    "name": name,
                    "content": "192.0.2.1",
                    "proxied": false,
                    "comment": null
                }],
                "result_info": {"page": n, "per_page": 1000, "total_pages": 2, "count": 1, "total_count": 2}
            })
            .to_string()
        };
        let first = server
            .mock("GET", "/client/v4/zones/zone-123/dns_records")
            .match_header("authorization", "Bearer token-abc")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("page".into(), "1".into()),
                Matcher::UrlEncoded("per_page".into(), "1000".into()),
            ]))
            .with_status(200)
            .with_body(page(1, "rec-1", "a.example.com"))
            .create_async()
            .await;
        let second = server
            .mock("GET", "/client/v4/zones/zone-123/dns_records")
            .match_query(Matcher::UrlEncoded("page".into(), "2".into()))
            .with_status(200)
            .with_body(page(2, "rec-2", "b.example.com"))
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "token-abc".into(),
                zone_id: "zone-123".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        let records = client.list_records("zone-123").await.unwrap();
        first.assert_async().await;
        second.assert_async().await;
        let ids: Vec<_> = records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["rec-1", "rec-2"]);
        assert_eq!(records[0].record_type, "A");
    }

    #[tokio::test]
    async fn list_records_reads_a_response_without_result_info_as_one_page() {
        let mut server = Server::new_async().await;
        let m = server
            .mock("GET", "/client/v4/zones/zone-123/dns_records")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(
                r#"{"success":true,"result":[{"id":"rec-1","type":"CNAME","name":"a.example.com","content":"t","proxied":false}]}"#,
            )
            .expect(1)
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "token-abc".into(),
                zone_id: "zone-123".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        assert_eq!(client.list_records("zone-123").await.unwrap().len(), 1);
        m.assert_async().await;
    }

    #[tokio::test]
    async fn delete_record_returns_api_error_when_success_is_false() {
        let mut server = Server::new_async().await;
        let _mock = server
            .mock("DELETE", "/client/v4/zones/zone-123/dns_records/rec-42")
            .match_header("authorization", "Bearer token-abc")
            .with_status(200)
            .with_body(
                serde_json::json!({
                    "success": false,
                    "errors": [],
                    "messages": [],
                    "result": null
                })
                .to_string(),
            )
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "token-abc".into(),
                zone_id: "zone-123".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        let err = client
            .delete_record("zone-123", "rec-42")
            .await
            .unwrap_err();

        assert!(matches!(err, CloudflareError::Api));
    }

    #[tokio::test]
    async fn requests_time_out_against_an_unresponsive_server() {
        use std::time::{Duration, Instant};

        // A listener that accepts connections but never sends a response, so
        // the request hangs until the client's timeout fires (as opposed to a
        // fast connection-refused when nothing is listening). Without a request
        // timeout this would hang forever while the global reconcile lock is
        // held, stalling ingestion for every machine.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let client = CloudflareClient::with_base_url_and_timeout(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "zone-id".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("http://{addr}/client/v4"),
            Duration::from_millis(150),
        );

        let start = Instant::now();
        let err = client.zone("zone-id").await.unwrap_err();
        let elapsed = start.elapsed();

        match err {
            CloudflareError::Http(e) => {
                assert!(e.is_timeout(), "expected a timeout error, got: {e}")
            }
            other => panic!("expected http timeout error, got: {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "should time out promptly, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn delete_record_treats_404_as_success() {
        // Cloudflare returns 404 when the record is already gone.  Deleting an
        // already-absent record must be a no-op success, otherwise the caller
        // leaves a stale DB pointer and blocks intent-hash caching, retrying
        // forever.
        let mut server = Server::new_async().await;
        let m = server
            .mock("DELETE", "/client/v4/zones/zone-id/dns_records/gone")
            .with_status(404)
            .with_body(
                serde_json::json!({
                    "success": false,
                    "errors": [{ "code": 81044, "message": "Record does not exist." }],
                    "messages": [],
                    "result": null
                })
                .to_string(),
            )
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "zone-id".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        client.delete_record("zone-id", "gone").await.unwrap();
        m.assert_async().await;
    }

    #[tokio::test]
    async fn rate_limited_call_backs_off_without_hammering() {
        // Cloudflare returns 429 with a Retry-After when rate limited.  Without a
        // gate every subsequent snapshot push and resync would immediately fire
        // another request straight into the limit, never healing.  After a 429
        // the client must short-circuit further calls locally until the
        // Retry-After window elapses, and surface a typed RateLimited error.
        let mut server = Server::new_async().await;
        // Exactly one request may reach Cloudflare: the gate must block the
        // second call locally while the (300s) window is open.
        let m = server
            .mock("GET", "/client/v4/zones/zone-id")
            .with_status(429)
            .with_header("retry-after", "300")
            .with_body(r#"{"success":false,"errors":[{"code":10000,"message":"rate limited"}]}"#)
            .expect(1)
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "zone-id".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );

        let first = client.zone("zone-id").await.unwrap_err();
        assert!(
            matches!(first, CloudflareError::RateLimited { .. }),
            "a 429 must surface as RateLimited, got: {first:?}"
        );

        // Within the Retry-After window the next call must NOT hit the network.
        let second = client.zone("zone-id").await.unwrap_err();
        assert!(
            matches!(second, CloudflareError::RateLimited { .. }),
            "a call inside the backoff window must short-circuit as RateLimited, got: {second:?}"
        );

        m.assert_async().await;
    }

    #[tokio::test]
    async fn get_record_returns_none_on_404() {
        let mut server = Server::new_async().await;
        let m = server
            .mock("GET", "/client/v4/zones/zone-id/dns_records/recX")
            .with_status(404)
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "zone-id".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );
        let got = client.get_record("zone-id", "recX").await.unwrap();
        m.assert_async().await;
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn find_record_by_marker_matches_case_sensitively() {
        // Cloudflare's comment.exact filter ignores case, so it can return a
        // record marked for a service whose ID differs only in case.
        let mut server = Server::new_async().await;
        let m = server
            .mock("GET", "/client/v4/zones/zone-id/dns_records")
            .match_query(Matcher::UrlEncoded(
                "comment.exact".into(),
                "docktornet:m1/app".into(),
            ))
            .with_status(200)
            .with_body(
                serde_json::json!({
                    "success": true,
                    "result": [
                        {"id": "upper", "name": "a.example.com", "content": "t",
                         "proxied": false, "comment": "docktornet:m1/APP"},
                        {"id": "exact", "name": "b.example.com", "content": "t",
                         "proxied": false, "comment": "docktornet:m1/app"}
                    ]
                })
                .to_string(),
            )
            .create_async()
            .await;

        let client = CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "zone-id".to_string(),
                extra_zone_ids: Vec::new(),
            },
            format!("{}/client/v4", server.url()),
        );
        let found = client
            .find_record_by_marker("zone-id", "docktornet:m1/app")
            .await
            .unwrap()
            .unwrap();
        m.assert_async().await;
        assert_eq!(found.id, "exact");
    }

    #[test]
    fn marker_comment_stops_at_one_hundred_characters() {
        // "docktornet:" is 11 characters, so an 89-character ID fits exactly.
        let fits = "m".repeat(89);
        assert_eq!(marker_comment(&fits).map(|c| c.chars().count()), Some(100));
        assert_eq!(marker_comment(&"m".repeat(90)), None);
    }

    fn two_zone_client(server: &mockito::ServerGuard) -> CloudflareClient {
        CloudflareClient::with_base_url(
            CloudflareConfig {
                api_token: "t".into(),
                zone_id: "z".to_string(),
                extra_zone_ids: vec!["z2".to_string()],
            },
            server.url(),
        )
    }

    async fn zone_mock(server: &mut mockito::ServerGuard, id: &str, name: &str) -> mockito::Mock {
        server
            .mock("GET", format!("/zones/{id}").as_str())
            .with_status(200)
            .with_body(
                serde_json::json!({"success": true, "result": {"id": id, "name": name}})
                    .to_string(),
            )
            .create_async()
            .await
    }

    #[tokio::test]
    async fn zones_resolve_every_managed_zone_default_first() {
        let mut server = Server::new_async().await;
        zone_mock(&mut server, "z", "example.com").await;
        zone_mock(&mut server, "z2", "example.org").await;
        let client = two_zone_client(&server);

        let zones = client.zones().await.unwrap();

        assert_eq!(zones.default_zone().name, "example.com");
        let names: Vec<_> = zones.all().iter().map(|z| z.name.as_str()).collect();
        assert_eq!(names, ["example.com", "example.org"]);
        assert!(client.manages("z2"));
        assert!(!client.manages("z3"));
    }

    #[tokio::test]
    async fn a_zone_the_token_cannot_read_is_a_definitive_error_naming_it() {
        let mut server = Server::new_async().await;
        zone_mock(&mut server, "z", "example.com").await;
        server
            .mock("GET", "/zones/z2")
            .with_status(403)
            .with_body(r#"{"success":false,"errors":[{"code":9109,"message":"Unauthorized"}]}"#)
            .create_async()
            .await;

        let err = two_zone_client(&server).zones().await.unwrap_err();

        assert!(err.is_definitive(), "{err}");
        assert!(err.to_string().contains("'z2'"), "{err}");
    }

    #[tokio::test]
    async fn a_zone_out_of_reach_for_now_is_not_definitive() {
        let mut server = Server::new_async().await;
        server
            .mock("GET", "/zones/z")
            .with_status(503)
            .create_async()
            .await;

        let err = two_zone_client(&server).zones().await.unwrap_err();

        assert!(!err.is_definitive(), "{err}");
        assert!(err.to_string().contains("'z'"), "{err}");
    }

    #[tokio::test]
    async fn two_zones_with_one_name_are_refused_naming_both() {
        let mut server = Server::new_async().await;
        zone_mock(&mut server, "z", "example.com").await;
        zone_mock(&mut server, "z2", "Example.com.").await;

        let err = two_zone_client(&server).zones().await.unwrap_err();

        assert!(err.is_definitive(), "{err}");
        let message = err.to_string();
        assert!(
            message.contains("'z'") && message.contains("'z2'") && message.contains("example.com"),
            "{message}"
        );
    }

    #[test]
    fn a_zone_label_matches_ignoring_case_and_a_trailing_dot() {
        let zones = ManagedZones {
            zones: vec![
                Zone {
                    id: "z".into(),
                    name: "example.com".into(),
                },
                Zone {
                    id: "z2".into(),
                    name: "example.org".into(),
                },
            ],
        };
        let dns = |zone: Option<&str>| CloudflareDns {
            name: "app".into(),
            target: "t".into(),
            proxied: false,
            zone: zone.map(str::to_string),
        };
        assert_eq!(zones.for_labels(&dns(None)).unwrap().id, "z");
        for label in ["example.org", "EXAMPLE.org", "example.org."] {
            assert_eq!(
                zones.for_labels(&dns(Some(label))).unwrap().id,
                "z2",
                "{label}"
            );
        }
        assert_eq!(
            zones.for_labels(&dns(Some("example.net"))).unwrap_err(),
            "cf.dns: zone 'example.net' is not a managed zone"
        );
    }
}
