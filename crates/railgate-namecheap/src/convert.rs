//! Conversions between fully-qualified DNS names (the railgate protocol) and
//! Namecheap's per-zone `HostName` values.
//!
//! Namecheap addresses a host by the registered domain (`SLD` + `TLD`) plus a
//! relative `HostName`: `@` for the apex, `*.tunnels` for a wildcard. Splitting
//! a zone into SLD/TLD naively at the last dot is wrong for multi-part public
//! suffixes (`example.co.uk`), so we strip a known suffix and fall back to the
//! last label only when nothing matches.

/// Public suffixes with more than one label that Namecheap registers as a
/// single TLD. Sorted longest-first at use time.
const MULTI_LABEL_SUFFIXES: &[&str] = &[
    "ac.jp", "ac.nz", "ac.uk", "ac.za", "asn.au", "co.ao", "co.id", "co.il", "co.in", "co.jp",
    "co.ke", "co.kr", "co.mz", "co.nz", "co.th", "co.tz", "co.ug", "co.uk", "co.za", "co.zw",
    "com.ar", "com.au", "com.bo", "com.br", "com.cn", "com.co", "com.cr", "com.do", "com.dz",
    "com.ec", "com.eg", "com.et", "com.gh", "com.gt", "com.hk", "com.hn", "com.ly", "com.ma",
    "com.mx", "com.my", "com.ng", "com.ni", "com.pa", "com.pe", "com.ph", "com.pk", "com.pl",
    "com.py", "com.sa", "com.sg", "com.sn", "com.sv", "com.tr", "com.tw", "com.ua", "com.uy",
    "com.ve", "com.vn", "edu.au", "edu.hk", "edu.sg", "go.jp", "go.kr", "go.th", "gob.mx",
    "gov.au", "gov.br", "gov.cn", "gov.hk", "gov.il", "gov.sg", "gov.tr", "gov.uk", "govt.nz",
    "id.au", "idv.tw", "ltd.uk", "me.uk", "ne.jp", "ne.kr", "net.au", "net.br", "net.cn", "net.co",
    "net.hk", "net.my", "net.nz", "net.ph", "net.pl", "net.sg", "net.ua", "net.za", "or.id",
    "or.jp", "or.kr", "or.th", "org.au", "org.br", "org.cn", "org.co", "org.hk", "org.il",
    "org.mx", "org.my", "org.nz", "org.ph", "org.pl", "org.sg", "org.tr", "org.ua", "org.uk",
    "org.za", "plc.uk", "sch.uk", "web.id",
];

fn normalized(value: &str) -> String {
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// The zone as we echo it back to the host: trimmed, without a trailing dot.
pub fn clean_zone(zone: &str) -> String {
    zone.trim().trim_end_matches('.').to_string()
}

/// Split a registered domain into Namecheap's `SLD` and `TLD` parameters.
///
/// `example.co.uk` becomes `("example", "co.uk")`, not `("example.co", "uk")`.
pub fn split_domain(zone: &str) -> Option<(String, String)> {
    let zone = normalized(zone);
    if zone.is_empty() || zone.starts_with('.') || zone.ends_with('.') {
        return None;
    }

    let mut suffixes: Vec<&str> = MULTI_LABEL_SUFFIXES.to_vec();
    suffixes.sort_by_key(|suffix| std::cmp::Reverse(suffix.len()));
    for suffix in suffixes {
        if let Some(sld) = zone.strip_suffix(&format!(".{suffix}")) {
            if !sld.is_empty() && !sld.ends_with('.') {
                return Some((sld.to_string(), suffix.to_string()));
            }
        }
    }

    let (sld, tld) = zone.rsplit_once('.')?;
    if sld.is_empty() || tld.is_empty() {
        return None;
    }
    Some((sld.to_string(), tld.to_string()))
}

/// Convert a fully-qualified name to a Namecheap `HostName`.
///
/// Returns an error (as a user-facing string) when the name is not inside the
/// zone; callers turn that into `-32602`.
pub fn fqdn_to_hostname(fqdn: &str, zone: &str) -> Result<String, String> {
    let fqdn_norm = normalized(fqdn);
    let zone_norm = normalized(zone);
    if fqdn_norm.is_empty() {
        return Err("record name must not be empty".to_string());
    }
    if zone_norm.is_empty() {
        return Err("zone must not be empty".to_string());
    }
    if fqdn_norm == zone_norm {
        return Ok("@".to_string());
    }

    let suffix = format!(".{zone_norm}");
    let Some(prefix) = fqdn_norm.strip_suffix(&suffix) else {
        return Err(format!(
            "record name {fqdn:?} is not inside zone {zone:?} (names must be fully qualified)"
        ));
    };
    if prefix.is_empty() {
        return Ok("@".to_string());
    }
    if prefix.starts_with('.')
        || prefix.ends_with('.')
        || prefix.split('.').any(|label| label.is_empty())
        || prefix.chars().any(char::is_whitespace)
    {
        return Err(format!("record name {fqdn:?} is not a valid DNS name"));
    }
    Ok(prefix.to_string())
}

/// Convert a Namecheap `HostName` back to a fully-qualified name.
pub fn hostname_to_fqdn(hostname: &str, zone: &str) -> String {
    let zone = clean_zone(zone);
    let hostname = hostname.trim();
    if hostname.is_empty() || hostname == "@" || hostname == "." {
        zone
    } else {
        format!("{hostname}.{zone}")
    }
}

/// Normalize a record type for comparisons and API calls.
pub fn normalize_type(record_type: &str) -> String {
    record_type.trim().to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_simple_and_multi_part_domains() {
        assert_eq!(
            split_domain("example.com"),
            Some(("example".into(), "com".into()))
        );
        assert_eq!(
            split_domain("Example.COM."),
            Some(("example".into(), "com".into()))
        );
        assert_eq!(
            split_domain("example.co.uk"),
            Some(("example".into(), "co.uk".into()))
        );
        assert_eq!(
            split_domain("my.example.com.au"),
            Some(("my.example".into(), "com.au".into()))
        );
        assert_eq!(
            split_domain("tunnels.example.org.uk"),
            Some(("tunnels.example".into(), "org.uk".into()))
        );
        assert_eq!(split_domain("localhost"), None);
        assert_eq!(split_domain(".com"), None);
    }

    #[test]
    fn converts_apex_wildcard_and_subdomains() {
        assert_eq!(fqdn_to_hostname("example.com", "example.com").unwrap(), "@");
        assert_eq!(
            fqdn_to_hostname("example.com.", "Example.com").unwrap(),
            "@"
        );
        assert_eq!(
            fqdn_to_hostname("*.tunnels.example.com", "example.com").unwrap(),
            "*.tunnels"
        );
        assert_eq!(
            fqdn_to_hostname("api.example.co.uk", "example.co.uk").unwrap(),
            "api"
        );
        assert_eq!(
            hostname_to_fqdn("@", "example.com"),
            "example.com".to_string()
        );
        assert_eq!(
            hostname_to_fqdn("*.tunnels", "example.com"),
            "*.tunnels.example.com".to_string()
        );
        assert_eq!(
            hostname_to_fqdn("api", "example.co.uk"),
            "api.example.co.uk".to_string()
        );
    }

    #[test]
    fn rejects_names_outside_the_zone() {
        assert!(fqdn_to_hostname("example.net", "example.com").is_err());
        assert!(fqdn_to_hostname("badexample.com", "example.com").is_err());
        assert!(fqdn_to_hostname("a..b.example.com", "example.com").is_err());
        assert!(fqdn_to_hostname("a b.example.com", "example.com").is_err());
    }

    #[test]
    fn avoids_naive_suffix_splitting() {
        // The old naive split would have produced SLD "example.co", TLD "uk".
        let (sld, tld) = split_domain("example.co.uk").unwrap();
        assert_eq!((sld.as_str(), tld.as_str()), ("example", "co.uk"));
    }
}
