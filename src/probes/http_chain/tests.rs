use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

async fn read_request(stream: &mut TcpStream) -> (String, String) {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 2048];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(split) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..split]).into_owned();
            let len = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= split + 4 + len {
                return (
                    headers,
                    String::from_utf8_lossy(&bytes[split + 4..split + 4 + len]).into_owned(),
                );
            }
        }
    }
}

async fn fixture(responses: Vec<String>) -> (String, JoinHandle<Vec<(String, String)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests.push(read_request(&mut socket).await);
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (url, server)
}

fn response(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn run(options: &Value) -> Outcome {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    run_with_client(
        &client,
        options,
        Instant::now() + Duration::from_secs(3),
        false,
    )
    .await
}

#[tokio::test]
async fn extracts_json_headers_and_interpolates_url_headers_body_with_redacted_steps() {
    let (url, server) = fixture(vec![
        response(
            200,
            "X-Session: sess-123\r\n",
            r#"{"data":{"token":"secret-456","items":[9]}}"#,
        ),
        response(201, "", "ready"),
        response(204, "", ""),
    ])
    .await;
    let options = json!({"steps":[
        {"method":"GET","url":format!("{url}/login"),"name":"secret-456","extract":[{"name":"token","source":"json","path":"data.token","secret":true},{"name":"session","source":"header","path":"x-session"},{"name":"id","source":"json","path":"data.items.0"}]},
        {"method":"POST","url":format!("{url}/users/{{{{id}}}}"),"headers":{"Authorization":"Bearer {{token}}","X-Session":"{{session}}"},"body":"{\"token\":\"{{token}}\"}","expected_status":201,"keyword":"ready"},
        {"method":"HEAD","url":format!("{url}/done"),"expected_status":"2xx"}
    ]});
    let result = run(&options).await;
    assert_eq!(result.status, 1, "{}", result.message);
    assert_eq!(result.status_code, 204);
    let steps = serde_json::to_value(result.steps.unwrap()).unwrap();
    assert_eq!(steps[0]["name"], "[REDACTED]");
    assert_eq!(steps[0]["index"], 1);
    assert_eq!(steps[1]["statusCode"], 201);
    assert_eq!(steps[2]["ok"], true);
    assert!(steps[2]["latencyMs"].is_number());
    let requests = server.await.unwrap();
    assert!(requests[1].0.contains("POST /users/9 "));
    assert!(requests[1]
        .0
        .to_lowercase()
        .contains("authorization: bearer secret-456"));
    assert_eq!(requests[1].1, r#"{"token":"secret-456"}"#);
}

#[tokio::test]
async fn failures_stop_the_chain_and_keep_status_and_step_details() {
    for (status, body, rule, message) in [
        (503, "", json!({}), "unexpected HTTP status 503"),
        (
            200,
            "wrong",
            json!({"keyword":"ready"}),
            "response keyword missing",
        ),
        (
            200,
            "bad-json",
            json!({"extract":[{"name":"x","source":"json","path":"x"}]}),
            "response is not JSON",
        ),
        (
            200,
            "{}",
            json!({"extract":[{"name":"x","source":"json","path":"x"}]}),
            "variable extraction failed",
        ),
    ] {
        let (url, server) = fixture(vec![response(status, "", body)]).await;
        let mut step = json!({"method":"GET","url":url});
        step.as_object_mut()
            .unwrap()
            .extend(rule.as_object().unwrap().clone());
        let result = run(&json!({"steps":[step,{"method":"GET","url":url}]})).await;
        assert_eq!(result.status, 0);
        assert_eq!(result.status_code, status);
        assert_eq!(result.message, format!("step 1: {message}"));
        let steps = result.steps.unwrap();
        assert_eq!(steps.len(), 1);
        assert!(!steps[0].ok);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn per_step_and_total_deadlines_keep_partial_results() {
    for total in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            stream
                .write_all(response(200, "", "{}").as_bytes())
                .await
                .unwrap();
            drop(stream);
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let result = run_with_client(&client, &json!({"stepTimeoutMs":if total {1000} else {100},"steps":[{"method":"GET","url":url},{"method":"GET","url":url}]}), Instant::now()+Duration::from_millis(if total { 100 } else { 2000 }), false).await;
        assert_eq!(result.status, 0);
        assert_eq!(result.message, "step 2: request timed out");
        assert_eq!(result.steps.as_ref().unwrap().len(), 2);
        assert!(result.steps.unwrap()[0].ok);
        server.abort();
    }
}

#[tokio::test]
async fn redirect_budget_and_cross_origin_credentials_are_enforced() {
    let (url, server) = fixture(
        (0..4)
            .map(|_| response(302, "Location: /again\r\n", ""))
            .collect(),
    )
    .await;
    let result =
        run(&json!({"steps":[{"method":"GET","url":url},{"method":"GET","url":url}]})).await;
    assert_eq!(result.message, "step 1: request failed");
    assert_eq!(server.await.unwrap().len(), 4);
    let (next, next_server) = fixture(vec![response(200, "", ""), response(200, "", "")]).await;
    let (url, server) = fixture(vec![response(
        302,
        &format!("Location: {next}/redirect\r\n"),
        "",
    )])
    .await;
    let result = run(&json!({"steps":[{"method":"GET","url":url,"headers":{"Authorization":"Bearer token","X-Secret":"secret","Accept":"application/json"}},{"method":"GET","url":next}]})).await;
    assert_eq!(result.status, 1);
    server.await.unwrap();
    let requests = next_server.await.unwrap();
    let headers = requests[0].0.to_lowercase();
    assert!(!headers.contains("authorization") && !headers.contains("x-secret"));
    assert!(headers.contains("accept: application/json"));
}

#[tokio::test]
async fn values_are_fresh_each_round_and_large_responses_fail() {
    let (url, server) = fixture(vec![
        response(200, "", r#"{"token":"fresh"}"#),
        response(200, "", ""),
        response(200, "", "{}"),
    ])
    .await;
    let options = json!({"steps":[{"method":"GET","url":url,"extract":[{"name":"token","source":"json","path":"token"}]},{"method":"GET","url":format!("{url}/{{{{token}}}}")}]});
    assert_eq!(run(&options).await.status, 1);
    let second = run(&options).await;
    assert_eq!(second.status, 0);
    assert_eq!(second.steps.unwrap().len(), 1);
    server.await.unwrap();
    let (url, server) = fixture(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 1048577\r\n\r\n".into()
    ])
    .await;
    assert_eq!(
        run(&json!({"steps":[{"method":"GET","url":url},{"method":"GET","url":url}]}))
            .await
            .message,
        "step 1: response body too large"
    );
    server.await.unwrap();
}

#[test]
fn redaction_covers_encoded_json_authorization_cookies_and_overlapping_values() {
    let mut r = ChainRedactor::default();
    r.add("a/b\"c");
    r.header("Authorization", "Bearer abcdef");
    r.header("Set-Cookie", "sid=abcdef; Path=/; other=\"foo\"");
    r.add("abc");
    for value in [
        "a/b\"c",
        "a%2Fb%22c",
        "a/b\\\"c",
        "Bearer abcdef",
        "abcdef",
        "foo",
    ] {
        assert!(!r.redact(value).contains(value), "{value}");
    }
    assert_eq!(r.redact("abcdef abc"), "[REDACTED] [REDACTED]");
}

#[test]
fn validates_templates_paths_statuses_headers_and_limits() {
    let valid = json!({"steps":[{"method":"GET","url":"https://example.com","extract":[{"name":"x","source":"json","path":"items.0.id"}]},{"method":"GET","url":"https://example.com/{{x}}"}]});
    assert!(config::validate(&valid).is_ok());
    for (key, value) in [
        ("method", json!("OPTIONS")),
        ("headers", json!({"Host":"x"})),
        ("headers", json!({"x":"one","X":"two"})),
        ("body", json!("body")),
        ("url", json!("https://example.com/{{unknown}}")),
        ("expected_status", json!("600")),
        ("name", json!(" name")),
    ] {
        let mut o = valid.clone();
        o["steps"][0][key] = value;
        assert!(config::validate(&o).is_err(), "{key}");
    }
    for path in ["items[0]", "__proto__.x", "items.01", "", "items..id"] {
        assert!(config::extract_json(&json!({}), path).is_none());
    }
    assert_eq!(
        config::extract_json(&json!({"a":[true,1.0]}), "a.1"),
        Some("1".into())
    );
    assert!(config::extract_json(&json!({"x":9007199254740992u64}), "x").is_none());
    for url in [
        "http://127.1",
        "http://user@host",
        "http://example.com/%zz",
        "http://example.com/#x",
        "http://example.com:0",
        "http://2130706433",
    ] {
        assert!(config::chain_url(url).is_err(), "{url}");
    }
    assert_eq!(
        config::interpolate("{{x}}", &HashMap::from([("x".into(), "{{y}}".into())])).unwrap(),
        "{{y}}"
    );
}

#[tokio::test]
async fn chain_warns_for_total_latency_and_serializes_step_fields() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            stream
                .write_all(response(200, "", "").as_bytes())
                .await
                .unwrap();
        }
    });
    let result = run(
        &json!({"maxLatencyMs":1,"steps":[{"method":"GET","url":url},{"method":"GET","url":url}]}),
    )
    .await;
    assert_eq!(result.status, 2);
    assert_eq!(result.message, "response exceeded latency threshold");
    assert!(result.latency_ms.unwrap() >= 30);
    let steps = serde_json::to_value(result.steps).unwrap();
    let keys = steps[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from(["index", "name", "ok", "statusCode", "latencyMs", "message"])
    );
    server.await.unwrap();
}

#[tokio::test]
async fn production_chain_blocks_private_and_reserved_destinations() {
    for target in [
        "http://127.0.0.1",
        "http://[::1]",
        "http://198.18.0.1",
        "http://[::ffff:8.8.8.8]",
        "http://host.internal",
    ] {
        let result = super::run(
            &json!({"steps":[{"method":"GET","url":target},{"method":"GET","url":target}]}),
            Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert_eq!(result.status, 0);
        assert_eq!(result.message, "step 1: destination blocked", "{target}");
    }
}

#[tokio::test]
async fn three_redirects_are_allowed_and_cross_origin_body_is_rejected() {
    let (url, server) = fixture(vec![
        response(302, "Location: /2\r\n", ""),
        response(302, "Location: /3\r\n", ""),
        response(302, "Location: /4\r\n", ""),
        response(200, "", ""),
        response(200, "", ""),
    ])
    .await;
    assert_eq!(
        run(&json!({"steps":[{"method":"GET","url":url},{"method":"GET","url":url}]}))
            .await
            .status,
        1
    );
    server.await.unwrap();
    let (url, server) = fixture(vec![response(
        307,
        "Location: http://elsewhere.example.com/\r\n",
        "",
    )])
    .await;
    let result = run(&json!({"steps":[{"method":"POST","url":url,"body":"sensitive"},{"method":"GET","url":url}]})).await;
    assert_eq!(result.message, "step 1: request failed");
    server.await.unwrap();
}
