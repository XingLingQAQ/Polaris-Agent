use super::*;
use bytes::Bytes;

pub(super) fn varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (n & 127) as u8;
        n >>= 7;
        out.push(byte | if n > 0 { 128 } else { 0 });
        if n == 0 {
            break;
        }
    }
}

fn read_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..70).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

fn serving(mut body: &[u8]) -> bool {
    let mut found = false;
    while !body.is_empty() {
        let Some(key) = read_varint(&mut body) else {
            return false;
        };
        if key >> 3 == 0 || key >> 3 > 0x1fffffff || key >> 3 == 1 && key & 7 != 0 {
            return false;
        }
        let size = match key & 7 {
            0 => {
                let Some(value) = read_varint(&mut body) else {
                    return false;
                };
                if key >> 3 == 1 {
                    if found || value != 1 {
                        return false;
                    }
                    found = true;
                }
                0
            }
            1 => 8,
            2 => match read_varint(&mut body).and_then(|n| usize::try_from(n).ok()) {
                Some(n) => n,
                None => return false,
            },
            5 => 4,
            _ => return false,
        };
        let Some(rest) = body.get(size..) else {
            return false;
        };
        body = rest;
    }
    found
}

pub(super) async fn check(stream: BoxStream, target: &str, o: &Value) -> Result<()> {
    let (mut client, connection) = h2::client::handshake(stream).await?;
    let exchange = async {
        let service = text(o, "service");
        let mut body = Vec::new();
        if !service.is_empty() {
            body.push(10);
            varint(service.len() as u64, &mut body);
            body.extend_from_slice(service.as_bytes());
        }
        let mut frame = vec![0];
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        let scheme = if enabled(o, "tls") { "https" } else { "http" };
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("{scheme}://{target}/grpc.health.v1.Health/Check"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(())?;
        let (response, mut send) = client.send_request(request, false)?;
        send.send_data(Bytes::from(frame), true)?;
        let response = response.await?;
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        ensure!(
            response.status() == 200
                && (content_type == "application/grpc"
                    || content_type.starts_with("application/grpc+")
                    || content_type.starts_with("application/grpc;")),
            "invalid gRPC response"
        );
        let headers = response
            .headers()
            .get_all("grpc-status")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut body = response.into_body();
        let mut data = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk?;
            ensure!(data.len() + chunk.len() <= 65536, "gRPC response too large");
            data.extend_from_slice(&chunk);
            body.flow_control().release_capacity(chunk.len())?;
        }
        let trailers = body.trailers().await?.unwrap_or_default();
        let trailers = trailers
            .get_all("grpc-status")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        ensure!(
            headers.is_empty() || trailers.is_empty(),
            "ambiguous gRPC status"
        );
        let statuses = if trailers.is_empty() {
            headers
        } else {
            trailers
        };
        ensure!(
            statuses.len() == 1
                && statuses[0] == "0"
                && data.len() >= 5
                && data[0] == 0
                && u32::from_be_bytes(data[1..5].try_into()?) as usize == data.len() - 5
                && serving(&data[5..]),
            "gRPC health not serving"
        );
        Ok(())
    };
    // 同一 future 驱动连接，超时取消时不留下后台任务。 / Drive the connection in scope so cancellation leaves no background task.
    tokio::pin!(exchange, connection);
    tokio::select! {
        result = &mut exchange => result,
        result = &mut connection => { result?; exchange.await },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn health_protobuf_rejects_duplicate_unknown_and_malformed_status() {
        for body in [
            vec![8, 1],
            vec![18, 2, 1, 2, 8, 1],
            vec![8, 1, 29, 0, 0, 0, 0],
        ] {
            assert!(serving(&body));
        }
        for body in [
            vec![],
            vec![8, 0],
            vec![8, 2],
            vec![8, 1, 8, 1],
            vec![10, 1, 1],
            vec![8, 1, 18, 255],
            vec![0, 1],
        ] {
            assert!(!serving(&body));
        }
    }
}
