//! ACME DNS-01 certificates via the railgate DNS plugin protocol.
//!
//! `RAILGATE_ACME=dns:cloudflare` orders `<base>` + `*.<base>` from Let's
//! Encrypt, writes the PEM pair into `RAILGATE_DATA_DIR/acme`, and renews when
//! less than 30 days remain. Challenge records are upserted and removed through
//! `railgate-<plugin>` (same plugin protocol as `railgate domain add`).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use railgate_plugin::host::{NoopUi, PluginProcess};
use railgate_plugin::types::{
    DnsRecord, DnsRecordRef, DnsRecordsDeleteParams, DnsRecordsUpsertParams,
};
use tokio_util::sync::CancellationToken;
use x509_parser::prelude::*;

use crate::config::RelayConfig;
use crate::tls::TlsState;

const LETSENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
#[allow(dead_code)]
pub(crate) const LETSENCRYPT_STAGING: &str =
    "https://acme-staging-v02.api.letsencrypt.org/directory";
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Issue a certificate before startup if ACME is configured and the cached
/// certificate is missing or near expiry. Returns the PEM paths.
pub(crate) async fn ensure_certificate(
    cfg: &RelayConfig,
) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
    let Some(spec) = &cfg.acme else {
        return Ok(None);
    };
    if cfg.tls_cert.is_some() || cfg.tls_key.is_some() {
        anyhow::bail!("RAILGATE_TLS_CERT/KEY and RAILGATE_ACME are mutually exclusive");
    }
    let provider = spec
        .strip_prefix("dns:")
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("RAILGATE_ACME must be dns:<plugin>, e.g. dns:cloudflare")
        })?;
    let cache = cache_dir(cfg);
    let cert = cache.join("cert.pem");
    let key = cache.join("key.pem");
    if !renewal_due(&cert, SystemTime::now()) && key.exists() {
        return Ok(Some((cert, key)));
    }
    issue(cfg, provider, &cache).await?;
    Ok(Some((cert, key)))
}

/// Check every 12 h and hot-swap the TLS config when renewal succeeds.
pub(crate) fn spawn_renewal(cfg: RelayConfig, tls: Arc<TlsState>, shutdown: CancellationToken) {
    let Some(spec) = cfg.acme.clone() else {
        return;
    };
    let Some(provider) = spec.strip_prefix("dns:").map(str::to_string) else {
        return;
    };
    let interval = cfg.acme_renewal_interval.max(Duration::from_millis(10));
    let now_override = cfg.acme_renewal_now;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = ticker.tick() => {
                    let cache = cache_dir(&cfg);
                    let now = now_override.unwrap_or_else(SystemTime::now);
                    if !renewal_due(&cache.join("cert.pem"), now) {
                        continue;
                    }
                    match issue(&cfg, &provider, &cache).await {
                        Ok(()) => match tls.reload() {
                            Ok(()) => tracing::info!("ACME certificate renewed"),
                            Err(err) => tracing::warn!(error = %err, "renewed certificate failed to load"),
                        },
                        Err(err) => tracing::warn!(error = %err, "ACME renewal failed"),
                    }
                }
            }
        }
    });
}

fn cache_dir(cfg: &RelayConfig) -> PathBuf {
    cfg.data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(".railgate"))
        .join("acme")
}

async fn issue(cfg: &RelayConfig, provider: &str, cache: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(cache)?;
    let base = cfg
        .base_domain
        .split(':')
        .next()
        .unwrap_or(&cfg.base_domain)
        .trim_matches('.')
        .to_string();
    if base.is_empty() {
        anyhow::bail!("BASE_DOMAIN is empty");
    }

    let (plugin, info) = PluginProcess::connect(provider, Arc::new(NoopUi))
        .await
        .map_err(|err| anyhow::anyhow!("could not start DNS plugin {provider}: {err}"))?;
    tracing::info!(plugin = %info.name, base = %base, "ordering ACME certificate");
    let result = issue_with_plugin(cfg, &plugin, &base, cache).await;
    let _ = plugin.shutdown().await;
    result
}

async fn issue_with_plugin(
    cfg: &RelayConfig,
    plugin: &PluginProcess,
    base: &str,
    cache: &Path,
) -> anyhow::Result<()> {
    let zone = choose_zone(plugin, base).await;
    let mut record_names = BTreeSet::new();
    let record_name = format!("_acme-challenge.{base}");

    // The cleanup below runs for both success and every error path after an
    // upsert (including validation/finalize failures).
    let result: anyhow::Result<()> = async {
        let account = load_account(cfg, cache).await?;
        let identifiers = vec![
            Identifier::Dns(base.to_string()),
            Identifier::Dns(format!("*.{base}")),
        ];
        let mut order = account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .map_err(|err| anyhow::anyhow!("ACME new-order failed: {err}"))?;
        if !matches!(order.state().status, OrderStatus::Pending) {
            anyhow::bail!("unexpected ACME order state: {:?}", order.state().status);
        }

        // Process one pending authorization at a time. DNS plugins upsert TXT
        // by (type, name), while apex + wildcard share one challenge name, so
        // we wait for each authorization to become valid before replacing the
        // value.
        loop {
            let mut next: Option<(String, String)> = None; // identifier, value
            {
                let mut authorizations = order.authorizations();
                while let Some(result) = authorizations.next().await {
                    let mut authz = result
                        .map_err(|err| anyhow::anyhow!("ACME authorization failed: {err}"))?;
                    if authz.status != AuthorizationStatus::Pending {
                        continue;
                    }
                    let identifier = authz.identifier().to_string();
                    let value = {
                        let mut challenge = authz
                            .challenge(ChallengeType::Dns01)
                            .ok_or_else(|| anyhow::anyhow!("ACME offered no dns-01 challenge"))?;
                        let value = challenge.key_authorization().dns_value();
                        record_names.insert(record_name.clone());
                        upsert_txt(plugin, &zone, &record_name, &value).await?;
                        if !cfg.acme_propagation_timeout.is_zero() {
                            wait_for_txt(&record_name, &value, cfg.acme_propagation_timeout)
                                .await?;
                        }
                        challenge
                            .set_ready()
                            .await
                            .map_err(|err| anyhow::anyhow!("ACME set-ready failed: {err}"))?;
                        value
                    };
                    next = Some((identifier, value));
                    break;
                }
            }
            let Some((identifier, value)) = next else {
                break;
            };

            let deadline = tokio::time::Instant::now()
                + cfg.acme_propagation_timeout.max(Duration::from_secs(120));
            loop {
                order
                    .refresh()
                    .await
                    .map_err(|err| anyhow::anyhow!("ACME order refresh failed: {err}"))?;
                let mut status = None;
                {
                    let mut authorizations = order.authorizations();
                    while let Some(result) = authorizations.next().await {
                        let authz = result.map_err(|err| {
                            anyhow::anyhow!("ACME authorization refresh failed: {err}")
                        })?;
                        if authz.identifier().to_string() == identifier {
                            status = Some(authz.status);
                            break;
                        }
                    }
                }
                match status {
                    Some(AuthorizationStatus::Valid) => break,
                    Some(AuthorizationStatus::Pending) => {}
                    Some(other) => anyhow::bail!(
                        "ACME authorization for {identifier} became {other:?} (value {value})"
                    ),
                    None => anyhow::bail!("ACME authorization {identifier} disappeared"),
                }
                if tokio::time::Instant::now() > deadline {
                    anyhow::bail!("timed out validating ACME challenge {record_name}");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        let status = order
            .poll_ready(&RetryPolicy::default())
            .await
            .map_err(|err| anyhow::anyhow!("ACME order not ready: {err}"))?;
        if status != OrderStatus::Ready {
            anyhow::bail!("unexpected ACME order state after challenges: {status:?}");
        }
        let private_key_pem = order
            .finalize()
            .await
            .map_err(|err| anyhow::anyhow!("ACME finalize failed: {err}"))?;
        let certificate_pem = order
            .poll_certificate(&RetryPolicy::default())
            .await
            .map_err(|err| anyhow::anyhow!("ACME certificate poll failed: {err}"))?;

        write_private(cache.join("cert.pem"), certificate_pem.as_bytes())?;
        write_private(cache.join("key.pem"), private_key_pem.as_bytes())?;
        Ok(())
    }
    .await;

    if !record_names.is_empty() {
        let refs: Vec<DnsRecordRef> = record_names
            .iter()
            .map(|name| DnsRecordRef::new("TXT", name.clone()))
            .collect();
        if let Err(err) = plugin
            .dns_records_delete(DnsRecordsDeleteParams {
                zone: zone.clone(),
                records: refs,
            })
            .await
        {
            tracing::warn!(error = %err, "could not delete ACME challenge TXT records");
        }
    }
    result
}

async fn upsert_txt(
    plugin: &PluginProcess,
    zone: &str,
    name: &str,
    value: &str,
) -> anyhow::Result<()> {
    plugin
        .dns_records_upsert(DnsRecordsUpsertParams {
            zone: zone.to_string(),
            records: vec![DnsRecord::new("TXT", name, value)],
        })
        .await
        .map_err(|err| anyhow::anyhow!("DNS plugin upsert failed: {err}"))?;
    Ok(())
}

async fn choose_zone(plugin: &PluginProcess, base: &str) -> String {
    match plugin.dns_zones().await {
        Ok(result) => result
            .zones
            .iter()
            .filter(|zone| base == zone.name || base.ends_with(&format!(".{}", zone.name)))
            .max_by_key(|zone| zone.name.len())
            .map(|zone| zone.name.clone())
            .unwrap_or_else(|| base.to_string()),
        Err(err) => {
            tracing::warn!(error = %err, "DNS plugin zone lookup failed; using base domain");
            base.to_string()
        }
    }
}

#[allow(deprecated)]
async fn load_account(cfg: &RelayConfig, cache: &Path) -> anyhow::Result<Account> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = match &cfg.acme_ca_file {
        Some(ca) => Account::builder_with_root(ca)
            .map_err(|err| anyhow::anyhow!("could not configure ACME CA: {err}"))?,
        None => Account::builder()
            .map_err(|err| anyhow::anyhow!("could not create ACME client: {err}"))?,
    };
    let credentials_path = cache.join("account.json");
    if credentials_path.exists() {
        let raw = std::fs::read_to_string(&credentials_path)?;
        let credentials: AccountCredentials = serde_json::from_str(&raw)
            .map_err(|err| anyhow::anyhow!("invalid cached ACME credentials: {err}"))?;
        return builder
            .from_credentials(credentials)
            .await
            .map_err(|err| anyhow::anyhow!("could not restore ACME account: {err}"));
    }

    let directory = cfg
        .acme_directory
        .clone()
        .unwrap_or_else(|| LETSENCRYPT.to_string());
    let contact: Vec<String> = cfg
        .acme_email
        .iter()
        .map(|email| format!("mailto:{email}"))
        .collect();
    let contact_refs: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (account, credentials) = builder
        .create(
            &NewAccount {
                contact: &contact_refs,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory,
            None,
        )
        .await
        .map_err(|err| anyhow::anyhow!("ACME account creation failed: {err}"))?;
    write_private(
        credentials_path,
        serde_json::to_vec_pretty(&credentials)?.as_slice(),
    )?;
    Ok(account)
}

async fn wait_for_txt(name: &str, value: &str, timeout: Duration) -> anyhow::Result<()> {
    use hickory_resolver::config::{NameServerConfig, ResolverConfig};
    use hickory_resolver::net::runtime::TokioRuntimeProvider;
    use hickory_resolver::proto::rr::RData;
    use hickory_resolver::TokioResolver;

    let servers = vec![
        NameServerConfig::udp_and_tcp(IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1))),
        NameServerConfig::udp_and_tcp(IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8))),
    ];
    let resolver = TokioResolver::builder_with_config(
        ResolverConfig::from_name_servers(servers),
        TokioRuntimeProvider::default(),
    )
    .build()
    .map_err(|err| anyhow::anyhow!("could not create DNS resolver: {err}"))?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut found = false;
        if let Ok(lookup) = resolver.txt_lookup(format!("{name}.")).await {
            for record in lookup.answers() {
                if let RData::TXT(txt) = &record.data {
                    let joined: String = txt
                        .txt_data
                        .iter()
                        .map(|part| String::from_utf8_lossy(part).into_owned())
                        .collect();
                    if joined == value {
                        found = true;
                        break;
                    }
                }
            }
        }
        if found {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("timed out waiting for TXT {name}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn write_private(path: PathBuf, bytes: &[u8]) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn renewal_due(cert_path: &Path, now: SystemTime) -> bool {
    let Ok(bytes) = std::fs::read(cert_path) else {
        return true;
    };
    let mut reader = std::io::BufReader::new(bytes.as_slice());
    let Some(Ok(der)) = rustls_pemfile::certs(&mut reader).next() else {
        return true;
    };
    let Ok((_, cert)) = parse_x509_certificate(der.as_ref()) else {
        return true;
    };
    let not_after = cert.validity().not_after.timestamp();
    let now = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    not_after - now <= RENEW_BEFORE.as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renewal_is_due_for_missing_or_expiring_certs() {
        let dir = std::env::var("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("acme-renew-{}.pem", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(renewal_due(&path, SystemTime::now()));

        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.not_after = rcgen::date_time_ymd(2031, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(&path, cert.pem()).unwrap();
        assert!(!renewal_due(
            &path,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600)
        ));
        // 2030-12-20: less than 30 days before the 2031-01-01 notAfter.
        assert!(renewal_due(
            &path,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_923_955_200)
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn staging_url_is_documented_constant() {
        assert!(LETSENCRYPT_STAGING.ends_with("/directory"));
    }
}
