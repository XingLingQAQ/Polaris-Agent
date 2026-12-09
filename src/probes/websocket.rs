use super::{transport::text, Probe};
use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message},
    Connector,
};

pub(super) async fn check(job: &Probe) -> Result<()> {
    check_with_config(
        job,
        super::transport::tls_config(super::transport::roots(), false),
    )
    .await
}

pub(super) async fn check_with_config(
    job: &Probe,
    tls: std::sync::Arc<rustls::ClientConfig>,
) -> Result<()> {
    let mut request = job.target.as_str().into_client_request()?;
    if let Some(headers) = job.options["headers"].as_object() {
        for (name, value) in headers {
            if let Some(value) = value.as_str() {
                request
                    .headers_mut()
                    .insert(name.parse::<http::HeaderName>()?, value.parse()?);
            }
        }
    }
    let config = WebSocketConfig {
        max_message_size: Some(4 << 20),
        max_frame_size: Some(4 << 20),
        ..Default::default()
    };
    let url = url::Url::parse(&job.target)?;
    let socket = match crate::rpc::proxy::Proxy::for_url(&url)? {
        Some(proxy) => proxy.connect_tunnel(&url).await?,
        None => {
            tokio::net::TcpStream::connect((
                url.host_str()
                    .ok_or_else(|| anyhow::anyhow!("missing WebSocket host"))?
                    .trim_matches(['[', ']']),
                url.port_or_known_default()
                    .ok_or_else(|| anyhow::anyhow!("invalid WebSocket scheme"))?,
            ))
            .await?
        }
    };
    let (mut stream, _) = tokio_tungstenite::client_async_tls_with_config(
        request,
        socket,
        Some(config),
        Some(Connector::Rustls(tls)),
    )
    .await?;
    let send = text(&job.options, "send");
    if !send.is_empty() {
        stream.send(Message::Text(send.into())).await?;
    }
    let expected = text(&job.options, "expect");
    if !expected.is_empty() {
        loop {
            let message = stream
                .next()
                .await
                .ok_or_else(|| anyhow::anyhow!("WebSocket closed"))??;
            match message {
                Message::Text(_) | Message::Binary(_) => {
                    if !message
                        .into_data()
                        .windows(expected.len())
                        .any(|part| part == expected.as_bytes())
                    {
                        bail!("WebSocket response mismatch");
                    }
                    break;
                }
                Message::Ping(_) => stream.flush().await?,
                Message::Close(_) => bail!("WebSocket closed"),
                _ => {}
            }
        }
    }
    Ok(())
}
