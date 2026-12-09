#[cfg(test)]
mod tests;

use super::{transport::text, Outcome};
use anyhow::{anyhow, bail, ensure, Result};
use serde_json::Value;
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};

fn record_type(name: &str) -> Result<u16> {
    Ok(match name {
        "A" => 1,
        "AAAA" => 28,
        "CNAME" => 5,
        "NS" => 2,
        "MX" => 15,
        "TXT" => 16,
        _ => bail!("invalid DNS record type"),
    })
}

pub(super) async fn check(client: &reqwest::Client, host: &str, options: &Value) -> Outcome {
    let kind = if text(options, "recordType").is_empty() {
        "A"
    } else {
        text(options, "recordType")
    };
    let mut result = Outcome {
        status: 1,
        records: Some(Vec::new()),
        ..Default::default()
    };
    match lookup(client, host, kind, text(options, "resolver")).await {
        Ok(records) => {
            let expected = text(options, "expected");
            if records.is_empty() {
                result.status = 0;
                result.message = format!("DNS response contained no {kind} records");
            } else if !expected.is_empty() && !records.iter().any(|r| r.contains(expected)) {
                result.status = 0;
                result.message = "DNS answer mismatch".into();
            } else {
                result.message = records.join(", ");
            }
            result.records = Some(records);
        }
        Err(error) => {
            result.status = 0;
            result.message = error.to_string();
        }
    }
    result
}

async fn lookup(
    client: &reqwest::Client,
    host: &str,
    kind: &str,
    resolver: &str,
) -> Result<Vec<String>> {
    let qtype = record_type(kind)?;
    if resolver.is_empty() && matches!(kind, "A" | "AAAA") {
        let addresses = tokio::net::lookup_host((host, 0)).await?;
        let mut out = Vec::new();
        for addr in addresses.filter(|addr| addr.is_ipv4() == (kind == "A")) {
            let value = addr.ip().to_string();
            if !out.contains(&value) {
                out.push(value);
            }
        }
        return Ok(out);
    }
    if resolver.starts_with("https://") {
        let mut url = url::Url::parse(resolver)?;
        let pairs: Vec<_> = url
            .query_pairs()
            .filter(|(key, _)| key != "name" && key != "type")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("name", host)
            .append_pair("type", kind);
        let response = client
            .get(url)
            .header("accept", "application/dns-json")
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status() == 200,
            "DNS resolver returned HTTP {}",
            response.status().as_u16()
        );
        let value: Value = serde_json::from_slice(&super::read_limited(response, 1 << 20).await?)?;
        let status = value["Status"]
            .as_u64()
            .ok_or_else(|| anyhow!("invalid DNS response"))?;
        ensure!(status == 0, "DNS response code {status}");
        return Ok(value["Answer"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["type"].as_u64() == Some(u64::from(qtype)))
            .filter_map(|r| r["data"].as_str().map(str::to_owned))
            .collect());
    }
    let servers = if resolver.is_empty() {
        system_servers().await?
    } else {
        tokio::net::lookup_host(resolver).await?.collect()
    };
    let mut last = anyhow!("no DNS resolver available");
    for server in servers {
        match tokio::time::timeout(Duration::from_secs(5), exchange(host, qtype, server)).await {
            Ok(Ok(records)) => return Ok(records),
            Ok(Err(error)) => last = error,
            Err(_) => last = anyhow!("DNS check timed out"),
        }
    }
    Err(last)
}

async fn system_servers() -> Result<Vec<SocketAddr>> {
    #[cfg(target_os = "windows")]
    let text = {
        let mut command = tokio::process::Command::new("powershell.exe");
        command.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-DnsClientServerAddress | ForEach-Object { $_.ServerAddresses }",
            ])
            .creation_flags(0x08000000);
        let output = system_command_output(command, Duration::from_secs(5)).await?;
        ensure!(
            output.status.success(),
            "system DNS configuration unavailable"
        );
        String::from_utf8(output.stdout)?
    };
    #[cfg(not(target_os = "windows"))]
    let text = tokio::fs::read_to_string("/etc/resolv.conf").await?
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("nameserver"))
                .then(|| fields.next())
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(text
        .lines()
        .filter_map(|line| line.trim().parse::<IpAddr>().ok())
        .map(|ip| SocketAddr::new(ip, 53))
        .collect())
}

#[cfg(any(windows, test))]
async fn system_command_output(mut command: tokio::process::Command, timeout: Duration) -> Result<std::process::Output> {
    command.kill_on_drop(true);
    tokio::time::timeout(timeout, command.output())
        .await.map_err(|_| anyhow!("system DNS configuration timed out"))?
        .map_err(Into::into)
}

fn question(host: &str, qtype: u16, id: u16) -> Result<Vec<u8>> {
    let host = host.trim_end_matches('.');
    ensure!(
        super::transport::host_valid(host) && host.parse::<IpAddr>().is_err(),
        "invalid DNS hostname"
    );
    let mut packet = vec![0; 12];
    packet[..2].copy_from_slice(&id.to_be_bytes());
    packet[2] = 1;
    packet[5] = 1;
    for label in host.split('.') {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&[0, 1]);
    Ok(packet)
}

async fn exchange(host: &str, qtype: u16, server: SocketAddr) -> Result<Vec<String>> {
    let mut nonce = [0; 2];
    getrandom::getrandom(&mut nonce).map_err(|_| anyhow!("DNS identity unavailable"))?;
    let id = u16::from_be_bytes(nonce);
    let query = question(host, qtype, id)?;
    let socket = UdpSocket::bind(if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })
    .await?;
    socket.connect(server).await?;
    socket.send(&query).await?;
    let mut response = vec![0; 65535];
    let size = loop {
        let size = socket.recv(&mut response).await?;
        if size >= 2 && response[..2] == nonce {
            break size;
        }
    };
    response.truncate(size);
    validate_header(&response, id)?;
    if response[2] & 2 != 0 {
        let mut stream = TcpStream::connect(server).await?;
        stream.write_u16(query.len() as u16).await?;
        stream.write_all(&query).await?;
        let size = stream.read_u16().await? as usize;
        ensure!(size >= 12, "invalid DNS packet");
        response.resize(size, 0);
        stream.read_exact(&mut response).await?;
    }
    records(&response, id, host, qtype)
}

fn u16_at(packet: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(
        packet
            .get(offset..offset + 2)
            .ok_or_else(|| anyhow!("invalid DNS packet"))?
            .try_into()?,
    ))
}

fn validate_header(packet: &[u8], id: u16) -> Result<()> {
    ensure!(
        packet.len() >= 12
            && u16_at(packet, 0)? == id
            && packet[2] & 0xf8 == 0x80
            && u16_at(packet, 4)? == 1,
        "invalid DNS packet"
    );
    let code = packet[3] & 15;
    let name = match code {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        _ => "UNKNOWN",
    };
    ensure!(code == 0, "DNS response code {name}");
    Ok(())
}

fn name(packet: &[u8], offset: &mut usize) -> Result<String> {
    let mut cursor = *offset;
    let mut jumped = false;
    let mut labels = Vec::new();
    let mut size = 0;
    for _ in 0..128 {
        let byte = *packet
            .get(cursor)
            .ok_or_else(|| anyhow!("invalid DNS name"))?;
        if byte & 0xc0 == 0xc0 {
            let next = usize::from(u16_at(packet, cursor)? & 0x3fff);
            ensure!(next < cursor, "invalid DNS pointer");
            if !jumped {
                *offset = cursor + 2;
                jumped = true;
            }
            cursor = next;
            continue;
        }
        ensure!(byte & 0xc0 == 0, "invalid DNS label");
        cursor += 1;
        if byte == 0 {
            if !jumped {
                *offset = cursor;
            }
            return Ok(format!("{}.", labels.join(".")));
        }
        let label = packet
            .get(cursor..cursor + usize::from(byte))
            .ok_or_else(|| anyhow!("invalid DNS name"))?;
        size += label.len() + 1;
        ensure!(size <= 254, "DNS name too long");
        labels.push(String::from_utf8(label.to_vec())?);
        cursor += label.len();
    }
    bail!("invalid DNS name")
}

fn records(packet: &[u8], id: u16, host: &str, qtype: u16) -> Result<Vec<String>> {
    validate_header(packet, id)?;
    ensure!(packet[2] & 2 == 0, "truncated DNS response");
    let mut offset = 12;
    let question = name(packet, &mut offset)?;
    ensure!(
        question
            .trim_end_matches('.')
            .eq_ignore_ascii_case(host.trim_end_matches('.'))
            && u16_at(packet, offset)? == qtype
            && u16_at(packet, offset + 2)? == 1,
        "DNS question mismatch"
    );
    offset += 4;
    let mut out = Vec::new();
    for _ in 0..u16_at(packet, 6)? {
        name(packet, &mut offset)?;
        let kind = u16_at(packet, offset)?;
        let class = u16_at(packet, offset + 2)?;
        let len = usize::from(u16_at(packet, offset + 8)?);
        offset += 10;
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= packet.len())
            .ok_or_else(|| anyhow!("invalid DNS record"))?;
        if kind == qtype && class == 1 {
            let data = &packet[offset..end];
            let value = match kind {
                1 => {
                    ensure!(len == 4, "invalid A record");
                    std::net::Ipv4Addr::from(<[u8; 4]>::try_from(data)?).to_string()
                }
                28 => {
                    ensure!(len == 16, "invalid AAAA record");
                    std::net::Ipv6Addr::from(<[u8; 16]>::try_from(data)?).to_string()
                }
                2 | 5 | 15 => {
                    let mut cursor = offset;
                    let priority = if kind == 15 {
                        let n = u16_at(packet, cursor)?;
                        cursor += 2;
                        Some(n)
                    } else {
                        None
                    };
                    let name = name(packet, &mut cursor)?;
                    ensure!(cursor == end, "invalid DNS record");
                    priority.map_or(name.clone(), |p| format!("{p} {name}"))
                }
                16 => {
                    let mut cursor = offset;
                    let mut value = Vec::new();
                    while cursor < end {
                        let n = usize::from(packet[cursor]);
                        cursor += 1;
                        ensure!(cursor + n <= end, "invalid TXT record");
                        value.extend_from_slice(&packet[cursor..cursor + n]);
                        cursor += n;
                    }
                    String::from_utf8_lossy(&value).into_owned()
                }
                _ => unreachable!(),
            };
            out.push(value);
        }
        offset = end;
    }
    Ok(out)
}
