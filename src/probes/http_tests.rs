use super::*;
use tokio::net::TcpListener;

async fn request_text(socket: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(end) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&bytes[..end]);
            let length = header
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                return String::from_utf8(bytes).unwrap();
            }
        }
    }
}

fn probe(target: String) -> Probe {
    serde_json::from_value(serde_json::json!({
        "target": target, "type": "http", "method": "POST", "timeout_ms": 5000,
        "expected_status": "200-299", "keyword": null,
        "options": { "headers": {"X-Custom-Secret": "secret", "Cookie": "session=secret"},
                     "auth": {"type":"bearer","token":"secret"}, "body":"private body" }
    }))
    .unwrap()
}

async fn respond(socket: &mut TcpStream, status: u16, location: Option<&str>) {
    let location = location
        .map(|v| format!("Location: {v}\r\n"))
        .unwrap_or_default();
    socket.write_all(format!("HTTP/1.1 {status} Result\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
}

#[tokio::test]
async fn plain_http_rejects_private_targets_and_dns_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = target_client_builder().build().unwrap();
    for target in [
        format!("http://{}", listener.local_addr().unwrap()),
        "http://[::ffff:127.0.0.1]/".into(),
        "http://169.254.169.254/latest/meta-data/".into(),
        "http://10.0.0.1/".into(),
        "http://localhost/".into(),
        "https://user:secret@example.com/".into(),
    ] {
        let job = probe(target);
        assert_eq!(
            run_http(&client, &job).await.unwrap_err().to_string(),
            "destination blocked",
            "{}",
            job.target
        );
    }
    assert_eq!(
        transport::public_addresses("localhost", 80)
            .await
            .unwrap_err()
            .to_string(),
        "destination blocked"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn plain_http_rejects_raw_urls_before_request_normalization() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let authority = format!("fixture.example.com:{port}");
    let client = fixture_http_client();
    for target in [
        format!("http://user:secret@{authority}/"),
        format!("http://user@{authority}/"),
        format!("http://:secret@{authority}/"),
        format!("http://@{authority}/"),
        format!("http://%66ixture.example.com:{port}/"),
        format!("http://{authority}/bad path"),
        format!("http://{authority}\\path"),
        format!("http://fix\nture.example.com:{port}/"),
    ] {
        let job = probe(target);
        tokio::select! {
            result = run_http(&client, &job) => {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "destination blocked",
                    "{}",
                    job.target
                );
            }
            _ = listener.accept() => panic!("blocked URL reached the listener: {}", job.target),
        }
    }
}

#[tokio::test]
async fn redirects_validate_every_hop_before_connecting() {
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blocked = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!(
        "http://fixture.example.com:{}/",
        source.local_addr().unwrap().port()
    );
    let private = format!("http://{}/secret", blocked.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for location in ["/middle".to_owned(), private] {
            let (mut socket, _) = source.accept().await.unwrap();
            request_text(&mut socket).await;
            respond(&mut socket, 307, Some(&location)).await;
        }
    });
    assert!(run_http(&fixture_http_client(), &probe(target))
        .await
        .is_err());
    server.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), blocked.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn same_origin_preserves_credentials_but_cross_origin_strips_all_custom_data() {
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!(
        "http://fixture.example.com:{}/",
        source.local_addr().unwrap().port()
    );
    let redirect = format!(
        "http://fixture.example.com:{}/final",
        destination.local_addr().unwrap().port()
    );
    let server = tokio::spawn(async move {
        for location in ["/same".to_owned(), redirect] {
            let (mut socket, _) = source.accept().await.unwrap();
            let request = request_text(&mut socket).await;
            assert!(request.starts_with("POST "));
            assert!(request
                .to_ascii_lowercase()
                .contains("x-custom-secret: secret"));
            assert!(request.contains("private body"));
            respond(&mut socket, 307, Some(&location)).await;
        }
        let (mut socket, _) = destination.accept().await.unwrap();
        let request = request_text(&mut socket).await;
        assert!(request.starts_with("GET /final "));
        for secret in [
            "secret",
            "private body",
            "authorization:",
            "cookie:",
            "x-custom-secret:",
        ] {
            assert!(!request.to_ascii_lowercase().contains(secret), "{request}");
        }
        respond(&mut socket, 200, None).await;
    });
    assert_eq!(
        run_http(&fixture_http_client(), &probe(target))
            .await
            .unwrap()
            .status(),
        200
    );
    server.await.unwrap();
}

#[test]
fn redirects_never_downgrade_https_even_on_the_same_host() {
    for status in [301, 302, 303, 307, 308] {
        let mut request = reqwest::Client::new()
            .get("https://example.com/path")
            .build()
            .unwrap();
        assert!(redirect_request(
            &mut request,
            Url::parse("http://example.com/next").unwrap(),
            status
        )
        .is_err());
        assert_eq!(request.url().scheme(), "https");
    }
}
