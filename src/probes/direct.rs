use super::*;
use crate::direct::{
    self, DirectLatencySample, DirectLatencyTarget, DirectMonitorProbeSample,
    DirectMonitorProbeTarget, LatencyProtocol,
};
use crate::probe_addons::{AddonResult, DomainRequest, SslRequest};
use serde_json::json;

pub(crate) async fn execute_latency(
    client: &reqwest::Client,
    target: DirectLatencyTarget,
) -> DirectLatencySample {
    let probe = Probe {
        target: target.target,
        kind: match target.protocol {
            LatencyProtocol::Tcp => "tcp",
            LatencyProtocol::Icmp => "icmp",
        }
        .into(),
        method: String::new(),
        options: json!({}),
        expected_status: String::new(),
        keyword: None,
        timeout_ms: target.timeout_ms,
        warn_days: 0,
    };
    let start = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_millis(target.timeout_ms),
        run_target(client, &probe),
    )
    .await;
    let result = match outcome {
        Ok(outcome) if outcome.status == 1 => Ok(start.elapsed().as_secs_f64() * 1000.0),
        Ok(outcome) => Err(anyhow::anyhow!(outcome.message)),
        Err(_) => Err(anyhow::anyhow!("probe timed out")),
    };
    DirectLatencySample::measured(target.id, target.target_version, direct::now(), result)
}

fn addon_host(target: &DirectMonitorProbeTarget) -> Result<(String, Option<u16>)> {
    if matches!(target.kind.as_str(), "http" | "websocket" | "http_chain") {
        let address = if target.kind == "http_chain" {
            target
                .options
                .get("steps")
                .and_then(Value::as_array)
                .and_then(|steps| steps.first())
                .and_then(|step| step.get("url"))
                .and_then(Value::as_str)
                .context("chain has no first URL")?
        } else {
            &target.target
        };
        let url = Url::parse(address)?;
        let host = url
            .host_str()
            .context("target has no hostname")?
            .trim_matches(['[', ']'])
            .to_owned();
        return Ok((
            host,
            url.port_or_known_default(),
        ));
    }
    let address = match target.kind.as_str() {
        "tcp" => transport::tcp_target(&target.target),
        "udp" => target.target.strip_prefix("udp://").unwrap_or(&target.target),
        _ => &target.target,
    };
    let (host, port) = transport::host_and_port(address)?;
    let default = middleware::KINDS.contains(&target.kind.as_str())
        .then(|| middleware::port(&target.kind, &Value::Object(target.options.clone())));
    Ok((host, port.or(default)))
}

async fn addons(
    client: &reqwest::Client,
    target: &DirectMonitorProbeTarget,
    deadline: TokioInstant,
) -> AddonResults {
    if target.check_ssl == 0 && target.check_domain == 0 && target.check_dns == 0 {
        return AddonResults::default();
    }
    let (host, port) = match addon_host(target) {
        Ok(address) => address,
        Err(error) => {
            return AddonResults {
                ssl: (target.check_ssl != 0).then(|| AddonResult::failed("SSL", &error)),
                domain: (target.check_domain != 0).then(|| AddonResult::failed("Domain", &error)),
                dns: (target.check_dns != 0).then(|| AddonResult::failed("DNS", &error)),
            }
        }
    };
    let requests = AddonRequest {
        ssl: port.filter(|_| target.check_ssl != 0).map(|port| SslRequest {
            host: host.clone(),
            port,
            warn_days: target.warn_days,
        }),
        domain: (target.check_domain != 0).then(|| DomainRequest {
            domain: host.clone(),
            warn_days: target.warn_days,
        }),
        dns: None,
    };
    let dns = async {
        if target.check_dns == 0 {
            return None;
        }
        let options = target.options.get("dns").cloned().unwrap_or(Value::Null);
        Some(
            match tokio::time::timeout_at(deadline, dns::check(client, &host, &options)).await {
                Ok(outcome) => AddonResult {
                    status: if outcome.status == 1 { 1 } else { 2 },
                    days_left: None,
                    message: outcome.message,
                    observed_at: direct::now(),
                    tls_valid: None,
                    records: outcome.records,
                    rcode: None,
                },
                Err(_) => AddonResult::failed("DNS", "timed out"),
            },
        )
    };
    let (mut results, dns) =
        tokio::join!(crate::probe_addons::run(client, &requests, deadline), dns);
    if target.check_ssl != 0 && port.is_none() {
        results.ssl = Some(AddonResult::failed("SSL", "target has no port"));
    }
    results.dns = dns;
    results
}

fn addon_value(result: AddonResult, kind: &str) -> Value {
    let mut value = json!({"status": result.status, "message": direct::utf8_text(&result.message, 512), "observed_at": result.observed_at});
    if kind == "dns" {
        if let Some(records) = result.records {
            value["records"] = json!(records
                .iter()
                .take(64)
                .map(|v| direct::utf8_text(v, 2048))
                .collect::<Vec<_>>());
        }
        if let Some(rcode) = result.rcode {
            value["rcode"] = json!(direct::utf8_text(&rcode, 32));
        }
    } else {
        value["days_left"] = json!(result.days_left);
        if kind == "ssl" {
            value["tls_valid"] = json!(result.tls_valid.expect("SSL executor supplies tls_valid"));
        }
    }
    value
}

fn sample(
    target: &DirectMonitorProbeTarget,
    slot: u64,
    outcome: Outcome,
    addons: AddonResults,
) -> Result<DirectMonitorProbeSample> {
    let steps = if target.kind == "http_chain" {
        outcome
            .steps
            .map(|steps| {
                steps
                    .into_iter()
                    .map(|step| {
                        let mut value = serde_json::to_value(step)?;
                        value["message"] =
                            json!(direct::utf8_text(value["message"].as_str().unwrap(), 512));
                        value["name"] =
                            json!(direct::utf8_text(value["name"].as_str().unwrap(), 1024));
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?
    } else {
        None
    };
    let mut enabled = serde_json::Map::new();
    for (kind, flag, result) in [
        ("ssl", target.check_ssl, addons.ssl),
        ("domain", target.check_domain, addons.domain),
        ("dns", target.check_dns, addons.dns),
    ] {
        if flag != 0 {
            if let Some(result) = result {
                enabled.insert(kind.into(), addon_value(result, kind));
            }
        }
    }
    Ok(DirectMonitorProbeSample {
        monitor_id: target.monitor_id.clone(),
        source_version: target.source_version.clone(),
        scheduled_at: slot,
        observed_at: direct::now(),
        status: outcome.status,
        latency_ms: outcome
            .latency_ms
            .context("probe has no measured latency")?,
        status_code: outcome.status_code,
        message: direct::utf8_text(&outcome.message, 512),
        steps,
        days_left: if target.kind == "tls" {
            outcome.days_left
        } else {
            None
        },
        records: if target.kind == "dns" {
            outcome.records.map(|records| {
                records
                    .iter()
                    .take(64)
                    .map(|r| direct::utf8_text(r, 4096))
                    .collect()
            })
        } else {
            None
        },
        addons: (!enabled.is_empty()).then_some(Value::Object(enabled)),
    })
}

pub(crate) async fn execute_monitor(
    client: &reqwest::Client,
    target: DirectMonitorProbeTarget,
    slot: u64,
) -> Result<DirectMonitorProbeSample> {
    let probe = Probe {
        target: target.target.clone(),
        kind: target.kind.clone(),
        method: target.method.clone(),
        options: Value::Object(target.options.clone()),
        expected_status: target.expected_status.clone(),
        keyword: target.keyword.clone(),
        timeout_ms: target.timeout_ms,
        warn_days: target.warn_days,
    };
    let deadline = TokioInstant::now() + Duration::from_millis(target.timeout_ms);
    let (outcome, addons) = tokio::join!(
        execute_primary(client, &probe, deadline),
        addons(client, &target, deadline)
    );
    sample(&target, slot, outcome, addons)
}

#[cfg(test)]
mod tests;
