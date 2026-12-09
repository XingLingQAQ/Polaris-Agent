use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};

const SWITCHES: [&str; 8] = [
    "collect_public_ip",
    "collect_geo",
    "collect_system_meta",
    "collect_interfaces",
    "collect_mounts",
    "collect_processes",
    "allow_probes",
    "allow_commands",
];

#[test]
fn installer_whitelists_and_boolean_validation_cover_every_privacy_switch() {
    let shell = include_str!("../install.sh");
    let ps = include_str!("../install.ps1");
    let shell_allowed = shell
        .lines()
        .find(|line| line.starts_with("allowed = "))
        .unwrap();
    let shell_boolean = shell
        .lines()
        .find(|line| line.starts_with("for key in ("))
        .unwrap();
    let ps_allowed = ps
        .lines()
        .find(|line| line.contains("$allowed = @("))
        .unwrap();
    let ps_boolean = ps
        .lines()
        .find(|line| line.contains("foreach ($key in @('collect_"))
        .unwrap();
    for field in SWITCHES {
        for line in [shell_allowed, shell_boolean, ps_allowed, ps_boolean] {
            assert!(line.contains(field), "missing {field}: {line}");
        }
    }
}

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("polaris-contract-{}-{name}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn shell_upgrade_preserves_privacy_booleans_and_rejects_invalid_values() {
    let source = include_str!("../install.sh");
    let code = source
        .split("<<'PY'\nimport json, os, sys\n")
        .nth(1)
        .unwrap()
        .split("\nPY\n")
        .next()
        .unwrap();
    let root = root("shell");
    let saved = root.join("saved.json");
    let update = root.join("update.json");
    let merged = root.join("merged.json");
    fs::write(
        &update,
        br#"{"endpoint":"https://example.com","token":"fixture"}"#,
    )
    .unwrap();
    let mut document = json!({"endpoint":"https://example.com","token":"fixture"});
    for field in SWITCHES {
        document[field] = json!(false);
    }
    let run = |document: &Value| {
        fs::write(&saved, serde_json::to_vec(document).unwrap()).unwrap();
        Command::new(if cfg!(windows) { "python" } else { "python3" })
            .arg("-c")
            .arg(format!("import json, os, sys\n{code}"))
            .args([&saved, &update, &merged])
            .args(["0", "0", "5", "60"])
            .output()
            .unwrap()
    };
    let output = run(&document);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let preserved: Value = serde_json::from_slice(&fs::read(&merged).unwrap()).unwrap();
    for field in SWITCHES {
        assert_eq!(preserved[field], false);
    }
    for field in SWITCHES {
        let mut invalid = document.clone();
        invalid[field] = json!("false");
        assert!(
            !run(&invalid).status.success(),
            "accepted non-boolean {field}"
        );
    }
    document["unknown_option"] = json!(false);
    assert!(!run(&document).status.success());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn powershell_upgrade_preserves_privacy_booleans_and_rejects_invalid_values() {
    let source = include_str!("../install.ps1");
    let validation = source
        .split("$savedValues = @{}")
        .nth(1)
        .unwrap()
        .split("foreach ($key in $cfgValues.Keys)")
        .next()
        .unwrap();
    let root = root("powershell");
    let saved = root.join("config.json");
    let stage = root.join("missing-stage");
    let mut document = json!({});
    for field in SWITCHES {
        document[field] = json!(false);
    }
    let run = |document: &Value| {
        fs::write(&saved, serde_json::to_vec(document).unwrap()).unwrap();
        let script = format!(
            "$ErrorActionPreference='Stop'; function Die($message) {{ throw $message }}; $cfg='{}'; $stage='{}'; $savedValues=@{{}}; {validation}\n$savedValues | ConvertTo-Json -Compress",
            saved.to_string_lossy().replace('\'', "''"), stage.to_string_lossy().replace('\'', "''")
        );
        Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(script)
            .output()
            .unwrap()
    };
    let output = run(&document);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let preserved: Value = serde_json::from_slice(&output.stdout).unwrap();
    for field in SWITCHES {
        assert_eq!(preserved[field], false);
    }
    for field in SWITCHES {
        let mut invalid = document.clone();
        invalid[field] = json!("false");
        assert!(
            !run(&invalid).status.success(),
            "accepted non-boolean {field}"
        );
    }
    document["unknown_option"] = json!(false);
    assert!(!run(&document).status.success());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn windows_installer_stops_only_owned_processes_before_deleting_files() {
    let script = include_str!("../install.ps1")
        .split("if ($Uninstall) {")
        .nth(1)
        .unwrap()
        .split("Say \"Uptime Polaris Agent installer\"")
        .next()
        .unwrap();
    let stop_task = script.find("Stop-ScheduledTask").unwrap();
    let unregister = script.find("Unregister-ScheduledTask").unwrap();
    let stop_process = script.find("Stop-Process").unwrap();
    let remove = script.find("Remove-Item -LiteralPath").unwrap();
    assert!(stop_task < unregister && unregister < stop_process && stop_process < remove);
    assert!(script.contains("$task.Actions.Execute -eq $dest"));
    assert!(script.contains("GetFullPath($_.Path) -eq $binary"));
    assert!(script.contains("WaitForExit(5000)"));
}
