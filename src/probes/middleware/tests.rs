use super::*;
use serde_json::json;

async fn check(kind: &str, target: &str, options: &Value) -> Result<()> {
    check_with_config(
        kind,
        target,
        options,
        transport::tls_config(transport::roots(), kind == "grpc"),
        false,
    )
    .await
}

use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{timeout, Duration},
};

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    (listener, target)
}

fn certificate(h2: bool) -> (tokio_rustls::TlsAcceptor, Arc<ClientConfig>) {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = rustls::pki_types::CertificateDer::from(certificate.serialize_der().unwrap());
    let key = rustls::pki_types::PrivateKeyDer::try_from(certificate.serialize_private_key_der())
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.clone()).unwrap();
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![der], key)
        .unwrap();
    if h2 {
        config.alpn_protocols = vec![b"h2".to_vec()];
    }
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        transport::tls_config(roots, h2),
    )
}

async fn read_exact(stream: &mut BoxStream, expected: &[u8]) {
    let mut bytes = vec![0; expected.len()];
    stream.read_exact(&mut bytes).await.unwrap();
    assert_eq!(bytes, expected);
}

fn mysql_greeting() -> Vec<u8> {
    let mut body = vec![10];
    body.extend_from_slice(b"8.0.36\0");
    let end = body.len() - 1;
    body.resize(end + 32, 0);
    body[end + 14..end + 16].copy_from_slice(&0x0a01u16.to_le_bytes());
    body[end + 16] = 45;
    let mut packet = vec![body.len() as u8, 0, 0, 0];
    packet.extend(body);
    packet
}

async fn grpc_server(stream: BoxStream, status: &str, serving: u8, header_status: bool) {
    let mut server = h2::server::handshake(stream).await.unwrap();
    let (request, mut reply) = server.accept().await.unwrap().unwrap();
    assert_eq!(request.uri().path(), "/grpc.health.v1.Health/Check");
    assert_eq!(request.headers()["te"], "trailers");
    let mut body = request.into_body();
    let mut received = Vec::new();
    while let Some(data) = body.data().await {
        received.extend_from_slice(&data.unwrap());
    }
    assert_eq!(received, [0, 0, 0, 0, 5, 10, 3, b'a', b'p', b'i']);
    let mut response = http::Response::builder()
        .status(200)
        .header("content-type", "application/grpc");
    if header_status {
        response = response.header("grpc-status", "0");
    }
    let mut send = reply
        .send_response(response.body(()).unwrap(), false)
        .unwrap();
    send.send_data(bytes::Bytes::from(vec![0, 0, 0, 0, 2, 8, serving]), false)
        .unwrap();
    let mut trailers = http::HeaderMap::new();
    trailers.insert("grpc-status", status.parse().unwrap());
    send.send_trailers(trailers).unwrap();
    while server.accept().await.is_some() {}
}

async fn fixture(
    kind: &'static str,
    tls: bool,
    starttls: bool,
) -> (String, Value, Arc<ClientConfig>, JoinHandle<()>) {
    let (listener, target) = listener().await;
    let (acceptor, config) = certificate(kind == "grpc");
    let mut options = json!({"tls":tls,"serverName":"localhost"});
    match kind {
        "redis" | "mqtt" => {
            options["username"] = json!("alice");
            options["password"] = json!("s3cret");
        }
        "postgres" => {
            options["user"] = json!("probe");
            options["database"] = json!("health");
        }
        "grpc" => options["service"] = json!("api"),
        "smtp" | "imap" => options["starttls"] = json!(starttls),
        _ => {}
    }
    if kind == "mqtt" {
        options["clientId"] = json!("test-client");
    }
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream: BoxStream = Box::new(socket);
        if tls && !matches!(kind, "postgres" | "mysql") {
            stream = Box::new(acceptor.accept(stream).await.unwrap());
        }
        match kind {
            "redis" => {
                read_exact(&mut stream, &redis_command(&["AUTH", "alice", "s3cret"])).await;
                stream.write_all(b"+OK\r\n").await.unwrap();
                read_exact(&mut stream, &redis_command(&["PING"])).await;
                stream.write_all(b"+PONG\r\n").await.unwrap();
            }
            "postgres" => {
                if tls {
                    read_exact(&mut stream, &[0, 0, 0, 8, 4, 210, 22, 47]).await;
                    stream.write_all(b"S").await.unwrap();
                    stream = Box::new(acceptor.accept(stream).await.unwrap());
                }
                let size = stream.read_u32().await.unwrap() as usize;
                let mut body = vec![0; size - 4];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(&body, b"\0\x03\0\0user\0probe\0database\0health\0\0");
                stream
                    .write_all(b"R\0\0\0\x0c\0\0\0\x05salt")
                    .await
                    .unwrap();
            }
            "mysql" => {
                stream.write_all(&mysql_greeting()).await.unwrap();
                if tls {
                    let mut packet = [0; 36];
                    stream.read_exact(&mut packet).await.unwrap();
                    assert_eq!(&packet[..4], &[32, 0, 0, 1]);
                    assert_ne!(packet[5] & 8, 0);
                    let _ = acceptor.accept(stream).await.unwrap();
                }
            }
            "smtp" => {
                stream.write_all(b"220 fixture\r\n").await.unwrap();
                read_exact(&mut stream, b"EHLO polaris.invalid\r\n").await;
                stream
                    .write_all(b"250-fixture\r\n250 STARTTLS\r\n")
                    .await
                    .unwrap();
                if starttls {
                    read_exact(&mut stream, b"STARTTLS\r\n").await;
                    stream.write_all(b"220 Ready\r\n").await.unwrap();
                    stream = Box::new(acceptor.accept(stream).await.unwrap());
                    read_exact(&mut stream, b"EHLO polaris.invalid\r\n").await;
                    stream.write_all(b"250 fixture\r\n").await.unwrap();
                }
                read_exact(&mut stream, b"QUIT\r\n").await;
            }
            "imap" => {
                stream.write_all(b"* OK fixture\r\n").await.unwrap();
                if starttls {
                    read_exact(&mut stream, b"A000 STARTTLS\r\n").await;
                    stream.write_all(b"A000 OK Ready\r\n").await.unwrap();
                    stream = Box::new(acceptor.accept(stream).await.unwrap());
                }
                read_exact(&mut stream, b"A001 NOOP\r\n").await;
                stream
                    .write_all(b"* 1 EXISTS\r\nA001 OK done\r\n")
                    .await
                    .unwrap();
                read_exact(&mut stream, b"A002 LOGOUT\r\n").await;
            }
            "mqtt" => {
                assert_eq!(stream.read_u8().await.unwrap(), 0x10);
                let mut size = 0;
                let mut shift = 0;
                loop {
                    let b = stream.read_u8().await.unwrap();
                    size |= usize::from(b & 127) << shift;
                    if b & 128 == 0 {
                        break;
                    }
                    shift += 7;
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(&body[..10], &[0, 4, b'M', b'Q', b'T', b'T', 4, 0xc2, 0, 10]);
                assert_eq!(&body[10..], b"\0\x0btest-client\0\x05alice\0\x06s3cret");
                stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
                read_exact(&mut stream, &[0xe0, 0]).await;
            }
            "grpc" => grpc_server(stream, "0", 1, false).await,
            _ => unreachable!(),
        }
    });
    (target, options, config, server)
}

#[tokio::test]
async fn all_protocols_complete_plaintext_and_verified_tls_handshakes() {
    for kind in KINDS {
        for tls in [false, true] {
            let (target, options, config, server) = fixture(kind, tls, false).await;
            timeout(
                Duration::from_secs(3),
                check_with_config(kind, &target, &options, config, false),
            )
            .await
            .unwrap()
            .unwrap();
            timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }
    }
}

#[tokio::test]
async fn smtp_and_imap_upgrade_with_starttls() {
    for kind in ["smtp", "imap"] {
        let (target, options, config, server) = fixture(kind, false, true).await;
        timeout(
            Duration::from_secs(3),
            check_with_config(kind, &target, &options, config, false),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn all_protocols_reject_invalid_replies_and_stalled_connections() {
    for kind in KINDS {
        let (listener, target) = listener().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"invalid\r\n").await.unwrap();
        });
        let result = timeout(Duration::from_secs(1), check(kind, &target, &json!({}))).await;
        assert!(result.unwrap().is_err(), "{kind}");
        server.await.unwrap();

        let (listener, target) = self::listener().await;
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        assert!(
            timeout(Duration::from_millis(40), check(kind, &target, &json!({})))
                .await
                .is_err(),
            "{kind}"
        );
        server.abort();
    }
}

#[tokio::test]
async fn authentication_failure_does_not_send_ping() {
    let (listener, target) = listener().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = vec![0; redis_command(&["AUTH", "bad"]).len()];
        stream.read_exact(&mut request).await.unwrap();
        stream.write_all(b"-ERR bad secret\r\n").await.unwrap();
        assert_eq!(
            stream.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    });
    assert!(check("redis", &target, &json!({"password":"bad"}))
        .await
        .is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn grpc_rejects_failure_trailers_nonserving_and_ambiguous_status() {
    for (status, serving, header) in [("7", 1, false), ("0", 2, false), ("0", 1, true)] {
        let (listener, target) = listener().await;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            grpc_server(Box::new(socket), status, serving, header).await;
        });
        assert!(timeout(
            Duration::from_secs(2),
            check("grpc", &target, &json!({"service":"api"}))
        )
        .await
        .unwrap()
        .is_err());
        server.await.unwrap();
    }
}

#[test]
fn defaults_target_syntax_and_options_match_backend() {
    for (kind, plain, secure) in [
        ("redis", 6379, 6379),
        ("postgres", 5432, 5432),
        ("mysql", 3306, 3306),
        ("grpc", 50051, 443),
        ("smtp", 25, 465),
        ("imap", 143, 993),
        ("mqtt", 1883, 8883),
    ] {
        assert_eq!(port(kind, &json!({})), plain);
        assert_eq!(port(kind, &json!({"tls":true})), secure);
        assert!(validate(kind, &json!({})).is_ok());
    }
    assert_eq!(port("smtp", &json!({"starttls":true})), 587);
    for target in [
        "example.com",
        "[2001:db8::1]",
        "2001:db8::1",
        "localhost:25",
        "[::1]:443",
    ] {
        assert!(transport::host_port(target, Some(25)).is_ok());
    }
    for target in [
        "https://example.com",
        "user@host",
        "host:0",
        "127.1",
        "host:",
        "[example.com]:25",
        "host:65536",
        "::1%3",
    ] {
        assert!(transport::host_port(target, Some(25)).is_err(), "{target}");
    }
    for (kind, options, code) in [
        (
            "smtp",
            json!({"tls":true,"starttls":true}),
            "middleware_tls_conflict",
        ),
        ("redis", json!({"tls":"true"}), "middleware_tls_invalid"),
        (
            "mysql",
            json!({"username":"user"}),
            "middleware_options_invalid",
        ),
        (
            "mqtt",
            json!({"password":"secret"}),
            "middleware_credentials_invalid",
        ),
        (
            "postgres",
            json!({"user":"a\0b"}),
            "middleware_user_invalid",
        ),
        (
            "grpc",
            json!({"maxLatencyMs":0}),
            "middleware_max_latency_invalid",
        ),
    ] {
        assert_eq!(validate(kind, &options).unwrap_err().to_string(), code);
    }
}

#[tokio::test]
async fn tls_rejects_untrusted_roots_wrong_sni_and_missing_h2_alpn() {
    for (kind, wrong_name, untrusted, no_alpn) in [
        ("redis", true, false, false),
        ("redis", false, true, false),
        ("grpc", false, false, true),
    ] {
        let (listener, target) = listener().await;
        let (acceptor, trusted) = certificate(!no_alpn && kind == "grpc");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(stream).await;
        });
        let mut config = (*trusted).clone();
        if kind == "grpc" {
            config.alpn_protocols = vec![b"h2".to_vec()];
        }
        let config = if untrusted {
            transport::tls_config(transport::roots(), false)
        } else {
            Arc::new(config)
        };
        let result = check_with_config(
            kind,
            &target,
            &json!({"tls":true,"serverName":if wrong_name {"wrong.test"} else {"localhost"}}),
            config,
            false,
        )
        .await;
        assert!(result.is_err());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn starttls_rejects_injected_plaintext_after_upgrade_reply() {
    for kind in ["smtp", "imap"] {
        let (listener, target) = listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream: BoxStream = Box::new(stream);
            if kind == "smtp" {
                stream.write_all(b"220 fixture\r\n").await.unwrap();
                read_exact(&mut stream, b"EHLO polaris.invalid\r\n").await;
                stream.write_all(b"250 STARTTLS\r\n").await.unwrap();
                read_exact(&mut stream, b"STARTTLS\r\n").await;
                stream
                    .write_all(b"220 Ready\r\n250 injected\r\n")
                    .await
                    .unwrap();
            } else {
                stream.write_all(b"* OK fixture\r\n").await.unwrap();
                read_exact(&mut stream, b"A000 STARTTLS\r\n").await;
                stream
                    .write_all(b"A000 OK Ready\r\n* OK injected\r\n")
                    .await
                    .unwrap();
            }
        });
        let error = check(kind, &target, &json!({"starttls":true}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "unexpected plaintext after STARTTLS");
        server.await.unwrap();
    }
}
