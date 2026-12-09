use anyhow::{bail, Result};
use rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
use serde_json::Value;
use std::{net::IpAddr, sync::Arc};
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub(super) type BoxStream = Box<dyn Stream>;

pub(super) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && a != 0
                && a < 240
                && !(a == 100 && b & 0xc0 == 64)
                && !(a == 192 && b == 0 && matches!(c, 0 | 2))
                && !(a == 198 && (matches!(b, 18 | 19) || b == 51 && c == 100))
                && !(a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return public_ip(ip.into());
            }
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001
                    && (s[1] == 0
                        || s[1] == 0xdb8
                        || s[1] == 2 && s[2] == 0
                        || s[1] & 0xfff0 == 0x10
                        || s[1] & 0xfff0 == 0x20))
        }
    }
}

pub(super) async fn public_addresses(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>> {
    let addresses: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| anyhow::anyhow!("destination unavailable"))?
        .collect();
    anyhow::ensure!(!addresses.is_empty(), "destination unavailable");
    anyhow::ensure!(
        addresses.iter().all(|a| public_ip(a.ip())),
        "destination blocked"
    );
    Ok(addresses)
}

pub(super) struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses = public_addresses(name.as_str(), 0).await.map_err(|error| {
                Box::<dyn std::error::Error + Send + Sync>::from(std::io::Error::other(
                    error.to_string(),
                ))
            })?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub(super) fn text<'a>(options: &'a Value, key: &str) -> &'a str {
    options.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn enabled(options: &Value, key: &str) -> bool {
    options.get(key).and_then(Value::as_bool) == Some(true)
}

pub(super) fn roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

pub(super) fn tls_config(roots: RootCertStore, h2: bool) -> Arc<ClientConfig> {
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    if h2 {
        config.alpn_protocols = vec![b"h2".to_vec()];
    }
    Arc::new(config)
}

pub(super) async fn secure(
    stream: BoxStream,
    name: &str,
    config: Arc<ClientConfig>,
) -> Result<BoxStream> {
    let require_h2 = config.alpn_protocols == [b"h2"];
    let stream = tokio_rustls::TlsConnector::from(config)
        .connect(ServerName::try_from(name.to_owned())?, stream)
        .await?;
    if require_h2 && stream.get_ref().1.alpn_protocol() != Some(b"h2") {
        bail!("HTTP/2 required");
    }
    Ok(Box::new(stream))
}

pub(super) fn host_valid(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let last = host.rsplit('.').next().unwrap_or("");
    if last.bytes().all(|b| b.is_ascii_digit())
        || last
            .to_ascii_lowercase()
            .strip_prefix("0x")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && url::Host::parse(label).is_ok()
    })
}

pub(super) fn host_port(target: &str, default: Option<u16>) -> Result<(String, u16)> {
    let (host, port) = host_and_port(target)?;
    let port = port.or(default).ok_or_else(|| anyhow::anyhow!("missing port"))?;
    anyhow::ensure!(port != 0, "invalid port");
    Ok((host, port))
}

pub(super) fn tcp_target(target: &str) -> &str {
    target.strip_prefix("tcp://").unwrap_or(target)
}

pub(super) fn host_and_port(target: &str) -> Result<(String, Option<u16>)> {
    let target = target.trim();
    if target.is_empty()
        || target.len() > 1024
        || target
            .bytes()
            .any(|b| !(33..=126).contains(&b) || b"/\\@?#%".contains(&b))
    {
        bail!("invalid target");
    }
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, suffix) = rest
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("invalid target"))?;
        if !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V6(_))) {
            bail!("invalid target");
        }
        (
            host,
            if suffix.is_empty() {
                None
            } else {
                Some(
                    suffix
                        .strip_prefix(':')
                        .ok_or_else(|| anyhow::anyhow!("invalid target"))?,
                )
            },
        )
    } else if target.matches(':').count() == 1 {
        let (host, port) = target.split_once(':').unwrap();
        (host, Some(port))
    } else {
        (target, None)
    };
    if !host_valid(host) {
        bail!("invalid target");
    }
    let port = match port {
        Some(port) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            let port = port.parse::<u16>()?;
            anyhow::ensure!(port != 0, "invalid port");
            Some(port)
        }
        Some(_) => bail!("invalid port"),
        None => None,
    };
    Ok((host.trim_end_matches('.').to_ascii_lowercase(), port))
}

pub(super) fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub(super) const METADATA_FIELDS: &[&str] = &[
    "check_source",
    "notificationEnabled",
    "notificationChannelIds",
    "alert_fail_threshold",
    "alert_recovery_threshold",
    "alert_repeat_interval_sec",
    "alert_parent_monitor_id",
];

// 调度来源是队列元数据；不改变探测协议。 / Routing metadata does not change the probe protocol.
pub(super) fn source_valid(options: &Value) -> bool {
    if options.get("check_sources").is_some() || options.get("check_consensus").is_some() {
        return false;
    }
    match options.get("check_source") {
        None => true,
        Some(source) => source.as_object().is_some_and(|source| {
            source
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| match kind {
                    "server" | "worker" => source.len() == 1,
                    "agent" => {
                        source.len() == 2
                            && source
                                .get("agent_id")
                                .and_then(Value::as_str)
                                .is_some_and(|id| !id.is_empty())
                    }
                    _ => false,
                })
        }),
    }
}

pub(super) fn latency_valid(options: &Value) -> bool {
    options
        .get("maxLatencyMs")
        .is_none_or(|v| v.as_f64().is_some_and(|v| v > 0.0 && v <= 120000.0))
}

pub(super) fn metadata_valid(options: &Value) -> Result<()> {
    for (key, min, max) in [
        ("alert_fail_threshold", 1, 10),
        ("alert_recovery_threshold", 1, 10),
        ("alert_repeat_interval_sec", 0, 604800),
    ] {
        anyhow::ensure!(
            options
                .get(key)
                .is_none_or(|v| v.as_u64().is_some_and(|n| (min..=max).contains(&n))),
            "{key}_invalid"
        );
    }
    anyhow::ensure!(
        options
            .get("alert_parent_monitor_id")
            .is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
        "alert_parent_monitor_id_invalid"
    );
    anyhow::ensure!(
        options
            .get("notificationEnabled")
            .is_none_or(Value::is_boolean),
        "options_json_invalid"
    );
    if let Some(ids) = options.get("notificationChannelIds") {
        let ids = ids
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("options_json_invalid"))?;
        let mut seen = std::collections::BTreeSet::new();
        anyhow::ensure!(
            ids.len() <= 32
                && ids
                    .iter()
                    .all(|id| id.as_str().is_some_and(|s| !s.is_empty()
                        && s.len() <= 64
                        && s.trim() == s
                        && seen.insert(s))),
            "options_json_invalid"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_destinations_match_backend_reserved_ranges() {
        for ip in [
            "0.1.2.3",
            "127.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.1.1",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2002::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn resolver_blocks_local_results() {
        assert_eq!(
            public_addresses("localhost", 80)
                .await
                .unwrap_err()
                .to_string(),
            "destination blocked"
        );
        let resolver = PublicResolver;
        let error = reqwest::dns::Resolve::resolve(&resolver, "localhost".parse().unwrap())
            .await
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "destination blocked");
    }
}
