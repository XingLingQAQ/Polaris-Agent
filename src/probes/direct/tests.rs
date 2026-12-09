use super::*;
use crate::direct::tests::{latency_target, monitor_target, read_request, respond};

fn outcome() -> Outcome {
    Outcome {
        status: 1,
        status_code: 200,
        latency_ms: Some(7),
        message: "测🛰".repeat(200),
        days_left: Some(20.5),
        records: Some(vec!["界".repeat(2000); 70]),
        ..Default::default()
    }
}

#[test]
fn monitor_details_are_type_specific_and_text_is_bounded_by_utf8_bytes() {
    for kind in ["http", "tcp", "dns", "tls", "http_chain"] {
        let mut target = monitor_target();
        target.kind = kind.into();
        let sample = sample(&target, 120, outcome(), AddonResults::default()).unwrap();
        let value = serde_json::to_value(sample).unwrap();
        assert_eq!(value["monitor_id"], "monitor");
        assert_eq!(value["source_version"], "source-1");
        assert_eq!(value["scheduled_at"], 120);
        assert!(value["observed_at"].is_u64());
        assert_eq!(value["status"], 1);
        assert_eq!(value["latency_ms"], 7);
        assert_eq!(value["status_code"], 200);
        assert!(value["message"].as_str().unwrap().len() <= 512);
        assert_eq!(value.get("days_left").is_some(), kind == "tls");
        assert_eq!(value.get("records").is_some(), kind == "dns");
        assert!(value.get("steps").is_none() && value.get("addons").is_none());
        assert!(value.get("run_id").is_none() && value.get("lease_token").is_none());
        if kind == "dns" {
            let records = value["records"].as_array().unwrap();
            assert_eq!(records.len(), 64);
            assert!(records.iter().all(|r| r.as_str().unwrap().len() <= 4096));
        }
    }
    assert_eq!(direct::utf8_text("ab🛰中", 5), "ab");
    assert_eq!(direct::utf8_text("ab🛰中", 6), "ab🛰");
    let mut target = monitor_target();
    target.kind = "tls".into();
    let mut failed = outcome();
    failed.status = 0;
    failed.days_left = None;
    let value =
        serde_json::to_value(sample(&target, 120, failed, AddonResults::default()).unwrap())
            .unwrap();
    assert_eq!(value["status"], 0);
    assert!(value.get("days_left").is_none());
}

#[test]
fn addons_only_include_enabled_keys_and_exact_per_kind_fields() {
    for ssl in [0, 1] {
        for domain in [0, 1] {
            for dns in [0, 1] {
                let mut target = monitor_target();
                target.check_ssl = ssl;
                target.check_domain = domain;
                target.check_dns = dns;
                let reading = |tls_valid| AddonResult {
                    status: 2,
                    days_left: None,
                    message: "域🛰".repeat(300),
                    observed_at: 120,
                    tls_valid,
                    records: Some(vec!["文".repeat(800); 70]),
                    rcode: Some("NOERROR".into()),
                };
                let addons = AddonResults {
                    ssl: Some(reading(Some(false))),
                    domain: Some(reading(None)),
                    dns: Some(reading(None)),
                };
                let value =
                    serde_json::to_value(sample(&target, 120, outcome(), addons).unwrap()).unwrap();
                if ssl + domain + dns == 0 {
                    assert!(value.get("addons").is_none());
                    continue;
                }
                let addons = value["addons"].as_object().unwrap();
                assert_eq!(addons.len(), (ssl + domain + dns) as usize);
                for (kind, flag, count) in [("ssl", ssl, 5), ("domain", domain, 4), ("dns", dns, 5)]
                {
                    if flag == 0 {
                        assert!(!addons.contains_key(kind));
                        continue;
                    }
                    let value = &addons[kind];
                    assert_eq!(value.as_object().unwrap().len(), count);
                    assert_eq!(value["status"], 2);
                    assert_eq!(value["observed_at"], 120);
                    assert!(value["message"].as_str().unwrap().len() <= 512);
                    if kind == "dns" {
                        assert!(value.get("days_left").is_none());
                        assert_eq!(value["records"].as_array().unwrap().len(), 64);
                        assert!(value["records"].as_array().unwrap().iter().all(|r| r
                            .as_str()
                            .unwrap()
                            .len()
                            <= 2048));
                        assert_eq!(value["rcode"], "NOERROR");
                    } else {
                        assert!(value["days_left"].is_null());
                    }
                    if kind == "ssl" {
                        assert_eq!(value["tls_valid"], false);
                    }
                }
            }
        }
    }
}

#[test]
fn addon_addresses_share_tcp_and_middleware_target_rules() {
    for (kind, address, options, host, port) in [
        ("tcp", "tcp://api.example.com:443", json!({}), "api.example.com", Some(443)),
        ("tcp", "tcp://[::1]:8443", json!({}), "::1", Some(8443)),
        ("redis", "cache.example.com", json!({}), "cache.example.com", Some(6379)),
        ("smtp", "mail.example.com", json!({"starttls":true}), "mail.example.com", Some(587)),
        ("imap", "mail.example.com", json!({"tls":true}), "mail.example.com", Some(993)),
        ("grpc", "api.example.com", json!({"tls":true}), "api.example.com", Some(443)),
        ("dns", "api.example.com", json!({}), "api.example.com", None),
        ("icmp", "api.example.com", json!({}), "api.example.com", None),
        ("tcp", "api.example.com", json!({}), "api.example.com", None),
        ("udp", "udp://api.example.com:53", json!({}), "api.example.com", Some(53)),
        ("http", "https://api.example.com/path", json!({}), "api.example.com", Some(443)),
        ("websocket", "wss://api.example.com/socket", json!({}), "api.example.com", Some(443)),
        ("http_chain", "", json!({"steps":[{"url":"https://api.example.com:8443/"}]}), "api.example.com", Some(8443)),
    ] {
        let mut target = monitor_target();
        target.kind = kind.into();
        target.target = address.into();
        target.options = options.as_object().unwrap().clone();
        assert_eq!(addon_host(&target).unwrap(), (host.into(), port), "{kind}: {address}");
    }
}

#[tokio::test]
async fn missing_ssl_port_does_not_block_dns_or_domain_checks() {
    let mut target = monitor_target();
    target.kind = "tcp".into();
    target.target = "localhost".into();
    target.check_ssl = 1;
    target.check_dns = 1;
    target.check_domain = 1;
    target.options = serde_json::from_value(json!({"dns":{"recordType":"A","expected":"127.0.0.1"}})).unwrap();
    let results = addons(&reqwest::Client::new(), &target, TokioInstant::now() + Duration::from_secs(5)).await;
    assert_eq!(results.dns.unwrap().status, 1);
    assert!(results.ssl.unwrap().message.contains("no port"));
    assert!(results.domain.unwrap().message.contains("no registrable domain"));
}

#[tokio::test]
async fn tcp_probe_deadline_covers_waiting_for_a_banner() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = monitor_target();
    target.kind = "tcp".into();
    target.target = format!("tcp://{}", listener.local_addr().unwrap());
    target.timeout_ms = 40;
    target.options = serde_json::from_value(json!({"expect":"never"})).unwrap();
    let client = reqwest::Client::new();
    let (sample, (mut stream, _)) = tokio::join!(
        execute_monitor(&client, target, 120),
        async { listener.accept().await.unwrap() }
    );
    assert_eq!(sample.unwrap().status, 0);
    let mut byte = [0];
    assert_eq!(tokio::time::timeout(Duration::from_secs(1), stream.read(&mut byte)).await.unwrap().unwrap(), 0);
}

#[tokio::test]
async fn latency_reuses_tcp_and_reports_connection_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = latency_target();
    target.target = listener.local_addr().unwrap().to_string();
    let client = reqwest::Client::new();
    let sample = execute_latency(&client, target.clone()).await;
    assert!(sample.success && sample.latency_ms.unwrap().is_finite() && sample.error.is_none());
    assert_eq!(sample.target_id, target.id);
    assert_eq!(sample.target_version, target.target_version);
    assert!(sample.observed_at <= direct::now() && sample.observed_at + 1 >= direct::now());
    drop(listener);
    target.target_version = "fedcba9876543210".into();
    let sample = execute_latency(&client, target.clone()).await;
    assert!(!sample.success && sample.latency_ms.is_none() && sample.error.is_some());
    assert_eq!(sample.target_id, target.id);
    assert_eq!(sample.target_version, target.target_version);
}

#[tokio::test]
async fn monitor_executes_method_options_status_keyword_and_timeout() {
    for (body, status, keyword, expected_status) in [
        ("needle", 201, "needle", "201"),
        ("missing", 201, "needle", "201"),
        ("needle", 202, "needle", "201"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut target = monitor_target();
        target.target = format!("http://fixture.example.com:{}", listener.local_addr().unwrap().port());
        target.method = "POST".into();
        target.expected_status = expected_status.into();
        target.keyword = Some(keyword.into());
        target.options =
            serde_json::from_value(json!({"body":"{\"input\":1}","headers":{"x-probe":"present"}}))
                .unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, request) = read_request(&mut socket).await;
            assert!(path.starts_with("POST / "));
            assert_eq!(request, json!({"input":1}));
            respond(&mut socket, status, json!({"data":body})).await;
        });
        let sample = execute_monitor(
            &super::super::fixture_http_client(),
            target,
            direct::monitor_slot(direct::now(), 60),
        )
        .await
        .unwrap();
        assert_eq!(sample.status, u8::from(body == "needle" && status == 201));
        assert_eq!(sample.status_code, status);
        server.await.unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = monitor_target();
    target.target = format!("http://fixture.example.com:{}", listener.local_addr().unwrap().port());
    target.timeout_ms = 20;
    let started = Instant::now();
    let sample = execute_monitor(&super::super::fixture_http_client(), target, 120)
        .await
        .unwrap();
    assert_eq!(sample.status, 0);
    assert!(!sample.message.is_empty());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn http_chain_steps_have_exact_wire_keys() {
    let mut target = monitor_target();
    target.kind = "http_chain".into();
    target.options=serde_json::from_value(json!({"steps":[{"name":"first","url":"http://127.0.0.1/","method":"GET","expected_status":"200-299"},{"url":"http://127.0.0.1/","method":"GET"}]})).unwrap();
    let sample = execute_monitor(&reqwest::Client::new(), target, 120)
        .await
        .unwrap();
    let value = serde_json::to_value(sample).unwrap();
    let steps = value["steps"].as_array().unwrap();
    assert!(!steps.is_empty());
    for (index, step) in steps.iter().enumerate() {
        assert_eq!(step.as_object().unwrap().len(), 6);
        for key in ["index", "name", "ok", "statusCode", "latencyMs", "message"] {
            assert!(step.get(key).is_some());
        }
        assert_eq!(step["index"], index + 1);
        assert!(step["message"].as_str().unwrap().len() <= 512);
    }
    assert!(value.get("days_left").is_none() && value.get("records").is_none());
}

#[tokio::test]
async fn dns_addon_executes_and_disabled_addons_are_absent() {
    let mut target = monitor_target();
    target.kind = "dns".into();
    target.target = "localhost".into();
    target.check_dns = 1;
    target.options =
        serde_json::from_value(json!({"dns":{"recordType":"A","expected":"127.0.0.1"}})).unwrap();
    let sample = execute_monitor(
        &reqwest::Client::new(),
        target,
        direct::monitor_slot(direct::now(), 60),
    )
    .await
    .unwrap();
    assert_eq!(sample.status, 1);
    let addons = sample.addons.unwrap();
    assert_eq!(addons.as_object().unwrap().len(), 1);
    assert_eq!(addons["dns"]["status"], 1);
    assert!(addons["dns"]["records"]
        .as_array()
        .unwrap()
        .contains(&json!("127.0.0.1")));
}
