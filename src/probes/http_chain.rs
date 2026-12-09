pub(super) mod config;
#[cfg(test)]
mod tests;

use super::{down, transport::text, Outcome};
use anyhow::{anyhow, bail, ensure, Result};
use reqwest::{header::HeaderMap, Client};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use tokio::time::Instant;
use url::Url;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StepResult {
    index: usize,
    name: String,
    ok: bool,
    status_code: u16,
    latency_ms: u64,
    message: String,
}

#[derive(Default)]
struct ChainRedactor(BTreeSet<String>);

impl ChainRedactor {
    fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.0.insert(value.to_owned());
        let encoded: String = value
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        self.0.insert(encoded);
        let json = serde_json::to_string(value).unwrap();
        self.0.insert(json[1..json.len() - 1].to_owned());
    }

    fn header(&mut self, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        if ![
            "authorization",
            "cookie",
            "api-key",
            "api_key",
            "apikey",
            "token",
            "secret",
        ]
        .iter()
        .any(|s| name.contains(s))
        {
            return;
        }
        self.add(value);
        if name.contains("authorization") {
            if let Some((_, token)) = value.trim().split_once(char::is_whitespace) {
                self.add(token.trim());
            }
        }
        if name.contains("cookie") {
            for part in value.split([';', ',']) {
                if let Some((_, value)) = part.split_once('=') {
                    self.add(value.trim());
                    self.add(value.trim().trim_matches('"'));
                }
            }
        }
    }

    fn headers(&mut self, headers: &HeaderMap) {
        for (name, value) in headers {
            if let Ok(value) = value.to_str() {
                self.header(name.as_str(), value);
            }
        }
    }

    fn redact(&self, value: &str) -> String {
        let mut secrets = self
            .0
            .iter()
            .filter(|s| value.contains(s.as_str()))
            .collect::<Vec<_>>();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = String::new();
        let mut rest = value;
        while !rest.is_empty() {
            if let Some(secret) = secrets.iter().find(|s| rest.starts_with(s.as_str())) {
                out.push_str("[REDACTED]");
                rest = &rest[secret.len()..];
            } else {
                let ch = rest.chars().next().unwrap();
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        out
    }
}

pub(super) async fn run(options: &Value, deadline: Instant) -> Outcome {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(super::transport::PublicResolver))
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .build();
    match client {
        Ok(client) => run_with_client(&client, options, deadline, true).await,
        Err(_) => down("request failed"),
    }
}

async fn run_with_client(
    client: &Client,
    options: &Value,
    deadline: Instant,
    public_only: bool,
) -> Outcome {
    let mut result = Outcome {
        status: 1,
        steps: Some(Vec::new()),
        ..Default::default()
    };
    if config::validate(options).is_err() {
        result.status = 0;
        result.message = "invalid HTTP chain configuration".into();
        return result;
    }
    let steps = options["steps"].as_array().unwrap();
    let mut values = HashMap::new();
    let mut redactor = ChainRedactor::default();
    for step in steps {
        if let Some(headers) = step["headers"].as_object() {
            for (key, value) in headers {
                redactor.header(key, value.as_str().unwrap());
            }
        }
    }
    let timeout = Duration::from_millis(options["stepTimeoutMs"].as_u64().unwrap_or(10000));
    let mut latency = 0;
    for (index, step) in steps.iter().enumerate() {
        let mut summary = StepResult {
            index: index + 1,
            name: text(step, "name").into(),
            ok: false,
            status_code: 0,
            latency_ms: 0,
            message: String::new(),
        };
        let start = Instant::now();
        match tokio::time::timeout_at(
            deadline.min(start + timeout),
            run_step(
                client,
                step,
                &mut values,
                &mut redactor,
                &mut summary,
                public_only,
            ),
        )
        .await
        {
            Ok(Ok(())) => summary.ok = true,
            Ok(Err(error)) => summary.message = error.to_string(),
            Err(_) => summary.message = "request timed out".into(),
        }
        summary.latency_ms = start.elapsed().as_millis() as u64;
        latency += summary.latency_ms;
        result.status_code = summary.status_code;
        if !summary.ok {
            result.status = 0;
            result.message = format!("step {}: {}", index + 1, summary.message);
        }
        result.steps.as_mut().unwrap().push(summary);
        if result.status == 0 {
            break;
        }
    }
    if result.status == 1
        && options["maxLatencyMs"]
            .as_f64()
            .is_some_and(|limit| latency as f64 > limit)
    {
        result.status = 2;
        result.message = "response exceeded latency threshold".into();
    }
    result.latency_ms = Some(latency);
    result.message = redactor.redact(&result.message);
    for step in result.steps.as_mut().unwrap() {
        step.name = redactor.redact(&step.name);
        step.message = redactor.redact(&step.message);
    }
    result
}

async fn request(
    client: &Client,
    target: &str,
    mut method: String,
    mut body: String,
    mut headers: HeaderMap,
    redactor: &mut ChainRedactor,
    public_only: bool,
) -> Result<reqwest::Response> {
    let mut current = config::chain_url(target)?;
    for redirects in 0..=3 {
        if public_only {
            config::public_url(&current)?;
        }
        let response = client
            .request(method.parse::<reqwest::Method>()?, current.clone())
            .headers(headers.clone())
            .body(body.clone())
            .send()
            .await
            .map_err(|error| {
                let mut cause: &dyn std::error::Error = &error;
                loop {
                    let message = cause.to_string();
                    if matches!(
                        message.as_str(),
                        "destination blocked" | "destination unavailable"
                    ) {
                        return anyhow!(message);
                    }
                    match cause.source() {
                        Some(next) => cause = next,
                        None => return anyhow!("request failed"),
                    }
                }
            })?;
        redactor.headers(response.headers());
        let code = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !matches!(code, 301 | 302 | 303 | 307 | 308) || location.is_empty() {
            return Ok(response);
        }
        ensure!(redirects < 3, "request failed");
        let next = current
            .join(location)
            .map_err(|_| anyhow!("request failed"))?;
        config::chain_url(next.as_str())?;
        ensure!(
            current.scheme() != "https" || next.scheme() == "https",
            "request failed"
        );
        if code == 303 && method != "HEAD" || matches!(code, 301 | 302) && method == "POST" {
            method = "GET".into();
            body.clear();
            headers.remove("content-type");
            headers.remove("content-length");
        }
        if current.origin() != next.origin() {
            ensure!(body.is_empty(), "request failed");
            headers = headers
                .into_iter()
                .filter_map(|(key, value)| {
                    key.filter(|key| matches!(key.as_str(), "accept" | "user-agent"))
                        .map(|key| (key, value))
                })
                .collect();
        }
        current = next;
    }
    bail!("request failed")
}

async fn run_step(
    client: &Client,
    step: &Value,
    values: &mut HashMap<String, String>,
    redactor: &mut ChainRedactor,
    summary: &mut StepResult,
    public_only: bool,
) -> Result<()> {
    let target = config::interpolate(text(step, "url"), values)?;
    let mut raw = serde_json::Map::new();
    if let Some(headers) = step["headers"].as_object() {
        for (name, value) in headers {
            let value = config::interpolate(value.as_str().unwrap(), values)?;
            redactor.header(name, &value);
            raw.insert(name.clone(), Value::String(value));
        }
    }
    ensure!(
        config::headers_valid(&Value::Object(raw.clone())),
        "invalid request headers"
    );
    let mut headers = HeaderMap::new();
    for (name, value) in raw {
        headers.insert(
            name.parse::<reqwest::header::HeaderName>()?,
            value.as_str().unwrap().parse()?,
        );
    }
    let body = config::interpolate(text(step, "body"), values)?;
    ensure!(body.len() <= 16384, "request body too large");
    let response = request(
        client,
        &target,
        text(step, "method").into(),
        body,
        headers,
        redactor,
        public_only,
    )
    .await?;
    summary.status_code = response.status().as_u16();
    let (low, high) = config::expected(step.get("expected_status")).unwrap();
    ensure!(
        (low..=high).contains(&summary.status_code),
        "unexpected HTTP status {}",
        summary.status_code
    );
    ensure!(
        text(step, "method") == "HEAD" || response.content_length().is_none_or(|n| n <= 1048576),
        "response body too large"
    );
    let headers = response.headers().clone();
    let content = super::read_limited(response, 1048576).await.map_err(|e| {
        if e.to_string() == "response body too large" {
            e
        } else {
            anyhow!("request failed")
        }
    })?;
    let keyword = text(step, "keyword");
    ensure!(
        keyword.is_empty()
            || content
                .windows(keyword.len())
                .any(|part| part == keyword.as_bytes()),
        "response keyword missing"
    );
    let rules = step["extract"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let parsed = if rules.iter().any(|r| text(r, "source") == "json") {
        serde_json::from_slice::<Value>(&content).map_err(|_| anyhow!("response is not JSON"))?
    } else {
        Value::Null
    };
    for rule in rules {
        let value = if text(rule, "source") == "json" {
            config::extract_json(&parsed, text(rule, "path"))
        } else {
            let entries = headers
                .get_all(text(rule, "path"))
                .iter()
                .map(|v| v.to_str().ok())
                .collect::<Option<Vec<_>>>();
            entries.filter(|v| !v.is_empty()).map(|v| v.join(", "))
        }
        .filter(|s| s.len() <= 16384)
        .ok_or_else(|| anyhow!("variable extraction failed"))?;
        // 所有提取值均脱敏，与服务端一致。 / Redact every extracted value, matching the server.
        redactor.add(&value);
        values.insert(text(rule, "name").into(), value);
    }
    Ok(())
}
