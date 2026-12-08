use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) fn latency_target() -> DirectLatencyTarget {
    serde_json::from_value(
        json!({"id":"latency", "protocol":"tcp", "host":"127.0.0.1", "port":80,
        "target":"127.0.0.1:80", "interval_seconds":30, "timeout_ms":1000}),
    )
    .unwrap()
}

pub(crate) fn monitor_target() -> DirectMonitorProbeTarget {
    serde_json::from_value(json!({"monitor_id":"monitor", "source_version":"source-1", "type":"http", "target":"https://example.test",
        "method":"GET", "options":{}, "expected_status":"200-299", "keyword":null, "interval_sec":60, "timeout_ms":1000,
        "check_ssl":0, "check_domain":0, "check_dns":0, "warn_days":14})).unwrap()
}

fn configured() -> Shared {
    let shared = Shared::default();
    shared
        .targets
        .lock()
        .unwrap()
        .apply(
            serde_json::from_value(json!({
                "latency_targets_version":"l1", "latency_targets":[latency_target()],
                "monitor_targets_version":"m1", "monitor_targets":[monitor_target()]
            }))
            .unwrap(),
        )
        .unwrap();
    shared
}

pub(crate) async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, Value) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let n = socket.read(&mut buffer).await.unwrap();
        assert!(n > 0, "request ended early");
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let size = header
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + size {
                let value = if size > 0 {
                    serde_json::from_slice(&bytes[end + 4..end + 4 + size]).unwrap()
                } else {
                    Value::Null
                };
                return (header.lines().next().unwrap().into(), value);
            }
        }
    }
}

pub(crate) async fn respond(socket: &mut tokio::net::TcpStream, status: u16, body: Value) {
    let body = body.to_string();
    socket
        .write_all(
            format!(
                "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

#[test]
fn target_fields_round_trip_without_aliases() {
    let latency = serde_json::to_value(latency_target()).unwrap();
    assert_eq!(latency.as_object().unwrap().len(), 7);
    assert_eq!(latency["protocol"], "tcp");
    let mut icmp = latency.clone();
    icmp["protocol"] = json!("icmp");
    icmp["port"] = Value::Null;
    assert!(serde_json::from_value::<DirectLatencyTarget>(icmp)
        .unwrap()
        .port
        .is_none());
    let mut bad = latency;
    bad["protocol"] = json!("udp");
    assert!(serde_json::from_value::<DirectLatencyTarget>(bad).is_err());
    let monitor = serde_json::to_value(monitor_target()).unwrap();
    assert_eq!(monitor.as_object().unwrap().len(), 14);
    assert_eq!(monitor["type"], "http");
    assert!(monitor["options"].is_object() && monitor["keyword"].is_null());
}

#[test]
fn incremental_config_preserves_unchanged_tables_and_versions() {
    let mut targets = configured().snapshot();
    let before = targets.clone();
    assert!(!targets.apply(serde_json::from_value(json!({
        "latency_targets_version":"ignored-l", "latency_targets_unchanged":true, "latency_targets":[],
        "monitor_targets_version":"ignored-m", "monitor_targets_unchanged":true, "monitor_targets":[]
    })).unwrap()).unwrap());
    assert_eq!(targets.latency, before.latency);
    assert_eq!(targets.monitors, before.monitors);
    assert_eq!(
        targets.latency_targets_version,
        before.latency_targets_version
    );
    assert_eq!(
        targets.monitor_targets_version,
        before.monitor_targets_version
    );
    assert!(targets
        .apply(
            serde_json::from_value(json!({"latency_targets_version":"l2","latency_targets":[],
        "monitor_targets_version":"m2", "monitor_targets":[]}))
            .unwrap()
        )
        .unwrap());
    assert!(targets.latency.is_empty() && targets.monitors.is_empty());
    assert_eq!(targets.latency_targets_version.as_deref(), Some("l2"));
    assert_eq!(targets.monitor_targets_version.as_deref(), Some("m2"));
}

#[test]
fn legacy_polling_and_command_dependency_follow_negotiation() {
    for latency in [false, true] {
        for monitor in [false, true] {
            for commands in [false, true] {
                for probes in [false, true] {
                    let mut cfg = crate::config::test_config();
                    cfg.allow_commands = commands;
                    cfg.allow_probes = probes;
                    let mut targets = Targets::default();
                    targets
                        .apply(TargetUpdate {
                            latency_targets_version: latency.then(|| "l".into()),
                            monitor_targets_version: monitor.then(|| "m".into()),
                            ..Default::default()
                        })
                        .unwrap();
                    assert_eq!(
                        targets.poll_jobs(&cfg),
                        probes && (!(latency || monitor) || commands)
                    );
                    targets.apply(TargetUpdate::default()).unwrap();
                    assert_eq!(targets.poll_jobs(&cfg), probes);
                }
            }
        }
    }
}

#[test]
fn latency_success_failure_and_nonfinite_values_obey_wire_contract() {
    let success = serde_json::to_value(DirectLatencySample::measured(
        "t".into(),
        1700000000,
        Ok(0.5),
    ))
    .unwrap();
    assert_eq!(
        success,
        json!({"target_id":"t","observed_at":1700000000u64,"success":true,"latency_ms":0.5,"error":null})
    );
    for result in [
        Err(anyhow::anyhow!("失".repeat(600))),
        Err(anyhow::anyhow!("  ")),
        Ok(f64::NAN),
        Ok(f64::INFINITY),
        Ok(-1.0),
    ] {
        let sample = DirectLatencySample::measured("t".into(), 1700000000, result);
        assert!(!sample.success && sample.latency_ms.is_none());
        assert!(sample
            .error
            .as_ref()
            .is_none_or(|s| !s.trim().is_empty() && s.chars().count() <= 512));
        assert!(serde_json::to_value(sample).unwrap()["latency_ms"].is_null());
    }
}

#[test]
fn schedules_align_monitor_slots_without_replaying_or_overlapping() {
    for interval in [1, 7, 30, 60, 300, 3600] {
        for now in [1, 59, 60, 1700000000] {
            assert_eq!(monitor_slot(now, interval) % interval, 0);
            assert!(monitor_slot(now, interval) <= now);
        }
    }
    let targets = configured().snapshot();
    let mut schedule = Schedule::default();
    let idle = HashSet::new();
    assert_eq!(schedule.due(&targets, 120, &idle, 16).len(), 2);
    assert!(schedule.due(&targets, 121, &idle, 16).is_empty());
    assert_eq!(schedule.due(&targets, 150, &idle, 16).len(), 1);
    let running = HashSet::from(["latency:latency".into(), "monitor:monitor".into()]);
    assert!(schedule.due(&targets, 180, &running, 16).is_empty());
    assert_eq!(schedule.due(&targets, 180, &idle, 16).len(), 2);
    let mut long = targets;
    long.monitors[0].interval_sec = 3600;
    assert!(Schedule::default()
        .due(&long, 500, &idle, 16)
        .iter()
        .all(|w| matches!(w, Work::Latency(..))));
}

#[tokio::test]
async fn disabled_master_switch_never_executes_cached_targets_or_reports() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = crate::config::test_config();
    cfg.allow_probes = false;
    let shared = configured();
    {
        let mut targets = shared.targets.lock().unwrap();
        targets.latency[0].target = listener.local_addr().unwrap().to_string();
        targets.monitors[0].target = format!("http://{}", listener.local_addr().unwrap());
    }
    let (signals, mut rx) = mpsc::channel(4);
    run(&cfg, reqwest::Client::new(), shared, signals).await;
    assert!(rx.try_recv().is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

fn queued(kind: Kind, epoch: u64, index: usize) -> PendingSample {
    let value = match kind {
        Kind::Latency => {
            json!({"target_id":format!("t{index}"),"observed_at":now(),"success":true,"latency_ms":1.0,"error":null})
        }
        Kind::Monitor => {
            json!({"monitor_id":format!("m{index}"),"source_version":"s","scheduled_at":monitor_slot(now(),60),"observed_at":now(),"status":1,"latency_ms":1,"status_code":200,"message":""})
        }
    };
    PendingSample {
        kind,
        epoch,
        expires_at: now() + 60,
        value,
    }
}

#[test]
fn empty_and_oversized_batches_and_bad_acks_fail() {
    for count in [0, 65] {
        assert!(Batch::new(Kind::Latency, vec![json!({}); count]).is_err());
    }
    for count in [1, 64] {
        assert!(Batch::new(Kind::Monitor, vec![json!({}); count]).is_ok());
    }
    for value in [
        json!({"ok":true}),
        json!({"ok":false,"accepted":1,"duplicate":0,"rejected":0}),
        json!({"ok":true,"accepted":0,"duplicate":0,"rejected":1}),
    ] {
        assert!(validate_ack(&value, 1).is_err());
    }
    assert!(validate_ack(
        &json!({"ok":true,"accepted":0,"duplicate":1,"rejected":0}),
        1
    )
    .is_ok());
}

#[tokio::test]
async fn production_uploader_batches_both_kinds_over_http_and_websocket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    for websocket in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut socket = if websocket {
                Some(
                    tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            for kind in [Kind::Latency, Kind::Monitor] {
                for count in [64, 64, 1] {
                    let ack = json!({"ok":true,"accepted":count,"duplicate":0,"rejected":0});
                    if let Some(ws) = &mut socket {
                        let frame = ws.next().await.unwrap().unwrap();
                        let request: Value =
                            serde_json::from_str(frame.to_text().unwrap()).unwrap();
                        assert_eq!(request["jsonrpc"], "2.0");
                        assert_eq!(request["method"], kind.method());
                        assert!(request["id"].is_u64());
                        assert_eq!(
                            request["params"]["samples"].as_array().unwrap().len(),
                            count
                        );
                        let mut result = ack;
                        result["ack"] = json!(true);
                        result["ignored"] = json!(false);
                        ws.send(Message::Text(
                            json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string(),
                        ))
                        .await
                        .unwrap();
                    } else {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let (path, body) = read_request(&mut socket).await;
                        assert_eq!(
                            path,
                            format!("POST /api/public/agent{}fixture HTTP/1.1", kind.path())
                        );
                        assert_eq!(body.as_object().unwrap().len(), 1);
                        assert_eq!(body["samples"].as_array().unwrap().len(), count);
                        respond(&mut socket, 200, ack).await;
                    }
                }
            }
        });
        let mut ws = if websocket {
            Some(crate::rpc::AgentClient::connect(&cfg).await.unwrap())
        } else {
            None
        };
        let http = crate::rpc::HttpTransport::new(&cfg).unwrap();
        for kind in [Kind::Latency, Kind::Monitor] {
            let shared = configured();
            let (tx, rx) = mpsc::channel(256);
            for i in 0..129 {
                tx.send(queued(kind, shared.snapshot().epoch(kind), i))
                    .await
                    .unwrap();
            }
            drop(tx);
            let (signals, mut reports) = mpsc::channel(4);
            let uploader = tokio::spawn(upload(shared, signals, rx));
            while let Some(Signal::DirectReport(report)) = reports.recv().await {
                let batch = report.batch(true).unwrap();
                let result = if let Some(ws) = &mut ws {
                    ws.send(batch.frame()).await
                } else {
                    http.send_direct(batch).await
                };
                assert!(result.is_ok(), "{result:?}");
                report.complete(result);
            }
            uploader.await.unwrap();
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn stale_batch_invalidates_version_discards_remaining_samples_and_wakes_config() {
    let shared = configured();
    let (tx, rx) = mpsc::channel(128);
    for i in 0..65 {
        tx.send(queued(Kind::Monitor, shared.snapshot().monitor_epoch, i))
            .await
            .unwrap();
    }
    drop(tx);
    let (signals, mut reports) = mpsc::channel(4);
    let uploader = tokio::spawn(upload(shared.clone(), signals, rx));
    let Some(Signal::DirectReport(report)) = reports.recv().await else {
        panic!("missing batch")
    };
    assert_eq!(report.batch(true).unwrap().samples.len(), 64);
    report.complete(Err(MonitorTargetStale.into()));
    tokio::time::timeout(Duration::from_secs(1), shared.resync.notified())
        .await
        .unwrap();
    assert!(shared.snapshot().monitor_targets_version.is_none());
    assert!(shared.snapshot().monitors.is_empty());
    assert_eq!(
        shared.snapshot().latency_targets_version.as_deref(),
        Some("l1")
    );
    uploader.await.unwrap();
    assert!(reports.recv().await.is_none());
}

#[test]
fn http_staleness_requires_exact_kind_status_and_code() {
    assert!(stale_http(
        Kind::Monitor,
        409,
        br#"{"error":"monitor_target_stale"}"#
    ));
    assert!(!stale_http(
        Kind::Latency,
        409,
        br#"{"error":"monitor_target_stale"}"#
    ));
    assert!(!stale_http(
        Kind::Monitor,
        400,
        br#"{"error":"monitor_target_stale"}"#
    ));
    assert!(!stale_http(Kind::Monitor, 409, br#"{"error":"other"}"#));
}

#[tokio::test]
async fn http_409_and_ws_minus_32009_reach_stale_recovery() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    for websocket in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            if websocket {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(request["method"], "probe_results");
                ws.send(Message::Text(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32009,"message":"monitor_target_stale","data":{"status":409}}}).to_string())).await.unwrap();
            } else {
                let (path, _) = read_request(&mut socket).await;
                assert!(path.starts_with("POST /api/public/agent/probe-results/fixture "));
                respond(&mut socket, 409, json!({"error":"monitor_target_stale"})).await;
            }
        });
        let shared = configured();
        let (tx, rx) = mpsc::channel(1);
        tx.send(queued(Kind::Monitor, shared.snapshot().monitor_epoch, 0))
            .await
            .unwrap();
        drop(tx);
        let (signals, mut reports) = mpsc::channel(1);
        let uploader = tokio::spawn(upload(shared.clone(), signals, rx));
        let Some(Signal::DirectReport(report)) = reports.recv().await else {
            panic!("expected report")
        };
        let result = if websocket {
            crate::rpc::AgentClient::connect(&cfg)
                .await
                .unwrap()
                .send(report.batch(true).unwrap().frame())
                .await
        } else {
            crate::rpc::HttpTransport::new(&cfg)
                .unwrap()
                .send_direct(report.batch(true).unwrap())
                .await
        };
        assert!(result.as_ref().unwrap_err().is::<MonitorTargetStale>());
        report.complete(result);
        tokio::time::timeout(Duration::from_secs(1), shared.resync.notified())
            .await
            .unwrap();
        assert!(shared.snapshot().monitor_targets_version.is_none());
        uploader.await.unwrap();
        server.await.unwrap();
    }
}

#[test]
fn bounded_scheduler_does_not_starve_monitors_or_later_latency_targets() {
    let mut targets = configured().snapshot();
    targets.latency = (0..32)
        .map(|i| {
            let mut target = latency_target();
            target.id = i.to_string();
            target.interval_seconds = 1;
            target
        })
        .collect();
    targets.monitors[0].interval_sec = 1;
    let mut schedule = Schedule::default();
    let mut seen = HashSet::new();
    for now in 120..123 {
        for work in schedule.due(&targets, now, &HashSet::new(), 16) {
            seen.insert(work.key());
        }
    }
    assert_eq!(seen.len(), 33);
    assert!(seen.contains("monitor:monitor"));
}

#[tokio::test]
async fn an_unacknowledged_latency_batch_does_not_block_monitor_uploads() {
    let shared = configured();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    {
        let mut targets = shared.targets.lock().unwrap();
        targets.latency[0].target = listener.local_addr().unwrap().to_string();
        targets.monitors[0].kind = "dns".into();
        targets.monitors[0].target = "localhost".into();
        targets.monitors[0].interval_sec = 1;
    }
    let (signals, mut reports) = mpsc::channel(4);
    let runner = tokio::spawn(async move {
        run(
            &crate::config::test_config(),
            reqwest::Client::new(),
            shared,
            signals,
        )
        .await
    });
    let latency = loop {
        let Some(Signal::DirectReport(report)) =
            tokio::time::timeout(Duration::from_secs(3), reports.recv())
                .await
                .unwrap()
        else {
            panic!("missing report")
        };
        if report.batch(true).unwrap().kind == Kind::Latency {
            break report;
        }
        report.complete(Ok(()));
    };
    let Some(Signal::DirectReport(monitor)) =
        tokio::time::timeout(Duration::from_secs(3), reports.recv())
            .await
            .unwrap()
    else {
        panic!("monitor blocked by latency")
    };
    assert_eq!(monitor.batch(true).unwrap().kind, Kind::Monitor);
    monitor.complete(Ok(()));
    drop(latency);
    runner.abort();
    let _ = runner.await;
}

#[tokio::test]
async fn old_server_response_invalidates_queued_direct_reports() {
    let shared = configured();
    let (tx, rx) = mpsc::channel(1);
    tx.send(queued(Kind::Monitor, shared.snapshot().monitor_epoch, 0))
        .await
        .unwrap();
    drop(tx);
    let (signals, mut reports) = mpsc::channel(1);
    let runner = tokio::spawn(upload(shared.clone(), signals, rx));
    let Some(Signal::DirectReport(report)) = reports.recv().await else {
        panic!("missing report")
    };
    assert!(report.batch(false).is_none());
    shared
        .targets
        .lock()
        .unwrap()
        .apply(TargetUpdate::default())
        .unwrap();
    assert!(report.batch(true).is_none());
    report.complete(Err(anyhow::anyhow!("invalidated")));
    runner.abort();
    let _ = runner.await;
}
