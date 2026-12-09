//! Builders for Agent JSON-RPC messages; wire fields must match src/lib/agent/protocol.ts.
//! Agent JSON-RPC 消息构造器；传输字段必须与 src/lib/agent/protocol.ts 一致。

use anyhow::Result;
use serde_json::json;

use super::RpcRequest;
use crate::sysstat::{AgentExtras, SysSnapshot};

/// Identity report with network metadata, capabilities and the chosen transport.
/// 构造包含网络元数据、能力和当前传输方式的身份上报帧。
pub fn build_basic_report(
    extras: &AgentExtras,
    transport: &str,
    cfg: &crate::config::Config,
) -> Result<RpcRequest> {
    let name = if cfg.collect_system_meta { hostname() } else { "polaris-agent".into() };
    let mut capabilities = vec![
        "probe_http",
        "probe_tcp",
        "probe_udp",
        "probe_ssl",
        "probe_domain",
        "probe_dns",
        "probe_http_chain",
        "probe_redis",
        "probe_postgres",
        "probe_mysql",
        "probe_grpc",
        "probe_smtp",
        "probe_imap",
        "probe_mqtt",
        "probe_tls",
        "probe_websocket",
        "commands",
        "config_v1",
        "telemetry_config_v1",
    ];
    if cfg.allow_probes && crate::probe_network::supports_icmp() {
        capabilities.push("probe_icmp");
    }
    if cfg.allow_probes {
        capabilities.extend(["direct_latency_v1", "direct_monitor_probe_v1"]);
    }
    capabilities.retain(|name| (cfg.allow_probes || !name.starts_with("probe_")) && (cfg.allow_commands || *name != "commands"));
    let os: Option<String> = cfg.collect_system_meta.then(os_name);
    let arch: Option<String> = cfg.collect_system_meta.then(arch_name);
    let kernel: Option<String> = cfg.collect_system_meta.then(kernel_version);
    let cpu_model: Option<String> = cfg.collect_system_meta.then(cpu_model);
    let params = json!({
        "name": name,
        "os": os,
        "arch": arch,
        "kernel": kernel,
        "cpu_model": cpu_model,
        "cpu_cores": cpu_cores(),
        "mem_total": mem_total(),
        "version": env!("CARGO_PKG_VERSION"),
        "transport": transport,
        "report_interval_secs": cfg.report_interval_secs,
        "capabilities": capabilities,
        "publicIp": if cfg.collect_public_ip { extras.public_ip.as_ref() } else { None },
        "publicIpv6": if cfg.collect_public_ip { extras.public_ipv6.as_ref() } else { None },
        "isp": if cfg.collect_public_ip && cfg.collect_geo { extras.isp.as_ref() } else { None },
        "region": if cfg.collect_public_ip && cfg.collect_geo { extras.region.as_ref() } else { None },
        "virtualization": if cfg.collect_system_meta { extras.virtualization.as_ref() } else { None },
    });
    Ok(RpcRequest::with_id(1, "basicReport", params))
}

/// Build metrics with observation time and finalized minute summaries.
/// WebSocket send assigns a request ID and waits for an ACK; empty interface/mount arrays serialize as null.
/// 构造包含观测时间、采样指标和已结束分钟摘要的上报帧。
/// WebSocket 发送时分配请求 ID 并等待确认；空网卡与挂载点数组序列化为 null。
pub fn build_report(
    s: &SysSnapshot,
    observed_at: i64,
    summaries: &[crate::sysstat::FinalizedAggregate],
) -> RpcRequest {
    let interfaces = if s.interfaces.is_empty() {
        serde_json::Value::Null
    } else {
        json!(s.interfaces)
    };
    let mounts = if s.mounts.is_empty() {
        serde_json::Value::Null
    } else {
        json!(s.mounts)
    };
    let mut params = json!({
        "cpu":    { "usage": s.cpu_usage },
        "ram":    { "total": s.mem_total, "used": s.mem_used },
        "swap":   { "total": s.swap_total, "used": s.swap_used },
        "load":   { "load1": s.load1, "load5": s.load5, "load15": s.load15 },
        "disk":   { "total": s.disk_total, "used": s.disk_used },
        "network": {
            "up": s.net_up_bps,
            "down": s.net_down_bps,
            "totalUp": s.net_total_up,
            "totalDown": s.net_total_down,
        },
        "connections": { "tcp": s.tcp_conns, "udp": s.udp_conns },
        "uptime":  s.uptime_secs,
        "process": s.process_count,
        "message": s.message,
        "observed_at": observed_at,
        "summaries": summaries,
        "interfaces": interfaces,
        "mounts": mounts,
    });
    if let Some(gpus) = &s.gpus {
        params["gpus"] = json!(gpus);
    }
    if let Some(sensors) = &s.sensors {
        params["sensors"] = json!(sensors);
    }
    if let Some(containers) = &s.containers {
        params["containers"] = json!(containers);
    }
    RpcRequest::notification("report", params)
}


pub fn suppress_disabled_report_fields(frame: &mut RpcRequest, cfg: &crate::config::Config) {
    if frame.method != "report" {
        return;
    }
    for (enabled, field) in [
        (cfg.collect_interfaces, "interfaces"),
        (cfg.collect_mounts, "mounts"),
        (cfg.collect_processes, "process"),
    ] {
        if !enabled {
            frame.params[field] = serde_json::Value::Null;
        }
    }
    if !cfg.collect_processes {
        frame.params["connections"] = json!({"tcp": null, "udp": null});
    }
    for (enabled, field) in [
        (cfg.collect_gpus, "gpus"),
        (cfg.collect_sensors, "sensors"),
        (cfg.collect_containers, "containers"),
    ] {
        if !enabled {
            frame.params[field] = json!([]);
        }
    }
}

// ---------------------------------------------------------------------------
// Static host info — fetched on demand so tests don't need sysinfo.
// 按需获取静态主机信息，使测试不依赖 sysinfo。
// ---------------------------------------------------------------------------

fn hostname() -> String {
    sysinfo::System::host_name().unwrap_or_else(|| "unknown-host".to_string())
}

/// Use a distribution display name for fleet OS icons, or the OS family when unavailable.
/// 设备列表图标使用发行版显示名称；不可用时使用操作系统家族名称。
fn os_name() -> String {
    distro_name().unwrap_or_else(|| std::env::consts::OS.to_string())
}

#[cfg(target_os = "linux")]
fn distro_name() -> Option<String> {
    // `PRETTY_NAME` is the human-readable line: "Ubuntu 24.04.1 LTS". The
    // quoted value may contain `=` or spaces, so the split is on the first one
    // only, and the surrounding quotes are stripped.
    // `PRETTY_NAME` 为可读名称；值可包含等号或空格，只按首个等号分割并去除外围引号。
    let text = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|value| value.trim().trim_matches('"').to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(target_os = "macos")]
fn distro_name() -> Option<String> {
    // macOS has no os-release; `sw_vers -productName` is "macOS" and
    // `-productVersion` is "14.5". The pair is what an operator recognises.
    // macOS 没有 os-release；使用 sw_vers 的产品名称和版本供操作员识别。
    let name = std::process::Command::new("sw_vers")
        .arg("-productName")
        .output()
        .ok()?;
    let version = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&name.stdout).trim().to_string();
    let version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some(if version.is_empty() {
        name
    } else {
        format!("{name} {version}")
    })
}

#[cfg(target_os = "windows")]
fn distro_name() -> Option<String> {
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};

    // Registry strings are Unicode; cmd output uses the machine's OEM code page. / 注册表字符串使用 Unicode，cmd 输出使用系统 OEM 编码。
    let key = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .ok()?;
    let product: String = key.get_value("ProductName").ok()?;
    let build: String = key.get_value("CurrentBuildNumber").unwrap_or_default();
    let display: String = key.get_value("DisplayVersion").unwrap_or_default();
    let revision: u32 = key.get_value("UBR").unwrap_or_default();
    Some(windows_display_name(&product, &display, &build, revision))
}

#[cfg(any(target_os = "windows", test))]
fn windows_display_name(product: &str, display: &str, build: &str, revision: u32) -> String {
    let product = if build.parse::<u32>().unwrap_or_default() >= 22000 {
        product.replacen("Windows 10", "Windows 11", 1)
    } else {
        product.to_owned()
    };
    let mut name = product.trim().to_owned();
    if !display.trim().is_empty() {
        name.push_str(&format!(" {}", display.trim()));
    }
    if !build.is_empty() && build.bytes().all(|byte| byte.is_ascii_digit()) {
        name.push_str(&format!(" (10.0.{build}.{revision})"));
    }
    name
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn distro_name() -> Option<String> {
    None
}

fn arch_name() -> String {
    std::env::consts::ARCH.to_string()
}

fn kernel_version() -> String {
    sysinfo::System::kernel_version().unwrap_or_else(|| "unknown".to_string())
}

fn cpu_model() -> String {
    let mut sys = sysinfo::System::new();
    sys.refresh_cpu_usage();
    sys.cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-cpu".to_string())
}

fn cpu_cores() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_cpu_usage();
    sys.cpus().len() as u64
}

fn mem_total() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.total_memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_and_security_switches_control_basic_report_independently() {
        let extras = AgentExtras {
            public_ip: Some("8.8.8.8".into()),
            public_ipv6: Some("2001:4860:4860::8888".into()),
            isp: Some("fixture".into()),
            region: Some("US".into()),
            virtualization: Some("kvm".into()),
        };
        for allow_probes in [false, true] {
            for allow_commands in [false, true] {
                let mut cfg = crate::config::test_config();
                cfg.allow_probes = allow_probes;
                cfg.allow_commands = allow_commands;
                cfg.collect_system_meta = false;
                cfg.collect_public_ip = false;
                let report = build_basic_report(&extras, "ws", &cfg).unwrap();
                assert_eq!(report.params["name"], "polaris-agent");
                for field in [
                    "os",
                    "arch",
                    "kernel",
                    "cpu_model",
                    "virtualization",
                    "publicIp",
                    "publicIpv6",
                    "isp",
                    "region",
                ] {
                    assert_eq!(
                        report.params.get(field),
                        Some(&serde_json::Value::Null),
                        "{field}"
                    );
                }
                let names = report.params["capabilities"].as_array().unwrap();
                assert!(names.contains(&json!("telemetry_config_v1")));
                assert!(names.contains(&json!("config_v1")));
                assert_eq!(names.contains(&json!("direct_latency_v1")), allow_probes);
                assert_eq!(names.contains(&json!("direct_monitor_probe_v1")), allow_probes);
                assert_eq!(names.contains(&json!("commands")), allow_commands);
                assert_eq!(
                    names
                        .iter()
                        .any(|name| name.as_str().unwrap().starts_with("probe_")),
                    allow_probes
                );
                cfg.collect_public_ip = true;
                cfg.collect_geo = false;
                let report = build_basic_report(&extras, "http", &cfg).unwrap();
                assert_eq!(report.params["publicIp"], "8.8.8.8");
                assert_eq!(report.params["publicIpv6"], "2001:4860:4860::8888");
                assert!(report.params["isp"].is_null() && report.params["region"].is_null());
            }
        }
    }

    #[test]
    fn optional_reports_clear_details_and_keep_aggregate_metrics() {
        let mut cfg = crate::config::test_config();
        cfg.collect_interfaces = false;
        cfg.collect_mounts = false;
        cfg.collect_processes = false;
        cfg.collect_gpus = false;
        cfg.collect_sensors = false;
        cfg.collect_containers = false;
        let mut snapshot = SysSnapshot {
            disk_total: 1000,
            disk_used: 200,
            net_up_bps: 10,
            net_down_bps: 20,
            process_count: Some(10),
            tcp_conns: Some(5),
            udp_conns: Some(2),
            interfaces: vec![crate::sysstat::InterfaceStats {
                name: "private".into(),
                up_rate: 10,
                down_rate: 20,
                total_up_bytes: 100,
                total_down_bytes: 200,
            }],
            mounts: vec![crate::sysstat::MountStats {
                name: "/private".into(),
                total_bytes: 1000,
                used_bytes: 200,
                free_bytes: 800,
                used_percent: 20.0,
            }],
            ..Default::default()
        };
        let mut queued = build_report(&snapshot, 123, &[]);
        snapshot.apply_collection_config(&cfg);
        let report = build_report(&snapshot, 123, &[]);
        suppress_disabled_report_fields(&mut queued, &cfg);
        assert_eq!(queued.params, report.params);
        for field in ["interfaces", "mounts", "process"] {
            assert_eq!(report.params.get(field), Some(&serde_json::Value::Null));
        }
        assert_eq!(report.params["connections"], json!({"tcp":null,"udp":null}));
        for field in ["gpus", "sensors", "containers"] {
            assert_eq!(report.params[field], json!([]));
        }
        assert_eq!(report.params["disk"], json!({"total":1000,"used":200}));
        assert_eq!(report.params["network"]["up"], 10);
        assert_eq!(report.params["network"]["down"], 20);
    }

    #[test]
    fn capabilities_cover_every_implemented_probe_once() {
        let report = build_basic_report(&AgentExtras::default(), "websocket", &crate::config::test_config()).unwrap();
        let value = serde_json::to_value(report).unwrap();
        let capabilities = value["params"]["capabilities"].as_array().unwrap();
        let names: std::collections::BTreeSet<_> =
            capabilities.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(names.len(), capabilities.len());
        for name in [
            "http",
            "tcp",
            "udp",
            "ssl",
            "domain",
            "http_chain",
            "redis",
            "postgres",
            "mysql",
            "grpc",
            "smtp",
            "imap",
            "mqtt",
            "dns",
            "tls",
            "websocket",
        ] {
            assert!(names.contains(format!("probe_{name}").as_str()), "{name}");
        }
        assert!(names.contains("commands") && names.contains("config_v1"));
        assert_eq!(
            names.contains("probe_icmp"),
            crate::probe_network::supports_icmp()
        );
    }

    #[test]
    fn windows_version_uses_unicode_and_identifies_windows_11() {
        assert_eq!(
            windows_display_name("Windows 10 Pro", "24H2", "26100", 33158),
            "Windows 11 Pro 24H2 (10.0.26100.33158)"
        );
        assert_eq!(
            windows_display_name("Windows 10 专业版", "22H2", "19045", 1),
            "Windows 10 专业版 22H2 (10.0.19045.1)"
        );
        assert_eq!(
            windows_display_name("Windows Server 2025", "", "26100", 1),
            "Windows Server 2025 (10.0.26100.1)"
        );
    }
}
