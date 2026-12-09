use super::super::transport;
use super::*;

fn safe_name(name: &str) -> bool {
    !matches!(name, "__proto__" | "prototype" | "constructor")
}

fn variable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && safe_name(name)
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn variables(template: &str) -> Result<Vec<&str>> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some((prefix, suffix)) = rest.split_once("{{") {
        ensure!(!prefix.contains("}}"), "invalid template");
        let (name, suffix) = suffix
            .split_once("}}")
            .ok_or_else(|| anyhow!("invalid template"))?;
        ensure!(variable(name), "invalid template");
        names.push(name);
        rest = suffix;
    }
    ensure!(!rest.contains("}}"), "invalid template");
    Ok(names)
}

pub(super) fn interpolate(template: &str, values: &HashMap<String, String>) -> Result<String> {
    let names = variables(template)?;
    let mut out = String::new();
    let mut rest = template;
    for name in names {
        let (prefix, suffix) = rest.split_once("{{").unwrap();
        out.push_str(prefix);
        out.push_str(
            values
                .get(name)
                .ok_or_else(|| anyhow!("undefined variable"))?,
        );
        rest = &suffix[name.len() + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

pub(in crate::probes) fn chain_url(value: &str) -> Result<Url> {
    ensure!(
        !value.is_empty()
            && value.len() <= 8192
            && (value.starts_with("http://") || value.starts_with("https://"))
            && value
                .bytes()
                .all(|b| (33..=126).contains(&b) && !b"\\{}#".contains(&b)),
        "destination blocked"
    );
    for (i, b) in value.bytes().enumerate() {
        ensure!(
            b != b'%'
                || value
                    .as_bytes()
                    .get(i + 1..i + 3)
                    .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)),
            "destination blocked"
        );
    }
    let raw = value
        .split_once("://")
        .unwrap()
        .1
        .split(['/', '?'])
        .next()
        .unwrap();
    ensure!(
        !raw.contains(['@', '%']) && !raw.ends_with(':'),
        "destination blocked"
    );
    let (host, _) =
        transport::host_port(raw, Some(80)).map_err(|_| anyhow!("destination blocked"))?;
    let url = Url::parse(value).map_err(|_| anyhow!("destination blocked"))?;
    let parsed_host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let same = match (
        host.parse::<std::net::IpAddr>(),
        parsed_host.parse::<std::net::IpAddr>(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => host
            .trim_end_matches('.')
            .eq_ignore_ascii_case(parsed_host.trim_end_matches('.')),
    };
    ensure!(
        same && url.username().is_empty() && url.password().is_none() && url.port() != Some(0),
        "destination blocked"
    );
    Ok(url)
}

fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&b))
}

pub(in crate::probes) fn public_url(url: &Url) -> Result<()> {
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        ensure!(
            !matches!(ip, std::net::IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some())
                && transport::public_ip(ip),
            "destination blocked"
        );
    } else {
        ensure!(
            host.contains('.')
                && ![
                    "localhost",
                    "local",
                    "internal",
                    "home",
                    "arpa",
                    "invalid",
                    "test",
                    "example"
                ]
                .iter()
                .any(|suffix| host.ends_with(&format!(".{suffix}"))),
            "destination blocked"
        );
    }
    Ok(())
}

pub(super) fn headers_valid(value: &Value) -> bool {
    let Some(headers) = value.as_object() else {
        return false;
    };
    if headers.len() > 100 {
        return false;
    }
    let mut seen = BTreeSet::new();
    headers.iter().all(|(key, value)| {
        header_name(key)
            && ![
                "host",
                "connection",
                "content-length",
                "transfer-encoding",
                "upgrade",
                "trailer",
                "te",
                "proxy-authorization",
                "proxy-connection",
                "expect",
            ]
            .contains(&key.to_ascii_lowercase().as_str())
            && seen.insert(key.to_ascii_lowercase())
            && value
                .as_str()
                .is_some_and(|v| v.len() <= 16384 && v.bytes().all(|b| (32..=126).contains(&b)))
    })
}

pub(super) fn expected(value: Option<&Value>) -> Option<(u16, u16)> {
    let Some(value) = value else {
        return Some((200, 299));
    };
    if let Some(n) = value.as_f64() {
        return (n.fract() == 0.0 && (100.0..=599.0).contains(&n)).then_some((n as u16, n as u16));
    }
    let s = value.as_str()?;
    if s.len() == 3 && s.ends_with("xx") && (b'1'..=b'5').contains(&s.as_bytes()[0]) {
        let low = u16::from(s.as_bytes()[0] - b'0') * 100;
        return Some((low, low + 99));
    }
    let (low, high) = s.split_once('-').unwrap_or((s, s));
    let parse = |s: &str| -> Option<u16> {
        if s.len() != 3 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok().filter(|n| (100..=599).contains(n))
    };
    let (low, high) = (parse(low)?, parse(high)?);
    (low <= high).then_some((low, high))
}

fn path_parts(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = path.split('.').collect();
    if path.is_empty() || path.len() > 256 || parts.len() > 32 {
        return None;
    }
    parts
        .iter()
        .all(|part| {
            safe_name(part)
                && (numeric_part(part)
                    || part
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
        })
        .then_some(parts)
}

fn index(value: &str) -> Option<usize> {
    if !numeric_part(value) {
        return None;
    }
    value.parse().ok()
}

fn numeric_part(value: &str) -> bool {
    !value.is_empty()
        && (value == "0" || !value.starts_with('0'))
        && value.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn extract_json<'a>(mut value: &'a Value, path: &str) -> Option<String> {
    for part in path_parts(path)? {
        value = match value {
            Value::Array(values) => values.get(index(part)?)?,
            Value::Object(values) => values.get(part)?,
            _ => return None,
        };
    }
    let s = match value {
        Value::String(s) => s.clone(),
        Value::Bool(v) => v.to_string(),
        Value::Number(v) => {
            let n = v.as_f64()?;
            if n.fract() != 0.0 || n.abs() > 9007199254740991.0 {
                return None;
            }
            if n == 0.0 {
                "0".into()
            } else {
                format!("{n:.0}")
            }
        }
        _ => return None,
    };
    (s.len() <= 16384).then_some(s)
}

fn known(value: &Value, fields: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.keys().all(|key| fields.contains(&key.as_str())))
}
fn optional_text(value: Option<&Value>, limit: usize) -> bool {
    value.is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= limit))
}

pub(super) fn validate(o: &Value) -> Result<()> {
    let object = o.as_object().ok_or_else(|| anyhow!("invalid options"))?;
    ensure!(
        o.to_string().len() <= 64000 && transport::source_valid(o) && transport::latency_valid(o),
        "invalid options"
    );
    ensure!(
        object.keys().all(
            |k| ["steps", "stepTimeoutMs", "maxLatencyMs"].contains(&k.as_str())
                || transport::METADATA_FIELDS.contains(&k.as_str())
        ),
        "invalid options"
    );
    ensure!(
        o.get("stepTimeoutMs")
            .is_none_or(|v| v.as_u64().is_some_and(|n| (100..=60000).contains(&n))),
        "invalid timeout"
    );
    let steps = o["steps"]
        .as_array()
        .ok_or_else(|| anyhow!("invalid steps"))?;
    ensure!((2..=5).contains(&steps.len()), "invalid steps");
    let mut defined = HashMap::new();
    for step in steps {
        ensure!(
            known(
                step,
                &[
                    "name",
                    "method",
                    "url",
                    "headers",
                    "body",
                    "expected_status",
                    "keyword",
                    "extract"
                ]
            ),
            "invalid step"
        );
        ensure!(
            step.get("name")
                .is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty()
                    && s.len() <= 80
                    && s.trim() == s
                    && !s
                        .chars()
                        .any(|c| c <= '\u{1f}' || c == '\u{7f}' || c == '{' || c == '}'))),
            "invalid name"
        );
        ensure!(
            ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"].contains(&text(step, "method")),
            "invalid method"
        );
        ensure!(
            !text(step, "url").is_empty() && optional_text(step.get("url"), 8192),
            "invalid url"
        );
        ensure!(
            step.get("headers").is_none_or(headers_valid),
            "invalid headers"
        );
        ensure!(
            optional_text(step.get("body"), 16384)
                && (step.get("body").is_none() || !matches!(text(step, "method"), "GET" | "HEAD")),
            "invalid body"
        );
        ensure!(
            expected(step.get("expected_status")).is_some(),
            "invalid status"
        );
        ensure!(
            optional_text(step.get("keyword"), 4096)
                && !text(step, "keyword").contains("{{")
                && !text(step, "keyword").contains("}}"),
            "invalid keyword"
        );
        let mut templates = vec![text(step, "url"), text(step, "body")];
        if let Some(headers) = step["headers"].as_object() {
            templates.extend(headers.values().map(|v| v.as_str().unwrap()));
        }
        for template in templates {
            for name in variables(template)? {
                ensure!(defined.contains_key(name), "undefined variable");
            }
        }
        let mut sample = text(step, "url").to_owned();
        if sample.starts_with("{{") {
            let end = sample.find("}}").unwrap() + 2;
            sample.replace_range(..end, "https://example.com");
        }
        chain_url(&interpolate(&sample, &defined)?)?;
        if let Some(rules) = step.get("extract") {
            let rules = rules
                .as_array()
                .ok_or_else(|| anyhow!("invalid extraction"))?;
            ensure!(rules.len() <= 20, "invalid extraction");
            for rule in rules {
                ensure!(
                    known(rule, &["name", "source", "path", "secret"])
                        && matches!(text(rule, "source"), "json" | "header")
                        && rule.get("secret").is_none_or(Value::is_boolean),
                    "invalid extraction"
                );
                let name = text(rule, "name");
                ensure!(
                    variable(name) && !defined.contains_key(name),
                    "invalid variable"
                );
                ensure!(
                    if text(rule, "source") == "json" {
                        path_parts(text(rule, "path")).is_some()
                    } else {
                        header_name(text(rule, "path"))
                    },
                    "invalid path"
                );
                defined.insert(name.into(), "polaris".into());
            }
        }
    }
    Ok(())
}
