//! Minimal Namecheap XML API client: `domains.getList`, `domains.dns.getHosts`
//! and `domains.dns.setHosts`.
//!
//! The read path is deliberately strict. `setHosts` replaces every host record
//! in the zone, so a partial `getHosts` parse must fail loudly instead of
//! feeding an incomplete list back to the API.

use std::time::Duration;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use railgate_plugin::types::RpcError;

use crate::auth::Credentials;

/// Namecheap's default TTL is 1800s; the protocol default we use is 300s.
pub const DEFAULT_TTL: u32 = 300;
pub const MIN_TTL: u32 = 60;
pub const MAX_TTL: u32 = 60_000;

/// Record types Namecheap's `setHosts` accepts.
const SET_HOSTS_TYPES: &[&str] = &[
    "A", "AAAA", "ALIAS", "CAA", "CNAME", "MX", "MXE", "NS", "TXT", "URL", "URL301", "FRAME",
];

const EMAIL_TYPES: &[&str] = &["MX", "MXE", "FWD", "OX", "GMAIL", "NONE"];

/// Namecheap error numbers that mean "your credentials/IP are not accepted".
const AUTH_ERROR_NUMBERS: &[&str] = &["1011100", "1011101", "1011102", "1011105", "1011150"];

pub struct Client {
    http: reqwest::Client,
}

/// One host record as Namecheap stores it, relative to the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub hostname: String,
    pub record_type: String,
    pub address: String,
    pub mx_pref: Option<u16>,
    pub ttl: u32,
}

/// A complete `getHosts` result, sufficient to round-trip through `setHosts`.
#[derive(Debug, Clone)]
pub struct Zone {
    pub domain: String,
    pub email_type: Option<String>,
    pub hosts: Vec<Host>,
}

#[derive(Debug, Clone, Default)]
pub struct Domains {
    pub names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub number: Option<String>,
    pub message: String,
}

impl ApiError {
    pub fn to_rpc(&self) -> RpcError {
        let number = self.number.as_deref();
        let text = if self.message.trim().is_empty() {
            "no error text was returned".to_string()
        } else {
            self.message.trim().to_string()
        };

        if number
            .map(|number| AUTH_ERROR_NUMBERS.contains(&number))
            .unwrap_or(false)
        {
            return RpcError::not_authenticated(format!(
                "Namecheap rejected the credentials (error {n}): {text}. Check that API access is \
                 enabled and that this machine's public IPv4 is whitelisted in Namecheap Profile \
                 → Tools → Namecheap API Access, then run `railgate auth login namecheap`.",
                n = number.unwrap_or("?"),
            ));
        }

        match number {
            Some(number) => RpcError::provider(format!("Namecheap error {number}: {text}")),
            None => RpcError::provider(format!("Namecheap API error: {text}")),
        }
    }
}

#[derive(Debug, Clone)]
struct GetHostsMeta {
    domain: Option<String>,
    using_our_dns: Option<String>,
    email_type: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct RawHost {
    name: Option<String>,
    record_type: Option<String>,
    address: Option<String>,
    mx_pref: Option<String>,
    ttl: Option<String>,
    is_active: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct RawSetHosts {
    domain: Option<String>,
    is_success: Option<String>,
}

#[derive(Debug, Default)]
struct Parsed {
    status: Option<String>,
    errors: Vec<ApiError>,
    domains: Vec<String>,
    total: Option<u64>,
    get_hosts: Option<GetHostsMeta>,
    hosts: Vec<RawHost>,
    set_hosts: Option<RawSetHosts>,
}

impl Client {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("railgate-namecheap/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client with rustls should build");
        Self { http }
    }

    /// `domains.getList`, following Namecheap's paging.
    pub async fn list_domains(&self, credentials: &Credentials) -> Result<Domains, RpcError> {
        const PAGE_SIZE: u32 = 100;
        let mut page = 1u32;
        let mut names: Vec<String> = Vec::new();
        let mut total = None;

        loop {
            let parsed = self
                .call(
                    credentials,
                    "namecheap.domains.getList",
                    vec![
                        ("PageSize".to_string(), PAGE_SIZE.to_string()),
                        ("Page".to_string(), page.to_string()),
                        ("SortBy".to_string(), "NAME".to_string()),
                    ],
                )
                .await?;

            if let Some(remaining) = parsed.total {
                total = Some(remaining);
            }
            let page_count = parsed.domains.len();
            for name in parsed.domains {
                if !names.iter().any(|seen| seen.eq_ignore_ascii_case(&name)) {
                    names.push(name);
                }
            }

            let reached_total = total
                .map(|total| names.len() as u64 >= total)
                .unwrap_or(false);
            if page_count == 0 || reached_total || page >= 100 {
                break;
            }
            page += 1;
        }

        Ok(Domains { names })
    }

    /// Validate credentials with a tiny `domains.getList` call.
    pub async fn validate(&self, credentials: &Credentials) -> Result<(), RpcError> {
        self.call(
            credentials,
            "namecheap.domains.getList",
            vec![
                ("PageSize".to_string(), "1".to_string()),
                ("Page".to_string(), "1".to_string()),
            ],
        )
        .await
        .map(|_| ())
    }

    /// Read the complete host list for `zone`, refusing anything we could not
    /// faithfully write back with `setHosts`.
    pub async fn get_hosts(&self, credentials: &Credentials, zone: &str) -> Result<Zone, RpcError> {
        let (sld, tld) = crate::convert::split_domain(zone).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "zone {zone:?} is not a registered domain name (expected e.g. example.com)"
            ))
        })?;

        let parsed = self
            .call(
                credentials,
                "namecheap.domains.dns.getHosts",
                vec![("SLD".to_string(), sld), ("TLD".to_string(), tld)],
            )
            .await?;

        let meta = parsed.get_hosts.ok_or_else(|| {
            RpcError::provider(
                "Namecheap's response did not contain a getHosts result; refusing to write \
                 a partial record set.",
            )
        })?;

        match meta.using_our_dns.as_deref() {
            Some(value) if value.eq_ignore_ascii_case("true") => {}
            Some(value) if value.eq_ignore_ascii_case("false") => {
                return Err(RpcError::provider(format!(
                    "{zone} does not use Namecheap's DNS (getHosts reported \
                     IsUsingOurDNS=\"false\"), so its records cannot be managed here. Point the \
                     domain at Namecheap Basic/Premium DNS, or configure a different DNS plugin."
                )))
            }
            other => {
                return Err(RpcError::provider(format!(
                "Namecheap did not report whether {zone} uses its DNS (IsUsingOurDNS={other:?}); \
                     refusing to write because the host list may be incomplete."
            )))
            }
        }

        if let Some(domain) = meta.domain.as_deref() {
            if !domain.eq_ignore_ascii_case(zone.trim().trim_end_matches('.')) {
                return Err(RpcError::provider(format!(
                    "Namecheap returned DNS records for {domain}, expected {zone}; refusing to write."
                )));
            }
        }

        let email_type = match meta.email_type {
            Some(value) if value.trim().is_empty() => None,
            Some(value) => {
                let normalized = value.trim().to_ascii_uppercase();
                if !EMAIL_TYPES.contains(&normalized.as_str()) {
                    return Err(RpcError::provider(format!(
                        "Namecheap returned an unknown EmailType {value:?} for {zone}; refusing to \
                         write because the mail settings could not be preserved."
                    )));
                }
                Some(normalized)
            }
            None => None,
        };

        let mut hosts = Vec::with_capacity(parsed.hosts.len());
        for (index, raw) in parsed.hosts.into_iter().enumerate() {
            hosts.push(convert_host(raw, index, zone)?);
        }

        Ok(Zone {
            domain: crate::convert::clean_zone(zone),
            email_type,
            hosts,
        })
    }

    /// Replace the zone's host list. Callers must pass the full list produced
    /// by merging `get_hosts` with their change.
    pub async fn set_hosts(
        &self,
        credentials: &Credentials,
        zone: &str,
        email_type: Option<&str>,
        hosts: &[Host],
    ) -> Result<(), RpcError> {
        let (sld, tld) = crate::convert::split_domain(zone).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "zone {zone:?} is not a registered domain name (expected e.g. example.com)"
            ))
        })?;

        let mut params = vec![("SLD".to_string(), sld), ("TLD".to_string(), tld)];
        if let Some(email_type) = email_type {
            params.push(("EmailType".to_string(), email_type.to_string()));
        }

        for (index, host) in hosts.iter().enumerate() {
            let n = index + 1;
            params.push((format!("HostName{n}"), host.hostname.clone()));
            params.push((format!("RecordType{n}"), host.record_type.clone()));
            params.push((format!("Address{n}"), host.address.clone()));
            params.push((format!("TTL{n}"), host.ttl.to_string()));
            if matches!(host.record_type.as_str(), "MX" | "MXE") {
                let pref = host.mx_pref.ok_or_else(|| {
                    RpcError::provider(format!(
                        "refusing to write MX record {} without its MX preference",
                        host.hostname
                    ))
                })?;
                params.push((format!("MXPref{n}"), pref.to_string()));
            }
        }

        let parsed = self
            .call(credentials, "namecheap.domains.dns.setHosts", params)
            .await?;

        let result = parsed.set_hosts.ok_or_else(|| {
            RpcError::provider(
                "Namecheap's response did not contain a setHosts result; the write may not have \
                 been applied.",
            )
        })?;

        if let Some(domain) = result.domain.as_deref() {
            if !domain.eq_ignore_ascii_case(zone.trim().trim_end_matches('.')) {
                return Err(RpcError::provider(format!(
                    "Namecheap applied the DNS change to {domain}, expected {zone}."
                )));
            }
        }

        match result.is_success.as_deref() {
            Some(value) if value.eq_ignore_ascii_case("true") => Ok(()),
            Some(value) => Err(RpcError::provider(format!(
                "Namecheap did not apply the DNS change for {zone} (IsSuccess={value:?})."
            ))),
            None => Err(RpcError::provider(format!(
                "Namecheap did not confirm the DNS change for {zone} (no IsSuccess attribute); \
                 the write may not have been applied."
            ))),
        }
    }

    async fn call(
        &self,
        credentials: &Credentials,
        command: &str,
        extra: Vec<(String, String)>,
    ) -> Result<Parsed, RpcError> {
        let mut params: Vec<(String, String)> = vec![
            ("ApiUser".to_string(), credentials.api_user.clone()),
            ("ApiKey".to_string(), credentials.api_key.clone()),
            ("UserName".to_string(), credentials.username.clone()),
            ("ClientIp".to_string(), credentials.client_ip.clone()),
            ("Command".to_string(), command.to_string()),
        ];
        params.extend(extra);

        let response = self
            .http
            .post(credentials.api_base())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encode_form(&params))
            .send()
            .await
            .map_err(|err| {
                RpcError::provider(format!("could not reach the Namecheap API: {err}"))
            })?;

        let status = response.status();
        let body = response.text().await.map_err(|err| {
            RpcError::provider(format!("could not read the Namecheap API response: {err}"))
        })?;

        if !status.is_success() {
            return Err(RpcError::provider(format!(
                "Namecheap API returned HTTP {status}: {}",
                snippet(&body)
            )));
        }

        let parsed = parse_response(&body)?;

        let ok = parsed
            .status
            .as_deref()
            .map(|status| status.eq_ignore_ascii_case("ok"))
            .unwrap_or(false);
        if !ok || !parsed.errors.is_empty() {
            let error = parsed.errors.first().cloned().unwrap_or(ApiError {
                number: None,
                message: "Namecheap returned a non-OK response without an error".to_string(),
            });
            return Err(error.to_rpc());
        }

        Ok(parsed)
    }
}

fn encode_form(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding::encode(key),
                urlencoding::encode(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn snippet(body: &str) -> String {
    let trimmed = body.trim();
    let mut out: String = trimmed.chars().take(400).collect();
    if trimmed.chars().count() > 400 {
        out.push('…');
    }
    out
}

fn xml_error(err: impl std::fmt::Display) -> RpcError {
    RpcError::provider(format!(
        "could not parse the Namecheap XML response: {err}. Refusing to continue because treating \
         an incomplete response as complete could delete DNS records."
    ))
}

fn local_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name).to_ascii_lowercase()
}

fn attr(element: &BytesStart<'_>, name: &str) -> Result<Option<String>, RpcError> {
    for attribute in element.attributes().with_checks(false) {
        let attribute = attribute.map_err(xml_error)?;
        if attribute
            .key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(name.as_bytes())
        {
            let value = attribute
                .decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, element.decoder())
                .map_err(xml_error)?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

fn stack_has(stack: &[String], name: &str) -> bool {
    stack.iter().any(|item| item == name)
}

fn on_open(
    element: &BytesStart<'_>,
    stack: &[String],
    parsed: &mut Parsed,
) -> Result<(), RpcError> {
    let name = local_name(element.local_name().as_ref());
    match name.as_str() {
        "apiresponse" => {
            parsed.status = attr(element, "Status")?.map(|value| value.to_ascii_uppercase());
        }
        "error" => {
            parsed.errors.push(ApiError {
                number: attr(element, "Number")?,
                message: String::new(),
            });
        }
        "domain" if stack_has(stack, "domaingetlistresult") => {
            if let Some(domain) = attr(element, "Name")? {
                parsed.domains.push(domain);
            }
        }
        "domaindnsgethostsresult" => {
            parsed.get_hosts = Some(GetHostsMeta {
                domain: attr(element, "Domain")?,
                using_our_dns: attr(element, "IsUsingOurDNS")?,
                email_type: attr(element, "EmailType")?,
            });
        }
        "host" if stack_has(stack, "domaindnsgethostsresult") => {
            parsed.hosts.push(RawHost {
                name: attr(element, "Name")?,
                record_type: attr(element, "Type")?,
                address: attr(element, "Address")?,
                mx_pref: attr(element, "MXPref")?,
                ttl: attr(element, "TTL")?,
                is_active: attr(element, "IsActive")?,
            });
        }
        "domaindnssethostsresult" => {
            parsed.set_hosts = Some(RawSetHosts {
                domain: attr(element, "Domain")?,
                is_success: attr(element, "IsSuccess")?,
            });
        }
        _ => {}
    }
    Ok(())
}

fn parse_response(xml: &str) -> Result<Parsed, RpcError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut parsed = Parsed::default();
    let mut stack: Vec<String> = Vec::new();
    let mut text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                text.clear();
                on_open(&element, &stack, &mut parsed)?;
                stack.push(local_name(element.local_name().as_ref()));
            }
            Ok(Event::Empty(element)) => {
                text.clear();
                on_open(&element, &stack, &mut parsed)?;
            }
            Ok(Event::Text(value)) => {
                let decoded = value.decode().map_err(xml_error)?;
                let unescaped = quick_xml::escape::unescape(&decoded).map_err(xml_error)?;
                text.push_str(&unescaped);
            }
            Ok(Event::CData(value)) => {
                text.push_str(&value.decode().map_err(xml_error)?);
            }
            Ok(Event::End(element)) => {
                let name = local_name(element.local_name().as_ref());
                match name.as_str() {
                    "error" => {
                        if let Some(error) = parsed.errors.last_mut() {
                            if error.message.is_empty() {
                                error.message = text.trim().to_string();
                            }
                        }
                    }
                    "totalitems" => {
                        parsed.total = text.trim().parse::<u64>().ok();
                    }
                    _ => {}
                }
                stack.pop();
                text.clear();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(xml_error(err)),
        }
    }

    if parsed.status.is_none() {
        return Err(RpcError::provider(
            "the Namecheap response was not an <ApiResponse> document; refusing to write because \
             an incomplete read could delete DNS records.",
        ));
    }

    // quick-xml is not a validating parser: a truncated document can reach EOF
    // without an error. An unclosed element means the response was cut short,
    // and treating it as complete could drop records on the next setHosts.
    if !stack.is_empty() {
        return Err(RpcError::provider(format!(
            "the Namecheap response ended before </{}>; refusing to write because an incomplete \
             read could delete DNS records.",
            stack.last().map(String::as_str).unwrap_or("?")
        )));
    }

    Ok(parsed)
}

fn convert_host(raw: RawHost, index: usize, zone: &str) -> Result<Host, RpcError> {
    let record_number = index + 1;

    if let Some(is_active) = raw.is_active.as_deref() {
        if !is_active.eq_ignore_ascii_case("true") {
            return Err(RpcError::provider(format!(
                "{zone}: host record {record_number} is not active (IsActive={is_active:?}); railgate \
                 cannot represent inactive records, so it refuses to rewrite the zone."
            )));
        }
    }

    let hostname = required(raw.name, "Name", record_number, zone)?;
    let record_type = required(raw.record_type, "Type", record_number, zone)?
        .trim()
        .to_ascii_uppercase();
    let address = required(raw.address, "Address", record_number, zone)?;
    if address.trim().is_empty() {
        return Err(RpcError::provider(format!(
            "{zone}: host record {record_number} has an empty Address; refusing to rewrite it."
        )));
    }

    if !SET_HOSTS_TYPES.contains(&record_type.as_str()) {
        return Err(RpcError::provider(format!(
            "{zone}: host record {record_number} has record type {record_type}, which \
             domains.dns.setHosts cannot write back faithfully; refusing to rewrite the zone."
        )));
    }

    let ttl_text = required(raw.ttl, "TTL", record_number, zone)?;
    let ttl: u32 = ttl_text.trim().parse().map_err(|_| {
        RpcError::provider(format!(
            "{zone}: host record {record_number} has an invalid TTL {ttl_text:?}; refusing to \
             rewrite the zone."
        ))
    })?;
    if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
        return Err(RpcError::provider(format!(
            "{zone}: host record {record_number} has TTL {ttl}, outside Namecheap's supported \
             range {MIN_TTL}-{MAX_TTL}; refusing to rewrite the zone."
        )));
    }

    let mx_pref = if matches!(record_type.as_str(), "MX" | "MXE") {
        let text = required(raw.mx_pref, "MXPref", record_number, zone)?;
        let pref: u16 = text.trim().parse().map_err(|_| {
            RpcError::provider(format!(
                "{zone}: host record {record_number} has an invalid MX preference {text:?}; \
                 refusing to rewrite the zone."
            ))
        })?;
        Some(pref)
    } else {
        None
    };

    Ok(Host {
        hostname,
        record_type,
        address,
        mx_pref,
        ttl,
    })
}

fn required(
    value: Option<String>,
    field: &str,
    record_number: usize,
    zone: &str,
) -> Result<String, RpcError> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            RpcError::provider(format!(
            "{zone}: host record {record_number} is missing {field}; the getHosts response could \
             not be parsed completely and railgate refuses to rewrite the zone."
        ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_get_hosts_with_email_type_and_mx_priority() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<ApiResponse Status="OK" xmlns="http://api.namecheap.com/xml.response">
  <Errors />
  <Warnings />
  <RequestedCommand>namecheap.domains.dns.getHosts</RequestedCommand>
  <CommandResponse Type="namecheap.domains.dns.getHosts">
    <DomainDNSGetHostsResult Domain="example.com" IsUsingOurDNS="true" EmailType="MX">
      <host HostId="1" Name="@" Type="A" Address="198.51.100.1" MXPref="10" TTL="1800" IsActive="true" />
      <host HostId="2" Name="*" Type="CNAME" Address="example.com." MXPref="10" TTL="1800" IsActive="true" />
      <host HostId="3" Name="@" Type="MX" Address="mail.example.com." MXPref="20" TTL="3600" IsActive="true" />
    </DomainDNSGetHostsResult>
  </CommandResponse>
</ApiResponse>"#;
        let parsed = parse_response(xml).unwrap();
        assert_eq!(parsed.status.as_deref(), Some("OK"));
        assert!(parsed.errors.is_empty());
        let meta = parsed.get_hosts.unwrap();
        assert_eq!(meta.using_our_dns.as_deref(), Some("true"));
        assert_eq!(meta.email_type.as_deref(), Some("MX"));
        assert_eq!(parsed.hosts.len(), 3);

        let host = convert_host(parsed.hosts[0].clone(), 0, "example.com").unwrap();
        assert_eq!(host.hostname, "@");
        assert_eq!(host.mx_pref, None);
        let mx = convert_host(parsed.hosts[2].clone(), 2, "example.com").unwrap();
        assert_eq!(mx.mx_pref, Some(20));
    }

    #[test]
    fn refuses_truncated_responses() {
        let xml = r#"<ApiResponse Status="OK">
  <Errors />
  <CommandResponse Type="namecheap.domains.dns.getHosts">
    <DomainDNSGetHostsResult Domain="example.com" IsUsingOurDNS="true" EmailType="MX">
      <host Name="api" Type="A" Address="198.51.100.9" TTL="1800" IsActive="true" />"#;
        let error = parse_response(xml).unwrap_err();
        assert!(error.message.contains("ended before"), "{}", error.message);
    }

    #[test]
    fn parses_domain_list_and_paging() {
        let xml = r#"<ApiResponse Status="OK">
  <Errors />
  <CommandResponse Type="namecheap.domains.getList">
    <DomainGetListResult>
      <Domain ID="1" Name="example.com" IsExpired="false" />
      <Domain ID="2" Name="example.co.uk" IsExpired="false" />
    </DomainGetListResult>
    <Paging><TotalItems>2</TotalItems><CurrentPage>1</CurrentPage><PageSize>100</PageSize></Paging>
  </CommandResponse>
</ApiResponse>"#;
        let parsed = parse_response(xml).unwrap();
        assert_eq!(parsed.domains, vec!["example.com", "example.co.uk"]);
        assert_eq!(parsed.total, Some(2));
    }

    #[test]
    fn parses_error_number_and_text() {
        let xml = r#"<ApiResponse Status="ERROR">
  <Errors><Error Number="1011150">Invalid request IP: 203.0.113.9</Error></Errors>
  <CommandResponse />
</ApiResponse>"#;
        let parsed = parse_response(xml).unwrap();
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.errors[0].number.as_deref(), Some("1011150"));
        assert_eq!(parsed.errors[0].message, "Invalid request IP: 203.0.113.9");
        assert_eq!(parsed.errors[0].to_rpc().code, -32001);
    }

    #[test]
    fn maps_non_auth_errors_to_provider_errors_with_number() {
        let error = ApiError {
            number: Some("2019166".into()),
            message: "Domain not found".into(),
        };
        let rpc = error.to_rpc();
        assert_eq!(rpc.code, -32000);
        assert!(rpc.message.contains("2019166"));
        assert!(rpc.message.contains("Domain not found"));
    }

    #[test]
    fn parses_set_hosts_success() {
        let xml = r#"<ApiResponse Status="OK">
  <Errors />
  <CommandResponse Type="namecheap.domains.dns.setHosts">
    <DomainDNSSetHostsResult Domain="example.com" IsSuccess="true"><Warnings /></DomainDNSSetHostsResult>
  </CommandResponse>
</ApiResponse>"#;
        let parsed = parse_response(xml).unwrap();
        assert_eq!(
            parsed.set_hosts.unwrap().is_success.as_deref(),
            Some("true")
        );
    }

    #[test]
    fn refuses_hosts_outside_the_writable_type_set() {
        let raw = RawHost {
            name: Some("_sip._tcp".into()),
            record_type: Some("SRV".into()),
            address: Some("10 20 5060 sip.example.com".into()),
            mx_pref: None,
            ttl: Some("1800".into()),
            is_active: None,
        };
        assert!(convert_host(raw, 0, "example.com").is_err());
    }

    #[test]
    fn refuses_inactive_hosts_and_missing_ttl() {
        let inactive = RawHost {
            name: Some("api".into()),
            record_type: Some("A".into()),
            address: Some("198.51.100.2".into()),
            mx_pref: None,
            ttl: Some("1800".into()),
            is_active: Some("false".into()),
        };
        assert!(convert_host(inactive, 0, "example.com").is_err());

        let missing_ttl = RawHost {
            name: Some("api".into()),
            record_type: Some("A".into()),
            address: Some("198.51.100.2".into()),
            mx_pref: None,
            ttl: None,
            is_active: Some("true".into()),
        };
        assert!(convert_host(missing_ttl, 0, "example.com").is_err());
    }

    #[test]
    fn encodes_form_params() {
        let body = encode_form(&[
            (
                "Command".to_string(),
                "namecheap.domains.dns.setHosts".into(),
            ),
            (
                "Address1".to_string(),
                "v=spf1 include:_spf.example.com ~all".into(),
            ),
        ]);
        assert!(body.contains("Command=namecheap.domains.dns.setHosts"));
        assert!(body.contains("Address1=v%3Dspf1%20include%3A_spf.example.com%20~all"));
    }
}
