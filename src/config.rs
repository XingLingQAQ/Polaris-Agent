//! Configuration loading: CLI > environment variables > config.json
//!
//! All three sources are merged; higher priority wins on conflict.
//! 合并命令行、环境变量和配置文件；冲突时优先采用优先级更高的来源。

use anyhow::{Context as _, Result};
use clap::Parser;
use serde::Deserialize;
use std::{env, path::PathBuf};

#[derive(Debug, Clone, Parser)]
#[command(
    name = "polaris-agent",
    version,
    subcommand_required = true,
    arg_required_else_help = true,
    about = "Uptime Polaris host monitoring agent",
    after_help = "Short command: pa status | pa restart | pa logs -f"
)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Option<crate::cli::AgentCommand>,

    #[arg(
        long,
        global = true,
        help = "Show service commands without executing them"
    )]
    pub dry_run: bool,

    #[arg(long, global = true)]
    pub log_file: Option<PathBuf>,

    /// Server origin or Agent endpoint.
    /// 服务器源地址或 Agent 端点。
    #[arg(long, env = "POLARIS_AGENT_ENDPOINT", global = true)]
    pub endpoint: Option<String>,

    /// Per-machine authentication token.
    /// 每台机器独立的身份验证令牌。
    #[arg(long, env = "POLARIS_AGENT_TOKEN", global = true)]
    pub token: Option<String>,

    #[arg(long, global = true)]
    pub sample_interval: Option<u64>,

    #[arg(long, global = true)]
    pub report_interval: Option<u64>,

    #[arg(long, global = true)]
    pub include_nics: Option<String>,
    #[arg(long, global = true)]
    pub exclude_nics: Option<String>,
    #[arg(long, global = true)]
    pub include_mounts: Option<String>,
    #[arg(long, global = true)]
    pub exclude_mounts: Option<String>,

    /// Accept invalid TLS certificates
    /// 接受无效的 TLS 证书。
    #[arg(long, env = "POLARIS_AGENT_INSECURE", num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true)]
    pub insecure: Option<bool>,

    /// Optional path to config.json (default: ./config.json when exists)
    /// 可选的 config.json 路径（默认使用存在的 ./config.json）。
    #[arg(long, env = "POLARIS_AGENT_CONFIG", global = true)]
    pub config: Option<PathBuf>,

    /// Check for Agent releases after a healthy report
    /// 成功上报后检查 Agent 新版本。
    #[arg(long, env = "POLARIS_AGENT_AUTO_UPDATE", num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true)]
    pub auto_update: Option<bool>,

    #[arg(long, global = true, help = "Disable optional telemetry unless explicitly enabled by --collect-*")]
    pub privacy_minimal: bool,

    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_public_ip")]
    pub collect_public_ip: Option<bool>,
    #[arg(long, global = true)]
    pub no_public_ip: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_geo")]
    pub collect_geo: Option<bool>,
    #[arg(long, global = true)]
    pub no_geo: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_system_meta")]
    pub collect_system_meta: Option<bool>,
    #[arg(long, global = true)]
    pub no_system_meta: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_interfaces")]
    pub collect_interfaces: Option<bool>,
    #[arg(long, global = true)]
    pub no_interfaces: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_mounts")]
    pub collect_mounts: Option<bool>,
    #[arg(long, global = true)]
    pub no_mounts: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_processes")]
    pub collect_processes: Option<bool>,
    #[arg(long, global = true)]
    pub no_processes: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_gpus", help = "Collect NVIDIA GPU telemetry when available")]
    pub collect_gpus: Option<bool>,
    #[arg(long, global = true)]
    pub no_gpus: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_sensors", help = "Collect Linux hwmon temperatures when available")]
    pub collect_sensors: Option<bool>,
    #[arg(long, global = true)]
    pub no_sensors: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_containers", help = "Enable read-only container telemetry (off by default)")]
    pub collect_containers: Option<bool>,
    #[arg(long, global = true)]
    pub no_containers: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_probes")]
    pub allow_probes: Option<bool>,
    #[arg(long, global = true)]
    pub no_probes: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true, global = true, conflicts_with = "no_commands")]
    pub allow_commands: Option<bool>,
    #[arg(long, global = true)]
    pub no_commands: bool,
    #[arg(long, env = "POLARIS_AGENT_CONTAINER_SOCKET", global = true, help = "Container Unix socket path or read-only HTTP proxy origin")]
    pub container_socket: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    collect_public_ip: Option<bool>,
    collect_geo: Option<bool>,
    collect_system_meta: Option<bool>,
    collect_interfaces: Option<bool>,
    collect_mounts: Option<bool>,
    collect_processes: Option<bool>,
    allow_probes: Option<bool>,
    allow_commands: Option<bool>,
    endpoint: Option<String>,
    token: Option<String>,
    sample_interval: Option<u64>,
    report_interval: Option<u64>,
    include_nics: Option<Vec<String>>,
    exclude_nics: Option<Vec<String>>,
    include_mounts: Option<Vec<String>>,
    exclude_mounts: Option<Vec<String>>,
    insecure: Option<bool>,
    auto_update: Option<bool>,
    collect_gpus: Option<bool>,
    collect_sensors: Option<bool>,
    collect_containers: Option<bool>,
    container_socket: Option<String>,
    log_file: Option<PathBuf>,
    #[serde(rename = "runtime_revision")]
    _runtime_revision: Option<String>,
    service_tier: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeOverrides {
    pub collect_public_ip: bool,
    pub collect_geo: bool,
    pub collect_system_meta: bool,
    pub collect_interfaces: bool,
    pub collect_mounts: bool,
    pub collect_processes: bool,
    pub collect_gpus: bool,
    pub collect_sensors: bool,
    pub collect_containers: bool,
    pub sample_interval: bool,
    pub report_interval: bool,
    pub include_nics: bool,
    pub exclude_nics: bool,
    pub include_mounts: bool,
    pub exclude_mounts: bool,
    pub auto_update: bool,
}

#[derive(Debug, Clone)]
/// 合并配置来源后供采样、上报和服务管理使用的参数。
/// Merged configuration for sampling, reporting, and service management.
pub struct Config {
    pub collect_public_ip: bool,
    pub collect_geo: bool,
    pub collect_system_meta: bool,
    pub collect_interfaces: bool,
    pub collect_mounts: bool,
    pub collect_processes: bool,
    pub allow_probes: bool,
    pub allow_commands: bool,
    pub endpoint: String,
    pub token: String,
    pub sample_interval_secs: u64,
    pub report_interval_secs: u64,
    /// Whether report_interval came from CLI, environment, or config.json.
    /// report_interval 是否由命令行、环境变量或 config.json 显式指定。
    pub report_interval_explicit: bool,
    pub insecure: bool,
    pub include_nics: Vec<String>,
    pub exclude_nics: Vec<String>,
    pub include_mounts: Vec<String>,
    pub exclude_mounts: Vec<String>,
    pub auto_update: bool,
    pub log_file: Option<PathBuf>,
    pub collect_gpus: bool,
    pub collect_sensors: bool,
    pub collect_containers: bool,
    pub container_socket: Option<String>,
    pub service_tier: Option<String>,
    pub config_path: PathBuf,
    pub runtime_overrides: RuntimeOverrides,
}

fn resolve_switch(
    cli: Option<bool>,
    disabled: bool,
    minimal: bool,
    env_name: &str,
    file: Option<bool>,
    default: bool,
) -> Result<(bool, bool)> {
    if let Some(value) = cli {
        return Ok((value, true));
    }
    if disabled || minimal {
        return Ok((false, true));
    }
    match env::var(env_name) {
        Ok(value) => Ok((
            value
                .parse()
                .with_context(|| format!("{env_name} must be true or false"))?,
            true,
        )),
        Err(env::VarError::NotPresent) => Ok((file.unwrap_or(default), false)),
        Err(error) => Err(error).with_context(|| format!("cannot read {env_name}")),
    }
}

fn parse_interval_env(name: &str, value: std::result::Result<String, env::VarError>) -> Result<Option<u64>> {
    match value {
        Ok(value) => {
            let interval: u64 = value.parse()
                .with_context(|| format!("{name} must be an integer between 1 and 1800"))?;
            anyhow::ensure!((1..=1800).contains(&interval), "{name} must be between 1 and 1800");
            Ok(Some(interval))
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {name}")),
    }
}

fn resolve_auto_update(cli_or_env: Option<bool>, file: Option<bool>) -> bool {
    cli_or_env.or(file).unwrap_or(false)
}

impl Config {
    pub(crate) fn validate_document(value: &serde_json::Value) -> Result<()> {
        let config: FileConfig = serde_json::from_value(value.clone())
            .context("configuration contains unsupported fields or values")?;
        if let Some(socket) = config.container_socket.filter(|value| !value.is_empty()) {
            crate::sysstat::hardware::containers::validate_socket(&socket)?;
        }
        Ok(())
    }

    pub fn from_args(args: CliArgs) -> Result<Self> {
        let config_path = Self::resolve_config_path(args.config.as_deref());
        let file_cfg = Self::load_file(if args.config.is_some() || config_path.is_file() {
            Some(&config_path)
        } else {
            None
        })?;

        let (collect_public_ip, lock_public_ip) = resolve_switch(args.collect_public_ip, args.no_public_ip, args.privacy_minimal, "POLARIS_AGENT_COLLECT_PUBLIC_IP", file_cfg.collect_public_ip, true)?;
        let (collect_geo, lock_geo) = resolve_switch(args.collect_geo, args.no_geo, args.privacy_minimal, "POLARIS_AGENT_COLLECT_GEO", file_cfg.collect_geo, true)?;
        let (collect_system_meta, lock_system_meta) = resolve_switch(args.collect_system_meta, args.no_system_meta, args.privacy_minimal, "POLARIS_AGENT_COLLECT_SYSTEM_META", file_cfg.collect_system_meta, true)?;
        let (collect_interfaces, lock_interfaces) = resolve_switch(args.collect_interfaces, args.no_interfaces, args.privacy_minimal, "POLARIS_AGENT_COLLECT_INTERFACES", file_cfg.collect_interfaces, true)?;
        let (collect_mounts, lock_mounts) = resolve_switch(args.collect_mounts, args.no_mounts, args.privacy_minimal, "POLARIS_AGENT_COLLECT_MOUNTS", file_cfg.collect_mounts, true)?;
        let (collect_processes, lock_processes) = resolve_switch(args.collect_processes, args.no_processes, args.privacy_minimal, "POLARIS_AGENT_COLLECT_PROCESSES", file_cfg.collect_processes, true)?;
        let (collect_gpus, lock_gpus) = resolve_switch(args.collect_gpus, args.no_gpus, args.privacy_minimal, "POLARIS_AGENT_COLLECT_GPUS", file_cfg.collect_gpus, true)?;
        let (collect_sensors, lock_sensors) = resolve_switch(args.collect_sensors, args.no_sensors, args.privacy_minimal, "POLARIS_AGENT_COLLECT_SENSORS", file_cfg.collect_sensors, true)?;
        let (collect_containers, lock_containers) = resolve_switch(args.collect_containers, args.no_containers, args.privacy_minimal, "POLARIS_AGENT_COLLECT_CONTAINERS", file_cfg.collect_containers, false)?;
        let (allow_probes, _) = resolve_switch(args.allow_probes, args.no_probes, false, "POLARIS_AGENT_ALLOW_PROBES", file_cfg.allow_probes, true)?;
        let (allow_commands, _) = resolve_switch(args.allow_commands, args.no_commands, false, "POLARIS_AGENT_ALLOW_COMMANDS", file_cfg.allow_commands, true)?;

        let env_sample = parse_interval_env("POLARIS_AGENT_SAMPLE_INTERVAL", env::var("POLARIS_AGENT_SAMPLE_INTERVAL"))?;
        let env_report = parse_interval_env("POLARIS_AGENT_REPORT_INTERVAL", env::var("POLARIS_AGENT_REPORT_INTERVAL"))?;
        let runtime_overrides = RuntimeOverrides {
            collect_public_ip: lock_public_ip,
            collect_geo: lock_geo,
            collect_system_meta: lock_system_meta,
            collect_interfaces: lock_interfaces,
            collect_mounts: lock_mounts,
            collect_processes: lock_processes,
            collect_gpus: lock_gpus,
            collect_sensors: lock_sensors,
            collect_containers: lock_containers,
            sample_interval: args.sample_interval.is_some() || env_sample.is_some(),
            report_interval: args.report_interval.is_some() || env_report.is_some(),
            include_nics: args.include_nics.is_some() || env::var("POLARIS_AGENT_INCLUDE_NICS").is_ok(),
            exclude_nics: args.exclude_nics.is_some() || env::var("POLARIS_AGENT_EXCLUDE_NICS").is_ok(),
            include_mounts: args.include_mounts.is_some() || env::var("POLARIS_AGENT_INCLUDE_MOUNTS").is_ok(),
            exclude_mounts: args.exclude_mounts.is_some() || env::var("POLARIS_AGENT_EXCLUDE_MOUNTS").is_ok(),
            auto_update: args.auto_update.is_some(),
        };

        // CLI(env via clap)优先于 file
        // CLI (including environment via clap) takes precedence over the file.
        let endpoint = args
            .endpoint
            .or(file_cfg.endpoint)
            .context("endpoint is required (--endpoint / POLARIS_AGENT_ENDPOINT / config.json)")?;
        let token = args
            .token
            .or(file_cfg.token)
            .filter(|value| !value.is_empty())
            .context("token required (--token / POLARIS_AGENT_TOKEN / config.json)")?;
        // 显式上报周期不随后端类型调整；仅默认值由探测结果决定。
        // An explicit report interval is never reshaped by the backend type; only the default follows discovery.
        let report_interval_explicit =
            args.report_interval.is_some() || env_report.is_some() || file_cfg.report_interval.is_some();
        let (sample_interval_secs, report_interval_secs) = resolve_intervals(
            args.sample_interval,
            env_sample,
            file_cfg.sample_interval,
            args.report_interval,
            env_report,
            file_cfg.report_interval,
        );
        let insecure = merge_insecure(args.insecure, file_cfg.insecure);
        let auto_update = resolve_auto_update(
            args.auto_update,
            file_cfg.auto_update,
        );

        let list = |cli: Option<String>, name: &str, file: Option<Vec<String>>| {
            cli.or_else(|| env::var(name).ok())
                .map(|s| split_filter(&s))
                .or(file)
                .unwrap_or_default()
        };
        let include_nics = list(
            args.include_nics,
            "POLARIS_AGENT_INCLUDE_NICS",
            file_cfg.include_nics,
        );
        let exclude_nics = list(
            args.exclude_nics,
            "POLARIS_AGENT_EXCLUDE_NICS",
            file_cfg.exclude_nics,
        );
        let include_mounts = list(
            args.include_mounts,
            "POLARIS_AGENT_INCLUDE_MOUNTS",
            file_cfg.include_mounts,
        );
        let exclude_mounts = list(
            args.exclude_mounts,
            "POLARIS_AGENT_EXCLUDE_MOUNTS",
            file_cfg.exclude_mounts,
        );

        validate_intervals(sample_interval_secs, report_interval_secs)?;
        let container_socket = args.container_socket.or(file_cfg.container_socket).filter(|value| !value.is_empty());
        if let Some(socket) = &container_socket {
            crate::sysstat::hardware::containers::validate_socket(socket)?;
        }

        Ok(Self {
            endpoint,
            token,
            sample_interval_secs,
            report_interval_secs,
            report_interval_explicit,
            insecure,
            include_nics,
            exclude_nics,
            include_mounts,
            exclude_mounts,
            auto_update,
            collect_public_ip,
            collect_geo,
            collect_system_meta,
            collect_interfaces,
            collect_mounts,
            collect_processes,
            allow_probes,
            allow_commands,
            collect_gpus,
            collect_sensors,
            collect_containers,
            container_socket,
            log_file: args.log_file.or(file_cfg.log_file),
            service_tier: file_cfg.service_tier,
            config_path,
            runtime_overrides,
        })
    }

    pub fn resolve_config_path(path: Option<&std::path::Path>) -> PathBuf {
        if let Some(path) = path {
            return path.to_path_buf();
        }
        let local = PathBuf::from("config.json");
        if local.is_file() {
            return local;
        }
        let mut candidates = Vec::new();
        if let Ok(executable) = env::current_exe() {
            if let Some(directory) = executable.parent() {
                candidates.push(directory.join("config.json"));
                if let Some(parent) = directory.parent() {
                    candidates.push(parent.join("config/config.json"));
                }
            }
        }
        for name in ["polaris-agent"] {
            #[cfg(windows)]
            for variable in ["PROGRAMDATA", "LOCALAPPDATA"] {
                if let Some(directory) = env::var_os(variable) {
                    candidates.push(PathBuf::from(directory).join(name).join("config.json"));
                }
            }
            #[cfg(not(windows))]
            {
                if let Some(directory) = env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
                {
                    candidates.push(directory.join(name).join("config.json"));
                }
                candidates.push(PathBuf::from("/etc").join(name).join("config.json"));
            }
        }
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(local)
    }

    fn load_file(path: Option<&std::path::Path>) -> Result<FileConfig> {
        let path = match path {
            Some(p) => Some(p.to_path_buf()),
            None => {
                let default = PathBuf::from("config.json");
                if default.exists() {
                    Some(default)
                } else {
                    None
                }
            }
        };

        match path {
            Some(p) => {
                let raw = std::fs::read_to_string(&p)
                    .with_context(|| format!("failed to read config: {}", p.display()))?;
                let cfg: FileConfig = serde_json::from_str(&raw)
                    .with_context(|| format!("failed to parse config: {}", p.display()))?;
                Ok(cfg)
            }
            None => Ok(FileConfig::default()),
        }
    }
}

fn split_filter(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

fn resolve_intervals(
    cli_sample: Option<u64>,
    env_sample: Option<u64>,
    file_sample: Option<u64>,
    cli_report: Option<u64>,
    env_report: Option<u64>,
    file_report: Option<u64>,
) -> (u64, u64) {
    let sample = cli_sample.or(env_sample).or(file_sample).unwrap_or(5);
    // 未显式指定上报周期时，默认值不低于采样周期，避免长采样周期无法启动。
    // Without an explicit report interval, the default never falls below the sample interval.
    let report = cli_report.or(env_report).or(file_report).unwrap_or_else(|| 60.max(sample));
    (sample, report)
}

fn merge_insecure(cli: Option<bool>, file: Option<bool>) -> bool {
    cli.or(file).unwrap_or(false)
}

fn validate_intervals(sample: u64, report: u64) -> Result<()> {
    if sample == 0 || report == 0 {
        anyhow::bail!("sample and report intervals must be >= 1 second");
    }
    if sample > report {
        anyhow::bail!("sample interval must not exceed report interval");
    }
    if report > 1800 {
        anyhow::bail!("report interval must be <= 1800 seconds");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLLECTION_FIELDS: [&str; 9] = [
        "public_ip",
        "geo",
        "system_meta",
        "interfaces",
        "mounts",
        "processes",
        "gpus",
        "sensors",
        "containers",
    ];

    fn telemetry_values(cfg: &Config) -> [(bool, bool); 9] {
        [
            (
                cfg.collect_public_ip,
                cfg.runtime_overrides.collect_public_ip,
            ),
            (cfg.collect_geo, cfg.runtime_overrides.collect_geo),
            (
                cfg.collect_system_meta,
                cfg.runtime_overrides.collect_system_meta,
            ),
            (
                cfg.collect_interfaces,
                cfg.runtime_overrides.collect_interfaces,
            ),
            (cfg.collect_mounts, cfg.runtime_overrides.collect_mounts),
            (
                cfg.collect_processes,
                cfg.runtime_overrides.collect_processes,
            ),
            (cfg.collect_gpus, cfg.runtime_overrides.collect_gpus),
            (cfg.collect_sensors, cfg.runtime_overrides.collect_sensors),
            (
                cfg.collect_containers,
                cfg.runtime_overrides.collect_containers,
            ),
        ]
    }

    fn load_switches(document: serde_json::Value, flags: &[&str]) -> Config {
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).unwrap();
        let directory =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/optional-telemetry/test-data");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{}.json", hex::encode(random)));
        let mut document = document;
        document["endpoint"] = serde_json::json!("https://example.test");
        document["token"] = serde_json::json!("fixture");
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let mut argv = vec!["polaris-agent", "run", "--config", path.to_str().unwrap()];
        argv.extend_from_slice(flags);
        let cfg = Config::from_args(CliArgs::try_parse_from(argv).unwrap()).unwrap();
        std::fs::remove_file(path).unwrap();
        cfg
    }

    #[test]
    fn every_collection_switch_supports_file_cli_and_local_locks() {
        let defaults = load_switches(serde_json::json!({}), &[]);
        for (index, (value, locked)) in telemetry_values(&defaults).into_iter().enumerate() {
            assert_eq!(value, index != 8);
            assert!(!locked);
        }
        assert!(defaults.allow_probes && defaults.allow_commands);
        for (index, field) in COLLECTION_FIELDS.iter().enumerate() {
            for value in [false, true] {
                let key = format!("collect_{field}");
                let mut document = serde_json::json!({});
                document[&key] = serde_json::json!(value);
                let from_file = load_switches(document.clone(), &[]);
                assert_eq!(telemetry_values(&from_file)[index], (value, false));
                let flag = format!("--collect-{}={}", field.replace('_', "-"), !value);
                let from_cli = load_switches(document, &[&flag]);
                assert_eq!(telemetry_values(&from_cli)[index], (!value, true));
            }
            let negative = format!("--no-{}", field.replace('_', "-"));
            assert_eq!(
                telemetry_values(&load_switches(serde_json::json!({}), &[&negative]))[index],
                (false, true)
            );
        }
        let cfg = load_switches(
            serde_json::json!({"allow_probes":false,"allow_commands":false}),
            &[],
        );
        assert!(!cfg.allow_probes && !cfg.allow_commands);
        let cfg = load_switches(
            serde_json::json!({"allow_probes":true,"allow_commands":true}),
            &["--no-probes", "--no-commands"],
        );
        assert!(!cfg.allow_probes && !cfg.allow_commands);
    }

    #[test]
    fn privacy_minimal_locks_all_nine_with_order_independent_cli_exceptions() {
        let mut document = serde_json::json!({});
        for field in COLLECTION_FIELDS {
            document[format!("collect_{field}")] = serde_json::json!(true);
        }
        assert_eq!(
            telemetry_values(&load_switches(document.clone(), &["--privacy-minimal"])),
            [(false, true); 9]
        );
        for (index, field) in COLLECTION_FIELDS.iter().enumerate() {
            let positive = format!("--collect-{}", field.replace('_', "-"));
            for flags in [
                ["--privacy-minimal", positive.as_str()],
                [positive.as_str(), "--privacy-minimal"],
            ] {
                let cfg = load_switches(document.clone(), &flags);
                for (other, pair) in telemetry_values(&cfg).into_iter().enumerate() {
                    assert_eq!(pair, (other == index, true));
                }
                assert!(cfg.allow_probes && cfg.allow_commands);
            }
        }
    }

    #[test]
    fn telemetry_environment_fixture() {
        let Ok(value) = env::var("POLARIS_TELEMETRY_ENV_TEST") else {
            return;
        };
        let value: bool = value.parse().unwrap();
        let mut document = serde_json::json!({"allow_probes":!value,"allow_commands":!value});
        for field in COLLECTION_FIELDS {
            document[format!("collect_{field}")] = serde_json::json!(!value);
        }
        let cfg = load_switches(document.clone(), &[]);
        assert_eq!(telemetry_values(&cfg), [(value, true); 9]);
        assert_eq!((cfg.allow_probes, cfg.allow_commands), (value, value));
        let cfg = load_switches(document.clone(), &["--privacy-minimal"]);
        assert_eq!(telemetry_values(&cfg), [(false, true); 9]);
        for (index, field) in COLLECTION_FIELDS.iter().enumerate() {
            let positive = format!("--collect-{}={}", field.replace('_', "-"), !value);
            assert_eq!(
                telemetry_values(&load_switches(document.clone(), &[&positive]))[index],
                (!value, true)
            );
            let negative = format!("--no-{}", field.replace('_', "-"));
            assert_eq!(
                telemetry_values(&load_switches(document.clone(), &[&negative]))[index],
                (false, true)
            );
        }
        let cfg = load_switches(document, &["--no-probes", "--no-commands"]);
        assert!(!cfg.allow_probes && !cfg.allow_commands);
    }

    #[test]
    fn telemetry_environment_overrides_file_but_never_cli_or_privacy_preset() {
        for value in ["true", "false"] {
            let mut command = std::process::Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", "config::tests::telemetry_environment_fixture"])
                .env("POLARIS_TELEMETRY_ENV_TEST", value)
                .env("POLARIS_AGENT_ALLOW_PROBES", value)
                .env("POLARIS_AGENT_ALLOW_COMMANDS", value);
            for field in COLLECTION_FIELDS {
                command.env(
                    format!("POLARIS_AGENT_COLLECT_{}", field.to_uppercase()),
                    value,
                );
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x08000000);
            }
            let result = command.output().unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test]
    fn runtime_overrides_follow_explicit_cli_values() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!("polaris-config-{}", hex::encode(random)));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.json");
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture","sample_interval":9,"auto_update":true}"#).unwrap();
        let args = CliArgs::try_parse_from([
            "polaris-agent", "run", "--config", path.to_str().unwrap(),
            "--sample-interval", "5", "--include-nics", "eth0", "--auto-update=false",
        ]).unwrap();
        let cfg = Config::from_args(args).unwrap();
        assert_eq!(cfg.sample_interval_secs, 5);
        assert!(!cfg.auto_update);
        assert!(cfg.runtime_overrides.sample_interval);
        assert!(cfg.runtime_overrides.include_nics);
        assert!(cfg.runtime_overrides.auto_update);
        assert!(!cfg.report_interval_explicit);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn file_report_interval_counts_as_explicit() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!("polaris-config-{}", hex::encode(random)));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.json");
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture","report_interval":90}"#).unwrap();
        let args = CliArgs::try_parse_from([
            "polaris-agent", "run", "--config", path.to_str().unwrap(),
        ]).unwrap();
        let cfg = Config::from_args(args).unwrap();
        assert_eq!(cfg.report_interval_secs, 90);
        assert!(cfg.report_interval_explicit);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn parse_file_config_minimal() {
        let json = r#"{"endpoint":"wss://x/","token":"abc"}"#;
        let cfg: FileConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.endpoint.unwrap(), "wss://x/");
        assert_eq!(cfg.token.unwrap(), "abc");
        assert!(cfg.sample_interval.is_none());
        assert!(cfg.insecure.is_none());
        assert!(cfg.collect_gpus.is_none());
        assert!(cfg.collect_sensors.is_none());
    }

    #[test]
    fn hardware_settings_default_on_and_cli_overrides_local_file() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("polaris-hardware-config-{}.json", hex::encode(random)));
        let load = |flags: &[&str]| {
            let mut argv = vec!["polaris-agent", "run", "--config", path.to_str().unwrap()];
            argv.extend_from_slice(flags);
            Config::from_args(CliArgs::try_parse_from(argv).unwrap()).unwrap()
        };
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture"}"#).unwrap();
        let cfg = load(&[]);
        assert!(cfg.collect_gpus && cfg.collect_sensors);
        assert!(!cfg.collect_containers && cfg.container_socket.is_none());
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture","collect_gpus":false,"collect_sensors":true}"#).unwrap();
        let cfg = load(&[]);
        assert!(!cfg.collect_gpus && cfg.collect_sensors);
        let cfg = load(&["--collect-gpus=true", "--collect-sensors=false"]);
        assert!(cfg.collect_gpus && !cfg.collect_sensors);
        assert!(Config::validate_document(&serde_json::json!({"collect_gpus":"yes"})).is_err());
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture","collect_containers":true,"container_socket":"http://127.0.0.1:2375"}"#).unwrap();
        let cfg = load(&[]);
        assert!(cfg.collect_containers);
        assert_eq!(cfg.container_socket.as_deref(), Some("http://127.0.0.1:2375"));
        let cfg = load(&["--collect-containers=false", "--container-socket", "/run/podman/podman.sock"]);
        assert!(!cfg.collect_containers);
        assert_eq!(cfg.container_socket.as_deref(), Some("/run/podman/podman.sock"));
        for value in [serde_json::json!({"collect_containers":"true"}),serde_json::json!({"container_socket":5}),serde_json::json!({"container_socket":"ftp://localhost"})] {
            assert!(Config::validate_document(&value).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn retired_update_source_is_rejected() {
        assert!(serde_json::from_str::<FileConfig>(r#"{"update_source":"https://example.test"}"#).is_err());
    }

    #[test]
    fn container_environment_fixture() {
        if env::var("POLARIS_CONTAINER_ENV_TEST").is_err() { return; }
        let args = CliArgs::try_parse_from(["polaris-agent", "run"]).unwrap();
        assert!(resolve_switch(args.collect_containers, args.no_containers, args.privacy_minimal, "POLARIS_AGENT_COLLECT_CONTAINERS", None, false).unwrap().0);
        assert_eq!(args.container_socket.as_deref(), Some("http://127.0.0.1:2375"));
        let args = CliArgs::try_parse_from(["polaris-agent", "run", "--collect-containers=false", "--container-socket=/var/run/docker.sock"]).unwrap();
        assert_eq!(args.collect_containers, Some(false));
        assert_eq!(args.container_socket.as_deref(), Some("/var/run/docker.sock"));
    }

    #[test]
    fn container_environment_is_opt_in_and_cli_takes_precedence() {
        let mut command = std::process::Command::new(env::current_exe().unwrap());
        command.args(["--exact", "config::tests::container_environment_fixture"])
            .env("POLARIS_CONTAINER_ENV_TEST", "1")
            .env("POLARIS_AGENT_COLLECT_CONTAINERS", "true")
            .env("POLARIS_AGENT_CONTAINER_SOCKET", "http://127.0.0.1:2375");
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; command.creation_flags(0x08000000); }
        let result = command.output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
    }

    #[test]
    fn parse_file_config_full() {
        let json = r#"{
            "endpoint": "wss://x/",
            "token": "abc",
            "sample_interval": 10,
            "insecure": true
        }"#;
        let cfg: FileConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.sample_interval, Some(10));
        assert_eq!(cfg.insecure, Some(true));
    }

    #[test]
    fn auto_update_is_opt_in_with_cli_and_environment_precedence() {
        assert!(!resolve_auto_update(None, None));
        assert!(resolve_auto_update(None, Some(true)));
        assert!(!resolve_auto_update(Some(false), Some(true)));
        assert!(resolve_auto_update(Some(true), Some(false)));
    }

    #[test]
    fn explicit_defaults_override_file_values() {
        assert!(!merge_insecure(Some(false), Some(true)));
    }

    #[test]
    fn interval_environment_rejects_invalid_values_and_distinguishes_absence() {
        for name in ["POLARIS_AGENT_SAMPLE_INTERVAL", "POLARIS_AGENT_REPORT_INTERVAL"] {
            assert_eq!(parse_interval_env(name, Err(env::VarError::NotPresent)).unwrap(), None);
            assert_eq!(parse_interval_env(name, Ok("17".into())).unwrap(), Some(17));
            for value in ["", "abc", "-1", "1.5", "0", "1801", "18446744073709551616"] {
                assert!(parse_interval_env(name, Ok(value.into())).unwrap_err().to_string().contains(name));
            }
            assert!(parse_interval_env(name, Err(env::VarError::NotUnicode(std::ffi::OsString::from("invalid"))))
                .unwrap_err().to_string().contains(name));
        }
    }

    #[test]
    fn interval_environment_fixture() {
        let Ok(case) = env::var("POLARIS_INTERVAL_ENV_TEST") else { return; };
        let path = env::temp_dir().join(format!("polaris-interval-env-{}.json", std::process::id()));
        std::fs::write(&path, b"{}").unwrap();
        let args = CliArgs::try_parse_from(["polaris-agent", "run", "--config", path.to_str().unwrap(), "--endpoint", "https://example.test", "--token", "fixture"]).unwrap();
        let result = Config::from_args(args);
        std::fs::remove_file(path).unwrap();
        if case == "valid" {
            let cfg = result.unwrap();
            assert_eq!((cfg.sample_interval_secs, cfg.report_interval_secs), (7, 70));
            assert!(cfg.runtime_overrides.sample_interval && cfg.runtime_overrides.report_interval);
            assert!(cfg.report_interval_explicit);
        } else {
            assert!(result.unwrap_err().to_string().contains(&case));
        }
    }

    #[test]
    fn interval_environment_sets_config_and_locks_or_returns_named_error() {
        for case in ["valid", "POLARIS_AGENT_SAMPLE_INTERVAL", "POLARIS_AGENT_REPORT_INTERVAL"] {
            let mut command = std::process::Command::new(env::current_exe().unwrap());
            command.args(["--exact", "config::tests::interval_environment_fixture"])
                .env("POLARIS_INTERVAL_ENV_TEST", case)
                .env("POLARIS_AGENT_SAMPLE_INTERVAL", "7")
                .env("POLARIS_AGENT_REPORT_INTERVAL", "70");
            if case != "valid" { command.env(case, "invalid"); }
            #[cfg(windows)]
            { use std::os::windows::process::CommandExt; command.creation_flags(0x08000000); }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }

    #[test]
    fn cadence_sources_are_cli_then_environment_then_file() {
        assert_eq!(
            resolve_intervals(Some(7), Some(6), Some(3), Some(90), Some(80), Some(60)),
            (7, 90)
        );
        assert_eq!(
            resolve_intervals(None, Some(8), Some(4), None, None, Some(30)),
            (8, 30)
        );
        assert_eq!(
            resolve_intervals(None, None, None, None, None, None),
            (5, 60)
        );
        assert_eq!(
            resolve_intervals(Some(90), None, None, None, None, None),
            (90, 90)
        );
    }

    #[test]
    fn long_sample_interval_builds_with_a_matching_default_report_interval() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!("polaris-config-{}", hex::encode(random)));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.json");
        std::fs::write(&path, br#"{"endpoint":"https://example.test","token":"fixture","sample_interval":90}"#).unwrap();
        let args = CliArgs::try_parse_from([
            "polaris-agent", "run", "--config", path.to_str().unwrap(),
        ]).unwrap();
        let cfg = Config::from_args(args).unwrap();
        assert_eq!(cfg.sample_interval_secs, 90);
        assert_eq!(cfg.report_interval_secs, 90);
        assert!(!cfg.report_interval_explicit);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cadence_bounds_reject_unsupported_configurations() {
        assert!(validate_intervals(5, 180).is_ok());
        assert!(validate_intervals(10, 5).is_err());
        assert!(validate_intervals(5, 1801).is_err());
    }
}

#[cfg(test)]
pub(crate) fn test_config() -> Config {
    Config {
        endpoint: "https://example.test".into(),
        token: "fixture".into(),
        sample_interval_secs: 5,
        report_interval_secs: 60,
        report_interval_explicit: false,
        insecure: false,
        include_nics: vec![],
        exclude_nics: vec![],
        include_mounts: vec![],
        exclude_mounts: vec![],
        auto_update: false,
        log_file: None,
        service_tier: None,
        config_path: "unused".into(),
        runtime_overrides: Default::default(),
        collect_public_ip: true,
        collect_geo: true,
        collect_system_meta: true,
        collect_interfaces: true,
        collect_mounts: true,
        collect_processes: true,
        collect_gpus: true,
        collect_sensors: true,
        collect_containers: false,
        container_socket: None,
        allow_probes: true,
        allow_commands: true,
    }
}
