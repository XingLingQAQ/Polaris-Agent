use super::*;
use serde_json::json;

fn job(kind: &str, target: String, options: Value) -> Job {
    serde_json::from_value(json!({"run_id":"run","monitor_id":"monitor","type":kind,"target":target,"options":options,"addons":{},"method":"GET","expected_status":"200-299","keyword":null,"timeout_ms":2000,"warn_days":14,"lease_expires_at":u64::MAX,"lease_token":"lease"})).unwrap()
}

#[test]
fn all_active_kinds_are_accepted_and_optional_results_are_absent() {
    let client = [
        "http_chain",
        "redis",
        "postgres",
        "mysql",
        "grpc",
        "smtp",
        "imap",
        "mqtt",
        "dns",
        "tls",
        "websocket",
    ];
    for kind in client {
        assert!(
            valid_job(&job(kind, "localhost:1".into(), json!({}))),
            "{kind}"
        );
    }
    let result = ResultBody {
        addons: Default::default(),
        run_id: "run".into(),
        lease_token: "lease".into(),
        observed_at: 1,
        status: 1,
        status_code: 0,
        latency_ms: 0,
        message: String::new(),
        steps: None,
        days_left: None,
        records: None,
    };
    let value = serde_json::to_value(result).unwrap();
    for key in ["steps", "days_left", "records"] {
        assert!(value.get(key).is_none());
    }
}

#[tokio::test]
async fn middleware_public_destination_policy_survives_dispatch() {
    for kind in middleware::KINDS {
        let result = execute(
            &reqwest::Client::new(),
            job(kind, "127.0.0.1:1".into(), json!({})),
        )
        .await
        .unwrap();
        assert_eq!(result.status, 0);
        assert_eq!(result.message, "destination blocked");
    }
}

#[tokio::test]
async fn websocket_headers_send_expect_ping_mismatch_and_timeout() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    for mode in 0..3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                    assert_eq!(request.headers()["x-probe"], "fixture");
                    Ok(response)
                },
            )
            .await
            .unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap().into_text().unwrap(),
                "hello"
            );
            if mode == 2 {
                tokio::time::sleep(Duration::from_secs(5)).await;
            } else {
                ws.send(Message::Ping(vec![1, 2])).await.unwrap();
                ws.send(Message::Text(
                    if mode == 0 { "hello ready" } else { "wrong" }.into(),
                ))
                .await
                .unwrap();
            }
        });
        let mut task = job(
            "websocket",
            target,
            json!({"headers":{"X-Probe":"fixture"},"send":"hello","expect":"ready"}),
        );
        task.timeout_ms = 100;
        let result = execute(&reqwest::Client::new(), task).await.unwrap();
        assert_eq!(
            result.status,
            if mode == 0 { 1 } else { 0 },
            "{}",
            result.message
        );
        if mode == 1 {
            assert_eq!(result.message, "WebSocket response mismatch");
        }
        if mode == 2 {
            server.abort();
        } else {
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn primary_dns_dispatch_returns_records() {
    let result = execute(
        &reqwest::Client::new(),
        job(
            "dns",
            "localhost".into(),
            json!({"dns":{"recordType":"A","expected":"127.0.0.1"}}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.status, 1, "{}", result.message);
    assert!(result.records.unwrap().contains(&"127.0.0.1".into()));
}

#[tokio::test]
async fn tls_primary_reports_sni_certificate_days_and_trust_warning() {
    let certificate = rcgen::generate_simple_self_signed(vec!["fixture.test".into()]).unwrap();
    let der = rustls::pki_types::CertificateDer::from(certificate.serialize_der().unwrap());
    let key = rustls::pki_types::PrivateKeyDer::try_from(certificate.serialize_private_key_der())
        .unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![der], key)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let acceptor =
            tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream);
        let start = acceptor.await.unwrap();
        assert_eq!(start.client_hello().server_name(), Some("fixture.test"));
        let _ = start.into_stream(std::sync::Arc::new(config)).await;
    });
    let result = execute(
        &reqwest::Client::new(),
        job("tls", target, json!({"serverName":"fixture.test"})),
    )
    .await
    .unwrap();
    assert_eq!(result.status, 2, "{}", result.message);
    assert!(result.days_left.unwrap() > 0.0);
    assert!(result
        .message
        .starts_with("certificate verification failed:"));
    server.await.unwrap();
}

#[tokio::test]
async fn secure_websocket_validates_the_certificate_and_echo() {
    use futures_util::SinkExt;
    use std::sync::Arc;
    for trusted in [false, true] {
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = rustls::pki_types::CertificateDer::from(certificate.serialize_der().unwrap());
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(certificate.serialize_private_key_der())
                .unwrap();
        let mut roots = transport::roots();
        if trusted {
            roots.add(der.clone()).unwrap();
        }
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("wss://localhost:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(stream) = tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(stream)
                .await
            {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let message = ws.next().await.unwrap().unwrap();
                ws.send(message).await.unwrap();
            }
        });
        let result = websocket::check_with_config(
            &job("websocket", target, json!({"send":"ping","expect":"ping"})),
            transport::tls_config(roots, false),
        )
        .await;
        assert_eq!(result.is_ok(), trusted);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn chain_dispatch_keeps_steps_in_the_upload_contract() {
    let result=execute(&reqwest::Client::new(),job("http_chain","http://127.0.0.1/".into(),json!({"steps":[{"method":"GET","url":"http://127.0.0.1/"},{"method":"GET","url":"http://127.0.0.1/"}]}))).await.unwrap();
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["status"], 0);
    assert_eq!(result["steps"][0]["index"], 1);
    assert_eq!(result["steps"][0]["message"], "destination blocked");
    assert!(result["status_code"].is_number() && result["latency_ms"].is_number());
}
