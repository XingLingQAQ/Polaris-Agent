use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) fn latency_target() -> DirectLatencyTarget {
    serde_json::from_value(
        json!({"id":"latency", "target_version":"0123456789abcdef", "protocol":"tcp", "host":"127.0.0.1", "port":80,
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
fn stale_replies_are_generation_scoped_and_idempotent() {
    let shared = configured();
    let old = shared.snapshot().monitor_epoch;
    let mut target = monitor_target();
    target.source_version = "source-2".into();
    shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
        "monitor_targets_version":"m2", "monitor_targets":[target],
        "latency_targets_version":"l1", "latency_targets_unchanged":true
    })).unwrap()).unwrap();
    assert!(!shared.invalidate_monitors(old));
    let current = shared.snapshot().monitor_epoch;
    assert_eq!(shared.snapshot().monitor_targets_version.as_deref(), Some("m2"));
    assert!(shared.invalidate_monitors(current));
    assert!(!shared.invalidate_monitors(current));
    assert_eq!(shared.snapshot().monitor_epoch, current + 1);
}

#[test]
fn changing_one_target_preserves_other_results_and_slots() {
    for kind in [Kind::Latency, Kind::Monitor] {
        let shared = configured();
        let before = shared.snapshot();
        let sample = queued(kind, before.generation(kind, if kind == Kind::Latency { "latency" } else { "monitor" }).unwrap(), 0);
        let mut schedule = Schedule::default();
        schedule.due(&before, 120, &HashSet::new(), 16);
        let mut latency = latency_target();
        latency.id = "other-latency".into();
        let mut monitor = monitor_target();
        monitor.monitor_id = "other-monitor".into();
        shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
            "latency_targets_version":"l2", "latency_targets":[latency_target(),latency],
            "monitor_targets_version":"m2", "monitor_targets":[monitor_target(),monitor]
        })).unwrap()).unwrap();
        let after = shared.snapshot();
        assert!(after.sample_current(&sample));
        let due = schedule.due(&after, 121, &HashSet::new(), 16);
        assert_eq!(due.len(), 2);
        assert!(due.iter().all(|work| work.key().contains("other-")));
    }
}

#[tokio::test]
async fn late_409_does_not_clear_a_new_configuration() {
    for kind in [Kind::Latency, Kind::Monitor] {
        let shared = configured();
        let (tx, rx) = mpsc::channel(1);
        tx.send(queued(kind, shared.snapshot().epoch(kind), 0)).await.unwrap();
        drop(tx);
        let (signals, mut reports) = mpsc::channel(1);
        let uploader = tokio::spawn(upload(shared.clone(), signals, rx));
        let Some(Signal::DirectReport(report)) = reports.recv().await else { panic!("missing report"); };
        let mut monitor = monitor_target();
        monitor.source_version = "new-source".into();
        let mut latency = latency_target();
        latency.target_version = "fedcba9876543210".into();
        shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
            "monitor_targets_version":"new", "monitor_targets":[monitor],
            "latency_targets_version":"new", "latency_targets":[latency]
        })).unwrap()).unwrap();
        report.complete(Err(stale_error(kind)));
        uploader.await.unwrap();
        let targets = shared.snapshot();
        assert_eq!(targets.monitor_targets_version.as_deref(), Some("new"));
        assert_eq!(targets.latency_targets_version.as_deref(), Some("new"));
        assert_eq!(targets.latency[0].target_version, "fedcba9876543210");
    }
}

#[tokio::test]
async fn changed_targets_cancel_hour_long_probes_and_release_connections() {
    for runtime_change in [false, true] {
    let shared = configured();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = monitor_target();
    target.kind = "tcp".into();
    target.target = listener.local_addr().unwrap().to_string();
    target.timeout_ms = 3_600_000;
    target.interval_sec = 1;
    target.options.insert("expect".into(), json!("never"));
    shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
        "monitor_targets_version":"slow", "monitor_targets":[target]
    })).unwrap()).unwrap();
    let (latency, _latency_rx) = mpsc::channel(1);
    let (monitor, _monitor_rx) = mpsc::channel(1);
    let runner = tokio::spawn(schedule(reqwest::Client::new(), shared.clone(), [latency, monitor]));
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await.unwrap().unwrap();
    if runtime_change {
        shared.targets.lock().unwrap().execution_epoch += 1;
    } else {
        shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
            "monitor_targets_version":"empty", "monitor_targets":[]
        })).unwrap()).unwrap();
    }
    let mut byte = [0];
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await.unwrap().unwrap(), 0);
    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn direct_batches_obey_count_and_serialized_byte_limits() {
    let shared = configured();
    let (tx, rx) = mpsc::channel(128);
    for index in 0..70 {
        let mut sample = queued(Kind::Monitor, shared.snapshot().monitor_epoch, index);
        sample.value["records"] = json!(["引号\"".repeat(20_000)]);
        tx.send(sample).await.unwrap();
    }
    let mut oversize = queued(Kind::Monitor, shared.snapshot().monitor_epoch, 0);
    oversize.value["records"] = json!(["x".repeat(MAX_BATCH_BYTES)]);
    assert!(Batch::new(Kind::Monitor, vec![oversize.value.clone()]).is_err());
    tx.send(oversize).await.unwrap();
    drop(tx);
    let (signals, mut reports) = mpsc::channel(4);
    let uploader = tokio::spawn(upload(shared, signals, rx));
    let mut total = 0;
    let mut batches = 0;
    while let Some(Signal::DirectReport(report)) = reports.recv().await {
        let batch = report.batch(true).unwrap();
        assert!(batch.samples.len() <= MAX_SAMPLES);
        assert!(serde_json::to_vec(&batch.frame()).unwrap().len() <= MAX_BATCH_BYTES);
        assert!(serde_json::to_vec(&batch.params()).unwrap().len() <= MAX_BATCH_BYTES);
        total += batch.samples.len();
        batches += 1;
        report.complete(Ok(()));
    }
    uploader.await.unwrap();
    assert_eq!(total, 70);
    assert!(batches > 2);
}

#[test]
fn latency_target_version_is_required_and_strictly_lowercase_hex() {
    let target = serde_json::to_value(latency_target()).unwrap();
    let mut missing = target.clone();
    missing.as_object_mut().unwrap().remove("target_version");
    for alias in [None, Some("targetVersion"), Some("source_version")] {
        let mut value = missing.clone();
        if let Some(alias) = alias {
            value[alias] = json!("0123456789abcdef");
        }
        let error = serde_json::from_value::<DirectLatencyTarget>(value).unwrap_err();
        assert!(error.to_string().contains("missing field `target_version`"));
    }
    for invalid in [
        Value::Null,
        json!(1234567890123456u64),
        json!(true),
        json!([]),
        json!({}),
        json!(""),
        json!("0123456789abcde"),
        json!("0123456789abcdef0"),
        json!("0123456789ABCDEF"),
        json!("0123456789abcdeg"),
        json!(" 123456789abcdef"),
        json!("0123456789abcdef\n"),
        json!("é123456789abcde"),
    ] {
        let mut value = target.clone();
        value["target_version"] = invalid.clone();
        assert!(
            serde_json::from_value::<DirectLatencyTarget>(value.clone()).is_err(),
            "accepted invalid target_version: {invalid}"
        );
        assert!(serde_json::from_value::<TargetUpdate>(json!({
            "latency_targets_version":"l1", "latency_targets":[value]
        })).is_err());
    }
    for version in ["0000000000000000", "ffffffffffffffff", "0123456789abcdef"] {
        let mut value = target.clone();
        value["target_version"] = json!(version);
        assert_eq!(
            serde_json::from_value::<DirectLatencyTarget>(value).unwrap().target_version,
            version
        );
    }
}

#[tokio::test]
async fn latency_version_change_reschedules_and_only_uploads_current_samples() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let shared = configured();
    {
        let mut targets = shared.targets.lock().unwrap();
        targets.latency[0].port = Some(listener.local_addr().unwrap().port());
        targets.latency[0].target = listener.local_addr().unwrap().to_string();
    }
    let before = shared.snapshot();
    let mut schedule = Schedule::default();
    let old_work = schedule.due(&before, 120, &HashSet::new(), 16)
        .into_iter().find(|work| matches!(work, Work::Latency(..))).unwrap();
    let client = reqwest::Client::new();
    let old_sample = old_work.clone().execute(&client).await.unwrap();
    assert_eq!(old_sample.value["target_version"], "0123456789abcdef");
    assert_eq!(old_sample.value["success"], true);
    let (receipt, _completion) = oneshot::channel();
    let old_report = Report {
        batch: Batch::new(Kind::Latency, vec![old_sample.value.clone()]).unwrap(),
        samples: vec![old_sample.clone()],
        shared: shared.clone(),
        receipt,
    };
    assert!(old_report.batch(true).is_some());
    assert!(schedule.due(&before, 121, &HashSet::new(), 16).is_empty());

    let mut target = before.latency[0].clone();
    target.target_version = "fedcba9876543210".into();
    assert!(shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
        "latency_targets_version":"l2", "latency_targets":[target],
        "monitor_targets_version":"m1", "monitor_targets_unchanged":true
    })).unwrap()).unwrap());
    let after = shared.snapshot();
    assert_eq!(after.latency_epoch, before.latency_epoch + 1);
    assert_eq!(after.monitor_epoch, before.monitor_epoch);
    assert!(!old_work.current(&after));
    assert!(!after.sample_current(&old_sample));
    assert!(old_report.batch(true).is_none());

    let late_sample = old_work.execute(&client).await.unwrap();
    assert_eq!(late_sample.value["target_version"], "0123456789abcdef");
    assert!(!after.sample_current(&late_sample));
    let mut due = schedule.due(&after, 121, &HashSet::new(), 16);
    assert_eq!(due.len(), 1);
    let work = due.pop().unwrap();
    assert!(matches!(&work, Work::Latency(target, _) if target.target_version == "fedcba9876543210"));
    assert!(work.current(&after));
    let sample = work.execute(&client).await.unwrap();
    assert_eq!(sample.value["target_version"], "fedcba9876543210");
    assert_eq!(sample.value["success"], true);
    assert!(after.sample_current(&sample));
    assert!(schedule.due(&after, 122, &HashSet::new(), 16).is_empty());

    let (tx, rx) = mpsc::channel(4);
    for pending in [old_sample, late_sample, sample] {
        tx.send(pending).await.unwrap();
    }
    drop(tx);
    let (signals, mut reports) = mpsc::channel(1);
    let uploader = tokio::spawn(upload(shared, signals, rx));
    let Some(Signal::DirectReport(report)) = reports.recv().await else {
        panic!("missing current sample")
    };
    let batch = report.batch(true).unwrap();
    assert_eq!(batch.samples.len(), 1);
    assert_eq!(batch.params()["samples"][0]["target_version"], "fedcba9876543210");
    let frame = serde_json::to_value(batch.frame()).unwrap();
    assert_eq!(frame["params"]["samples"][0]["target_version"], "fedcba9876543210");
    report.complete(Ok(()));
    uploader.await.unwrap();
    assert!(reports.recv().await.is_none());
}

#[test]
fn latency_stale_replies_are_generation_scoped_and_idempotent() {
    let shared = configured();
    let before = shared.snapshot();
    let mut target = latency_target();
    target.target_version = "fedcba9876543210".into();
    shared.targets.lock().unwrap().apply(serde_json::from_value(json!({
        "latency_targets_version":"l2", "latency_targets":[target],
        "monitor_targets_version":"m1", "monitor_targets_unchanged":true
    })).unwrap()).unwrap();
    assert!(!shared.invalidate_latency(before.latency_epoch));
    let current = shared.snapshot();
    assert_eq!(current.latency_targets_version.as_deref(), Some("l2"));
    assert!(shared.invalidate_latency(current.latency_epoch));
    assert!(!shared.invalidate_latency(current.latency_epoch));
    let after = shared.snapshot();
    assert_eq!(after.latency_epoch, current.latency_epoch + 1);
    assert!(after.latency_generations.is_empty());
    assert!(after.latency.is_empty());
    assert!(after.latency_targets_version.is_none());
    assert_eq!(after.monitors, before.monitors);
    assert_eq!(after.monitor_epoch, before.monitor_epoch);
}

#[test]
fn target_fields_round_trip_without_aliases() {
    let latency = serde_json::to_value(latency_target()).unwrap();
    assert_eq!(latency.as_object().unwrap().len(), 8);
    assert_eq!(latency["target_version"], "0123456789abcdef");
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
                        commands || (probes && !(latency || monitor))
                    );
                    targets.apply(TargetUpdate::default()).unwrap();
                    assert_eq!(targets.poll_jobs(&cfg), probes || commands);
                }
            }
        }
    }
}

#[test]
fn latency_success_failure_and_nonfinite_values_obey_wire_contract() {
    let success = serde_json::to_value(DirectLatencySample::measured(
        "t".into(),
        "0123456789abcdef".into(),
        1700000000,
        Ok(0.5),
    ))
    .unwrap();
    assert_eq!(
        success,
        json!({"target_id":"t","target_version":"0123456789abcdef","observed_at":1700000000u64,"success":true,"latency_ms":0.5,"error":null})
    );
    for result in [
        Err(anyhow::anyhow!("失".repeat(600))),
        Err(anyhow::anyhow!("  ")),
        Ok(f64::NAN),
        Ok(f64::INFINITY),
        Ok(-1.0),
    ] {
        let sample = DirectLatencySample::measured(
            "t".into(),
            "fedcba9876543210".into(),
            1700000000,
            result,
        );
        assert!(!sample.success && sample.latency_ms.is_none());
        assert!(sample
            .error
            .as_ref()
            .is_none_or(|s| !s.trim().is_empty() && s.chars().count() <= 512));
        let value = serde_json::to_value(sample).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 6);
        assert_eq!(value["target_version"], "fedcba9876543210");
        assert!(value["latency_ms"].is_null());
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

fn queued(kind: Kind, epoch: u64, _index: usize) -> PendingSample {
    let value = match kind {
        Kind::Latency => {
            json!({"target_id":"latency","target_version":"0123456789abcdef","observed_at":now(),"success":true,"latency_ms":1.0,"error":null})
        }
        Kind::Monitor => {
            json!({"monitor_id":"monitor","source_version":"s","scheduled_at":monitor_slot(now(),60),"observed_at":now(),"status":1,"latency_ms":1,"status_code":200,"message":""})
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
                        if kind == Kind::Latency {
                            for sample in request["params"]["samples"].as_array().unwrap() {
                                assert_eq!(sample["target_version"], "0123456789abcdef");
                                assert_eq!(sample.as_object().unwrap().len(), 6);
                            }
                        }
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
                        if kind == Kind::Latency {
                            for sample in body["samples"].as_array().unwrap() {
                                assert_eq!(sample["target_version"], "0123456789abcdef");
                                assert_eq!(sample.as_object().unwrap().len(), 6);
                            }
                        }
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

fn stale_error(kind: Kind) -> anyhow::Error {
    match kind {
        Kind::Latency => LatencyTargetStale.into(),
        Kind::Monitor => MonitorTargetStale.into(),
    }
}

#[tokio::test]
async fn stale_batch_invalidates_version_discards_remaining_samples_and_wakes_config() {
    for kind in [Kind::Latency, Kind::Monitor] {
        let shared = configured();
        let (tx, rx) = mpsc::channel(128);
        for i in 0..65 {
            tx.send(queued(kind, shared.snapshot().epoch(kind), i))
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
        report.complete(Err(stale_error(kind)));
        tokio::time::timeout(Duration::from_secs(1), shared.resync.notified())
            .await
            .unwrap();
        let targets = shared.snapshot();
        match kind {
            Kind::Latency => {
                assert!(targets.latency_targets_version.is_none());
                assert!(targets.latency.is_empty());
                assert_eq!(targets.monitor_targets_version.as_deref(), Some("m1"));
                assert_eq!(targets.monitors, vec![monitor_target()]);
            }
            Kind::Monitor => {
                assert!(targets.monitor_targets_version.is_none());
                assert!(targets.monitors.is_empty());
                assert_eq!(targets.latency_targets_version.as_deref(), Some("l1"));
                assert_eq!(targets.latency, vec![latency_target()]);
            }
        }
        uploader.await.unwrap();
        assert!(reports.recv().await.is_none());
    }
}

#[test]
fn http_staleness_requires_exact_kind_status_and_code() {
    for kind in [Kind::Latency, Kind::Monitor] {
        let body = serde_json::to_vec(&json!({"error": stale_error(kind).to_string()})).unwrap();
        assert!(stale_http(kind, 409, &body));
        let other = if kind == Kind::Latency { Kind::Monitor } else { Kind::Latency };
        assert!(!stale_http(other, 409, &body));
        for status in [200, 400, 403, 500] {
            assert!(!stale_http(kind, status, &body));
        }
        assert!(!stale_http(kind, 409, br#"{"error":"other"}"#));
        assert!(!stale_http(kind, 409, b"not json"));
    }
}

#[tokio::test]
async fn http_409_and_ws_minus_32009_reach_stale_recovery() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    for (kind, websocket) in [
        (Kind::Latency, false),
        (Kind::Latency, true),
        (Kind::Monitor, false),
        (Kind::Monitor, true),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            if websocket {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(request["method"], kind.method());
                ws.send(Message::Text(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32009,"message":stale_error(kind).to_string(),"data":{"status":409}}}).to_string())).await.unwrap();
            } else {
                let (path, _) = read_request(&mut socket).await;
                assert_eq!(path, format!("POST /api/public/agent{}fixture HTTP/1.1", kind.path()));
                respond(&mut socket, 409, json!({"error":stale_error(kind).to_string()})).await;
            }
        });
        let shared = configured();
        let (tx, rx) = mpsc::channel(1);
        tx.send(queued(kind, shared.snapshot().epoch(kind), 0))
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
        let error = result.as_ref().unwrap_err();
        match kind {
            Kind::Latency => assert!(error.is::<LatencyTargetStale>()),
            Kind::Monitor => assert!(error.is::<MonitorTargetStale>()),
        }
        report.complete(result);
        tokio::time::timeout(Duration::from_secs(1), shared.resync.notified())
            .await
            .unwrap();
        match kind {
            Kind::Latency => assert!(shared.snapshot().latency_targets_version.is_none()),
            Kind::Monitor => assert!(shared.snapshot().monitor_targets_version.is_none()),
        }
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
