mod grpc;
#[cfg(test)]
mod tests;

use super::transport::{self, authority, enabled, text, BoxStream};
use anyhow::{bail, ensure, Result};
use rustls::ClientConfig;
use serde_json::Value;
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

pub(super) const KINDS: &[&str] = &["redis", "postgres", "mysql", "grpc", "smtp", "imap", "mqtt"];

pub(super) fn port(kind: &str, options: &Value) -> u16 {
    match (kind, enabled(options, "tls"), enabled(options, "starttls")) {
        ("redis", _, _) => 6379,
        ("postgres", _, _) => 5432,
        ("mysql", _, _) => 3306,
        ("grpc", true, _) => 443,
        ("grpc", false, _) => 50051,
        ("smtp", true, _) => 465,
        ("smtp", false, true) => 587,
        ("smtp", _, _) => 25,
        ("imap", true, _) => 993,
        ("imap", false, _) => 143,
        ("mqtt", true, _) => 8883,
        ("mqtt", false, _) => 1883,
        _ => 0,
    }
}

pub(super) fn validate(kind: &str, o: &Value) -> Result<()> {
    let fields = match kind {
        "redis" => &["username", "password"][..],
        "postgres" => &["user", "database"],
        "mysql" => &[],
        "grpc" => &["service"],
        "smtp" | "imap" => &["starttls"],
        "mqtt" => &["clientId", "username", "password"],
        _ => bail!("monitor_type_unsupported"),
    };
    let object = o
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("middleware_options_invalid"))?;
    ensure!(o.to_string().len() <= 64000, "middleware_options_invalid");
    ensure!(
        transport::source_valid(o) && text(&o["check_source"], "type") != "worker",
        "middleware_source_unsupported"
    );
    ensure!(
        object.keys().all(|key| fields.contains(&key.as_str())
            || ["tls", "serverName", "maxLatencyMs"].contains(&key.as_str())
            || transport::METADATA_FIELDS.contains(&key.as_str())),
        "middleware_options_invalid"
    );
    for key in ["tls", "starttls"] {
        ensure!(
            o.get(key).is_none_or(Value::is_boolean),
            "middleware_{key}_invalid"
        );
    }
    ensure!(
        !(enabled(o, "tls") && enabled(o, "starttls")),
        "middleware_tls_conflict"
    );
    ensure!(
        o.get("serverName")
            .is_none_or(|v| v.as_str().is_some_and(transport::host_valid)),
        "middleware_server_name_invalid"
    );
    ensure!(
        transport::latency_valid(o),
        "middleware_max_latency_invalid"
    );
    for (key, limit, empty) in [
        ("username", 256, true),
        ("password", 4096, true),
        ("user", 256, false),
        ("database", 256, false),
        ("service", 1024, true),
        ("clientId", 128, false),
    ] {
        let error = if key == "clientId" { "client_id" } else { key };
        ensure!(
            o.get(key)
                .is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= limit
                    && (empty || !s.is_empty())
                    && !s
                        .chars()
                        .any(|c| c <= '\u{1f}' || ('\u{7f}'..='\u{9f}').contains(&c)))),
            "middleware_{error}_invalid"
        );
    }
    ensure!(
        kind != "mqtt" || text(o, "password").is_empty() || !text(o, "username").is_empty(),
        "middleware_credentials_invalid"
    );
    transport::metadata_valid(o)
}

pub(super) async fn check(kind: &str, target: &str, options: &Value) -> Result<()> {
    check_with_config(
        kind,
        target,
        options,
        transport::tls_config(transport::roots(), kind == "grpc"),
        true,
    )
    .await
}

async fn check_with_config(
    kind: &str,
    target: &str,
    o: &Value,
    config: Arc<ClientConfig>,
    public_only: bool,
) -> Result<()> {
    validate(kind, o)?;
    let (host, port) = transport::host_port(target, Some(port(kind, o)))?;
    let server_name = if text(o, "serverName").is_empty() {
        host.as_str()
    } else {
        text(o, "serverName")
    };
    let socket = if public_only {
        let addresses = transport::public_addresses(&host, port).await?;
        TcpStream::connect(addresses.as_slice()).await?
    } else {
        TcpStream::connect((host.as_str(), port)).await?
    };
    let mut stream: BoxStream = Box::new(socket);
    if enabled(o, "tls") && !matches!(kind, "postgres" | "mysql") {
        stream = transport::secure(stream, server_name, config.clone()).await?;
    }
    match kind {
        "redis" => redis(stream, o).await,
        "postgres" => postgres(stream, o, server_name, config).await,
        "mysql" => mysql(stream, o, server_name, config).await,
        "grpc" => grpc::check(stream, &authority(&host, port), o).await,
        "smtp" => smtp(stream, o, server_name, config).await,
        "imap" => imap(stream, o, server_name, config).await,
        "mqtt" => mqtt(stream, o).await,
        _ => bail!("unsupported middleware"),
    }
}

async fn line(reader: &mut BufReader<BoxStream>) -> Result<String> {
    let mut bytes = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        ensure!(!chunk.is_empty(), "incomplete line");
        let count = chunk
            .iter()
            .position(|b| *b == b'\n')
            .map_or(chunk.len(), |n| n + 1);
        ensure!(bytes.len() + count <= 4096, "line too long");
        bytes.extend_from_slice(&chunk[..count]);
        reader.consume(count);
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    ensure!(bytes.ends_with(b"\r\n"), "invalid line");
    bytes.truncate(bytes.len() - 2);
    Ok(String::from_utf8(bytes)?)
}

async fn redis(stream: BoxStream, o: &Value) -> Result<()> {
    let mut reader = BufReader::with_capacity(4096, stream);
    if !text(o, "password").is_empty() {
        let mut args = vec!["AUTH"];
        if !text(o, "username").is_empty() {
            args.push(text(o, "username"));
        }
        args.push(text(o, "password"));
        reader.get_mut().write_all(&redis_command(&args)).await?;
        ensure!(line(&mut reader).await? == "+OK", "authentication failed");
    }
    reader
        .get_mut()
        .write_all(&redis_command(&["PING"]))
        .await?;
    ensure!(line(&mut reader).await? == "+PONG", "invalid PONG");
    Ok(())
}

fn redis_command(parts: &[&str]) -> Vec<u8> {
    let mut packet = format!("*{}\r\n", parts.len());
    for part in parts {
        packet.push_str(&format!("${}\r\n{part}\r\n", part.len()));
    }
    packet.into_bytes()
}

async fn postgres(
    mut stream: BoxStream,
    o: &Value,
    name: &str,
    config: Arc<ClientConfig>,
) -> Result<()> {
    if enabled(o, "tls") {
        stream.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).await?;
        ensure!(stream.read_u8().await? == b'S', "TLS unavailable");
        stream = transport::secure(stream, name, config).await?;
    }
    let user = o.get("user").and_then(Value::as_str).unwrap_or("polaris");
    let database = o
        .get("database")
        .and_then(Value::as_str)
        .unwrap_or("postgres");
    let mut body = vec![0, 3, 0, 0];
    body.extend_from_slice(format!("user\0{user}\0database\0{database}\0\0").as_bytes());
    stream.write_u32((body.len() + 4) as u32).await?;
    stream.write_all(&body).await?;
    let tag = stream.read_u8().await?;
    let size = stream.read_u32().await?;
    ensure!((4..=65536).contains(&size), "invalid postgres packet");
    let mut body = vec![0; size as usize - 4];
    stream.read_exact(&mut body).await?;
    if tag == b'Z' && body.len() == 1 && b"ITE".contains(&body[0]) {
        return Ok(());
    }
    ensure!(
        tag == b'R' && body.len() >= 4,
        "unexpected postgres response"
    );
    let method = u32::from_be_bytes(body[..4].try_into()?);
    let valid = match method {
        0 | 3 => body.len() == 4,
        5 => body.len() == 8,
        10 if body.len() > 6 && body.ends_with(&[0, 0]) => body[4..body.len() - 2]
            .split(|b| *b == 0)
            .all(|s| !s.is_empty() && s.len() <= 128 && s.iter().all(|b| (33..=126).contains(b))),
        _ => false,
    };
    ensure!(valid, "invalid postgres authentication");
    Ok(())
}

async fn mysql(
    mut stream: BoxStream,
    o: &Value,
    name: &str,
    config: Arc<ClientConfig>,
) -> Result<()> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).await?;
    let size = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
    ensure!(
        (34..=65536).contains(&size) && header[3] == 0,
        "invalid mysql header"
    );
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await?;
    ensure!(body[0] == 10, "invalid mysql version");
    let end = body[1..]
        .iter()
        .position(|b| *b == 0)
        .map(|n| n + 1)
        .unwrap_or(0);
    ensure!(
        (2..=256).contains(&end) && body.len() >= end + 32,
        "invalid mysql greeting"
    );
    ensure!(
        body[1..end].iter().all(|b| (33..=126).contains(b))
            && body[1].is_ascii_digit()
            && body[1..end].contains(&b'.')
            && body[end + 13] == 0,
        "invalid mysql greeting"
    );
    let caps = u32::from(u16::from_le_bytes(body[end + 14..end + 16].try_into()?))
        | u32::from(u16::from_le_bytes(body[end + 19..end + 21].try_into()?)) << 16;
    ensure!(
        caps & 0x200 != 0 && body[end + 16] != 0,
        "mysql protocol 4.1 required"
    );
    ensure!(
        body[end + 22..end + 32] == [0; 10],
        "invalid mysql reserved fields"
    );
    if enabled(o, "tls") {
        ensure!(caps & 0x800 != 0, "TLS unavailable");
        let mut packet = [0; 36];
        packet[0] = 32;
        packet[3] = 1;
        packet[4..8].copy_from_slice(
            &(caps & (0x1 | 0x200 | 0x800 | 0x8000 | 0x80000) | 0x200 | 0x800).to_le_bytes(),
        );
        packet[8..12].copy_from_slice(&65536u32.to_le_bytes());
        packet[12] = body[end + 16];
        stream.write_all(&packet).await?;
        transport::secure(stream, name, config).await?;
    }
    Ok(())
}

async fn smtp_reply(reader: &mut BufReader<BoxStream>, code: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for _ in 0..100 {
        let line = line(reader).await?;
        ensure!(
            line.len() >= 4
                && line.as_bytes()[..3] == *code.as_bytes()
                && matches!(line.as_bytes()[3], b' ' | b'-'),
            "unexpected smtp reply"
        );
        lines.push(line[4..].to_owned());
        if line.as_bytes()[3] == b' ' {
            return Ok(lines);
        }
    }
    bail!("smtp reply too long")
}

async fn ehlo(reader: &mut BufReader<BoxStream>) -> Result<Vec<String>> {
    reader
        .get_mut()
        .write_all(b"EHLO polaris.invalid\r\n")
        .await?;
    smtp_reply(reader, "250").await
}

async fn smtp(stream: BoxStream, o: &Value, name: &str, config: Arc<ClientConfig>) -> Result<()> {
    let mut reader = BufReader::with_capacity(4096, stream);
    smtp_reply(&mut reader, "220").await?;
    let lines = ehlo(&mut reader).await?;
    if enabled(o, "starttls") {
        ensure!(
            lines.iter().any(|s| s.eq_ignore_ascii_case("STARTTLS")),
            "STARTTLS unavailable"
        );
        reader.get_mut().write_all(b"STARTTLS\r\n").await?;
        smtp_reply(&mut reader, "220").await?;
        ensure!(
            reader.buffer().is_empty(),
            "unexpected plaintext after STARTTLS"
        );
        reader = BufReader::with_capacity(
            4096,
            transport::secure(reader.into_inner(), name, config).await?,
        );
        ehlo(&mut reader).await?;
    }
    reader.get_mut().write_all(b"QUIT\r\n").await?;
    Ok(())
}

async fn imap_reply(reader: &mut BufReader<BoxStream>, tag: &str) -> Result<()> {
    for _ in 0..100 {
        let line = line(reader).await?;
        let parts: Vec<_> = line.split_whitespace().collect();
        ensure!(parts.len() >= 2, "invalid imap reply");
        if parts[0] == tag {
            ensure!(parts[1].eq_ignore_ascii_case("OK"), "imap command rejected");
            return Ok(());
        }
        ensure!(
            parts[0] == "*" && !parts[1].eq_ignore_ascii_case("BYE"),
            "unexpected imap reply"
        );
    }
    bail!("imap reply too long")
}

async fn imap(stream: BoxStream, o: &Value, name: &str, config: Arc<ClientConfig>) -> Result<()> {
    let mut reader = BufReader::with_capacity(4096, stream);
    let greeting = line(&mut reader).await?;
    let parts: Vec<_> = greeting.split_whitespace().collect();
    ensure!(
        parts.len() >= 2 && parts[0] == "*" && parts[1].eq_ignore_ascii_case("OK"),
        "invalid imap greeting"
    );
    if enabled(o, "starttls") {
        reader.get_mut().write_all(b"A000 STARTTLS\r\n").await?;
        imap_reply(&mut reader, "A000").await?;
        ensure!(
            reader.buffer().is_empty(),
            "unexpected plaintext after STARTTLS"
        );
        reader = BufReader::with_capacity(
            4096,
            transport::secure(reader.into_inner(), name, config).await?,
        );
    }
    reader.get_mut().write_all(b"A001 NOOP\r\n").await?;
    imap_reply(&mut reader, "A001").await?;
    reader.get_mut().write_all(b"A002 LOGOUT\r\n").await?;
    Ok(())
}

async fn mqtt(mut stream: BoxStream, o: &Value) -> Result<()> {
    let (user, password) = (text(o, "username"), text(o, "password"));
    let flags =
        2 | if user.is_empty() { 0 } else { 0x80 } | if password.is_empty() { 0 } else { 0x40 };
    let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 4, flags, 0, 10];
    let mut nonce = [0; 8];
    getrandom::getrandom(&mut nonce)
        .map_err(|_| anyhow::anyhow!("could not generate MQTT identity"))?;
    let id = if text(o, "clientId").is_empty() {
        format!("polaris{}", hex::encode(nonce))
    } else {
        text(o, "clientId").to_owned()
    };
    for value in
        std::iter::once(id.as_str()).chain([user, password].into_iter().filter(|s| !s.is_empty()))
    {
        body.extend_from_slice(&(value.len() as u16).to_be_bytes());
        body.extend_from_slice(value.as_bytes());
    }
    let mut packet = vec![0x10];
    grpc::varint(body.len() as u64, &mut packet);
    packet.extend_from_slice(&body);
    stream.write_all(&packet).await?;
    let mut reply = [0; 4];
    stream.read_exact(&mut reply).await?;
    ensure!(reply == [0x20, 2, 0, 0], "MQTT connection rejected");
    stream.write_all(&[0xe0, 0]).await?;
    Ok(())
}
