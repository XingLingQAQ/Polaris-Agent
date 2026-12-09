#[cfg(unix)]
use super::Installation;
use anyhow::{ensure, Context, Result};
use std::{
    path::Path,
    time::{Duration, Instant},
};
#[cfg(unix)]
use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessStatus, Signal, System, UpdateKind};

#[cfg(unix)]
fn refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::new()
        .with_exe(UpdateKind::Always)
        .with_cmd(UpdateKind::Always)
        .with_cwd(UpdateKind::Always)
}

#[cfg(unix)]
fn owns_process(executable: &Path, config: &Path, process: &Process) -> Result<bool> {
    let Some(path) = process.exe() else {
        return Ok(false);
    };
    let path = path
        .to_str()
        .and_then(|s| s.strip_suffix(" (deleted)"))
        .map(Path::new)
        .unwrap_or(path);
    if path != executable || process.status() == ProcessStatus::Zombie {
        return Ok(false);
    }
    matches_config(config, process.cmd(), process.cwd())
}

fn matches_config(config: &Path, args: &[String], cwd: Option<&Path>) -> Result<bool> {
    for (index, arg) in args.iter().enumerate() {
        let value = if arg == "--config" {
            Some(
                args.get(index + 1)
                    .context("running Agent has no --config value")?
                    .as_str(),
            )
        } else {
            arg.strip_prefix("--config=")
        };
        if let Some(value) = value {
            let path = Path::new(value);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.context("cannot resolve the running Agent configuration directory")?
                    .join(path)
            };
            return Ok(path
                .canonicalize()
                .context("cannot resolve the running Agent configuration")?
                == config);
        }
    }
    Ok(true)
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct Identity {
    pid: Pid,
    started: u64,
}

#[cfg(unix)]
pub(super) fn stop(installation: &Installation) -> Result<()> {
    let executable = installation
        .executable
        .canonicalize()
        .context("cannot resolve installed Agent executable")?;
    let config = installation
        .config
        .canonicalize()
        .context("cannot resolve installed Agent configuration")?;
    stop_and_confirm(
        || {
            let mut system = System::new();
            system.refresh_processes_specifics(refresh_kind());
            ensure!(
                system.process(Pid::from_u32(std::process::id())).is_some(),
                "cannot enumerate Agent processes"
            );
            let mut owned = Vec::new();
            for process in system.processes().values() {
                if process.pid().as_u32() != std::process::id()
                    && owns_process(&executable, &config, process)?
                {
                    owned.push(Identity {
                        pid: process.pid(),
                        started: process.start_time(),
                    });
                }
            }
            Ok(owned)
        },
        |identity| {
            let mut system = System::new();
            if !system.refresh_process_specifics(identity.pid, refresh_kind()) {
                return Ok(());
            }
            let process = system
                .process(identity.pid)
                .context("cannot inspect Agent process before stopping")?;
            if process.start_time() != identity.started
                || !owns_process(&executable, &config, process)?
            {
                return Ok(());
            }
            ensure!(
                process.kill_with(Signal::Term) == Some(true),
                "cannot stop installed Agent process {}",
                identity.pid
            );
            Ok(())
        },
        Duration::from_secs(30),
    )
}

fn stop_and_confirm<T>(
    mut list: impl FnMut() -> Result<Vec<T>>,
    mut terminate: impl FnMut(&T) -> Result<()>,
    timeout: Duration,
) -> Result<()> {
    for process in list()? {
        terminate(&process)?;
    }
    let deadline = Instant::now() + timeout;
    loop {
        if list()?.is_empty() {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "installed Agent processes did not stop; installation files were not removed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_failure_and_unconfirmed_exit_are_errors() {
        let error = stop_and_confirm(
            || Ok(vec![1]),
            |_| anyhow::bail!("permission denied"),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(error.to_string().contains("permission denied"));
        assert!(stop_and_confirm(|| Ok(vec![1]), |_| Ok(()), Duration::ZERO)
            .unwrap_err()
            .to_string()
            .contains("did not stop"));
        assert!(stop_and_confirm::<u32>(
            || anyhow::bail!("cannot list processes"),
            |_| Ok(()),
            Duration::ZERO
        )
        .is_err());
        let mut scans = 0;
        let mut stopped = Vec::new();
        stop_and_confirm(
            || {
                scans += 1;
                Ok(if scans == 1 { vec![1, 2] } else { vec![] })
            },
            |pid| {
                stopped.push(*pid);
                Ok(())
            },
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(stopped, [1, 2]);
        assert_eq!(scans, 2);
    }

    #[test]
    fn explicit_configuration_distinguishes_services_sharing_an_executable() {
        let root = super::super::tests::temp_root("process-config");
        let config = root.join("config.json");
        let other = root.join("other.json");
        std::fs::write(&config, b"{}").unwrap();
        std::fs::write(&other, b"{}").unwrap();
        let config = config.canonicalize().unwrap();
        let args = |path: &Path| {
            vec![
                "polaris-agent".into(),
                "run".into(),
                "--config".into(),
                path.to_string_lossy().into_owned(),
            ]
        };
        assert!(matches_config(&config, &args(&config), None).unwrap());
        assert!(!matches_config(&config, &args(&other), None).unwrap());
        assert!(matches_config(&config, &["--config=config.json".into()], Some(&root)).unwrap());
        assert!(matches_config(&config, &["run".into()], None).unwrap());
        assert!(matches_config(&config, &["--config".into()], None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
