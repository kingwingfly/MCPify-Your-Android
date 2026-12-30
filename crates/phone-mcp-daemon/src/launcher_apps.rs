//! On-demand suggestions for the unlocked owner's permission editor. Never
//! cache the device inventory or use it to authorize launches.
use anyhow::{Result, ensure};
use phone_mcp_core::{permissions::valid_package, safety::is_self_package};
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

fn parse(raw: &[u8]) -> Result<BTreeMap<String, String>> {
    ensure!(raw.len() < phone_mcp_core::ipc::MAX_FRAME_LEN - 1024);
    let mut apps: BTreeMap<String, String> = serde_json::from_slice(raw)?;
    ensure!(apps.len() <= 1024);
    apps.retain(|pkg, label| {
        if !valid_package(pkg) || is_self_package(pkg) {
            return false;
        }
        label.retain(|c| {
            !c.is_control() && !matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        });
        *label = label.trim().chars().take(96).collect();
        if label.is_empty() {
            label.clone_from(pkg);
        }
        true
    });
    Ok(apps)
}

pub(crate) async fn list(dex: &Path) -> Result<BTreeMap<String, String>> {
    crate::sys_unix::validate_readonly_dex_file(dex, Some(0))?;
    let output = tokio::time::timeout(
        Duration::from_secs(4),
        Command::new("/system/bin/app_process64")
            .env("CLASSPATH", dex)
            .args(["/system/bin", "io.local.phonemcp.LauncherCatalog"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(output.status.success());
    parse(&output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filter_unselectable_packages_and_bound_labels() {
        let apps = parse(
            br#"{"io.local.phonebridge":"Manager","com.ccb.example":"Bank",
            "bad/name":"Wrong","example.chat":"\u202eChat\n","example.empty":" "}"#,
        )
        .unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps["example.chat"], "Chat");
        assert_eq!(apps["example.empty"], "example.empty");
        assert!(parse(b"[]").is_err());
    }
}
