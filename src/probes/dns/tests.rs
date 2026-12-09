use super::*;
use serde_json::json;

#[tokio::test]
async fn resolver_command_is_killed_on_timeout_and_cancellation() {
    for cancel in [false, true] {
        let path = std::env::temp_dir().join(format!("polaris-dns-child-{}-{cancel}.pid", std::process::id()));
        #[cfg(windows)]
        let command = {
            let mut command = tokio::process::Command::new("powershell.exe");
            command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!("[IO.File]::WriteAllText('{}', [string]$PID); Start-Sleep -Seconds 60", path.to_string_lossy().replace('\'', "''")));
            command
        };
        #[cfg(not(windows))]
        let command = {
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg("printf '%s' $$ > \"$1\"; exec sleep 60").arg("dns-fixture").arg(&path);
            command
        };
        let task = tokio::spawn(system_command_output(command, Duration::from_secs(5)));
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&path).await {
                    if let Ok(pid) = text.trim().parse::<u32>() { break pid; }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        if cancel {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert!(task.await.unwrap().unwrap_err().to_string().contains("timed out"));
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut system = sysinfo::System::new();
            while system.refresh_process(sysinfo::Pid::from_u32(pid)) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("DNS subprocess survived cancellation");
        tokio::fs::remove_file(path).await.unwrap();
    }
}

fn answer(query: &[u8], kind: u16, data: &[u8]) -> Vec<u8> {
    let mut out = query.to_vec();
    out[2] = 0x81;
    out[3] = 0x80;
    out[7] = 1;
    out.extend_from_slice(&[0xc0, 12]);
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&[0, 1, 0, 0, 0, 60]);
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    out
}

#[test]
fn parses_all_record_types_and_rejects_bad_questions_packets_and_pointers() {
    for (kind, data, expected) in [
        (1, vec![1, 2, 3, 4], "1.2.3.4"),
        (
            28,
            "2606:4700:4700::1111"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets()
                .to_vec(),
            "2606:4700:4700::1111",
        ),
        (5, vec![0xc0, 12], "example.com."),
        (2, vec![0xc0, 12], "example.com."),
        (15, vec![0, 10, 0xc0, 12], "10 example.com."),
        (16, b"\x03one\x03two".to_vec(), "onetwo"),
    ] {
        let query = question("example.com", kind, 123).unwrap();
        let packet = answer(&query, kind, &data);
        assert_eq!(
            records(&packet, 123, "example.com", kind).unwrap(),
            [expected]
        );
        assert!(records(&packet, 124, "example.com", kind).is_err());
        assert!(records(&packet, 123, "different.com", kind).is_err());
        for n in 0..packet.len() {
            assert!(records(&packet[..n], 123, "example.com", kind).is_err());
        }
    }
    assert!(name(&[0xc0, 0], &mut 0).is_err());
    let mut packet = question("example.com", 1, 5).unwrap();
    packet[2] = 0x81;
    packet[3] = 3;
    assert_eq!(
        records(&packet, 5, "example.com", 1)
            .unwrap_err()
            .to_string(),
        "DNS response code NXDOMAIN"
    );
}

#[tokio::test]
async fn udp_queries_fall_back_to_tcp_on_truncation() {
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind(server_addr).await.unwrap();
    let server = tokio::spawn(async move {
        let mut query = [0; 512];
        let (n, peer) = udp.recv_from(&mut query).await.unwrap();
        let mut reply = query[..n].to_vec();
        reply[2] = 0x83;
        reply[3] = 0x80;
        udp.send_to(&reply, peer).await.unwrap();
        let (mut stream, _) = tcp.accept().await.unwrap();
        let n = stream.read_u16().await.unwrap() as usize;
        let mut query = vec![0; n];
        stream.read_exact(&mut query).await.unwrap();
        let reply = answer(&query, 1, &[1, 2, 3, 4]);
        stream.write_u16(reply.len() as u16).await.unwrap();
        stream.write_all(&reply).await.unwrap();
    });
    let result = check(
        &reqwest::Client::new(),
        "example.com",
        &json!({"resolver":server_addr.to_string(),"expected":"1.2.3.4"}),
    )
    .await;
    assert_eq!(result.status, 1, "{}", result.message);
    assert_eq!(result.records.unwrap(), ["1.2.3.4"]);
    server.await.unwrap();
}

#[tokio::test]
async fn udp_mismatch_empty_and_error_are_down() {
    for mode in 0..3 {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut bytes = [0; 512];
            let (n, peer) = socket.recv_from(&mut bytes).await.unwrap();
            let mut reply = answer(&bytes[..n], 1, &[1, 2, 3, 4]);
            if mode == 1 {
                reply.truncate(n);
                reply[7] = 0;
            }
            if mode == 2 {
                reply[3] = 0x83;
            }
            socket.send_to(&reply, peer).await.unwrap();
        });
        let result = check(
            &reqwest::Client::new(),
            "example.com",
            &json!({"resolver":target,"expected":"9.9.9.9"}),
        )
        .await;
        assert_eq!(result.status, 0);
        assert!(result
            .message
            .contains(["mismatch", "no A records", "NXDOMAIN"][mode]));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn doh_uses_json_queries_and_rejects_http_and_dns_errors() {
    use std::sync::Arc;
    for mode in 0..3 {
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let bytes = certificate.serialize_der().unwrap();
        let der = rustls::pki_types::CertificateDer::from(bytes.clone());
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(certificate.serialize_private_key_der())
                .unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(stream)
                .await
                .unwrap();
            let mut request = [0; 4096];
            let n = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(request.contains("name=example.com") && request.contains("type=TXT"));
            assert!(!request.contains("name=old"));
            assert!(request
                .to_ascii_lowercase()
                .contains("accept: application/dns-json"));
            let body = if mode == 2 {
                r#"{"Status":3}"#
            } else {
                r#"{"Status":0,"Answer":[{"type":1,"data":"1.1.1.1"},{"type":16,"data":"ready"}]}"#
            };
            let status = if mode == 1 { 503 } else { 200 };
            stream.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_der(&bytes).unwrap())
            .build()
            .unwrap();
        let result=check(&client,"example.com",&json!({"recordType":"TXT","resolver":format!("https://localhost:{port}/dns-query?name=old"),"expected":"ready"})).await;
        assert_eq!(
            result.status,
            if mode == 0 { 1 } else { 0 },
            "{}",
            result.message
        );
        if mode == 0 {
            assert_eq!(result.records.unwrap(), ["ready"]);
        }
        server.await.unwrap();
    }
}
