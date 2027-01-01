//! Non-root setup. Pairing material is consumed on Android, never by the host.
use super::{Adb, sh_single_quote};
use anyhow::{Result, bail, ensure};
use phone_mcp_core::{
    config::{DEFAULT_BRIDGE_PACKAGE, DEFAULT_CAPTURE_PACKAGE, DEFAULT_VDHOST_PACKAGE, ModePaths},
    types::{PeerRole, RuntimeMode},
};
use std::path::Path;

const PEERS: [(PeerRole, &str); 3] = [
    (PeerRole::Bridge, DEFAULT_BRIDGE_PACKAGE),
    (PeerRole::Capture, DEFAULT_CAPTURE_PACKAGE),
    (PeerRole::VdHost, DEFAULT_VDHOST_PACKAGE),
];

fn quoted(path: &Path) -> String {
    sh_single_quote(&path.to_string_lossy())
}

// Only the shell builds declare INTERNET, required for their loopback IPC.
// This check prevents accidental package replacement. Android verifies APK signatures.
fn installed_flavor(package: &str, info: &str) -> Result<Option<RuntimeMode>> {
    let heading = format!("Package [{package}]");
    if info.trim() == format!("Unable to find package: {package}") {
        return Ok(None);
    }
    ensure!(
        info.lines()
            .any(|line| line.trim_start().starts_with(&heading)),
        "Unable to determine installed build for {package}"
    );
    Ok(Some(
        if info
            .lines()
            .any(|line| line.trim() == "android.permission.INTERNET")
        {
            RuntimeMode::Shell
        } else {
            RuntimeMode::Root
        },
    ))
}

pub(super) fn manager_mode(adb: &Adb) -> Result<RuntimeMode> {
    let info = adb.shell_capture(&["dumpsys", "package", DEFAULT_BRIDGE_PACKAGE])?;
    installed_flavor(DEFAULT_BRIDGE_PACKAGE, &info)?
        .ok_or_else(|| anyhow::anyhow!("Install Prism Manager before requesting phone approval"))
}

pub(super) fn check_flavor(adb: &Adb, package: &str, wanted: RuntimeMode) -> Result<()> {
    let info = adb.shell_capture(&["dumpsys", "package", package])?;
    if let Some(installed) = installed_flavor(package, &info)?
        && installed != wanted
    {
        bail!(
            "{package} uses the {installed} build. No packages changed. Use a separate device for {wanted}, or explicitly deploy with --replace-flavor to switch builds."
        );
    }
    Ok(())
}

pub(super) fn require_shell(adb: &Adb) -> Result<()> {
    ensure!(
        adb.shell_capture(&["id", "-u"])?.trim() == "2000",
        "Non-root setup requires the Android shell account (UID 2000). Check adb shell id -u."
    );
    Ok(())
}

fn present(adb: &Adb, path: &Path) -> Result<bool> {
    let check = format!(
        "if [ -s {} ]; then echo yes; else echo no; fi",
        quoted(path)
    );
    Ok(adb.shell_capture(&[&check])?.trim() == "yes")
}

pub(super) fn pair(adb: &Adb, paths: &ModePaths, selected: Option<PeerRole>) -> Result<()> {
    require_shell(adb)?;
    let bin = paths.bin_dir.join("phone-mcpd");
    ensure!(
        present(adb, &bin)?,
        "Run phone-mcp-ctl deploy --mode shell first"
    );
    if selected.is_none_or(|role| role == PeerRole::Bridge) {
        ensure!(
            present(adb, &paths.data_dir.join("peers/bridge.sha384"))?,
            "Deploy the non-root Manager with phone-mcp-ctl deploy --mode shell before pairing"
        );
    }
    let peers = PEERS
        .into_iter()
        .filter(|(role, _)| selected.is_none_or(|s| s == *role));
    for (_, pkg) in peers.clone() {
        let info = adb.shell_capture(&["dumpsys", "package", pkg])?;
        ensure!(
            installed_flavor(pkg, &info)? == Some(RuntimeMode::Shell),
            "Missing non-root build for {pkg}. Check deploy --mode shell before pairing."
        );
    }
    for (role, _) in peers {
        if selected.is_none() && present(adb, paths.noroot_secret_for(role))? {
            println!("{role}: kept existing pairing");
            continue;
        }
        let source = if role == PeerRole::Bridge {
            "--from-clipboard"
        } else {
            "--from-provider"
        };
        let cmd = format!(
            "{} --mode shell --data-dir {} import-noroot-key --peer {role} {source}",
            quoted(&bin),
            quoted(&paths.data_dir)
        );
        // Do not propagate any provider or clipboard output, even on failure.
        let result = adb.shell_capture(&[&cmd]).map_err(|_| {
            let hint = if role == PeerRole::Bridge {
                "Unlock the phone and copy the pairing code in Prism Manager > Settings."
            } else {
                "Check that the non-root app is installed for the main Android user."
            };
            anyhow::anyhow!("{role} pairing failed. {hint} Retry shell-pair --peer {role}.")
        })?;
        ensure!(
            present(adb, paths.noroot_secret_for(role))?,
            "{role} pairing not verified"
        );
        println!("{role}: paired on device");
        if result
            .lines()
            .any(|s| s.starts_with("CLIPBOARD_NOT_CLEARED:"))
        {
            eprintln!(
                "Manager paired, but Android did not clear the phone clipboard. Clear it manually."
            );
        }
    }
    Ok(())
}

pub(super) fn diagnose(adb: &Adb, paths: &ModePaths) -> Result<bool> {
    let bin = paths.bin_dir.join("phone-mcpd");
    if !present(adb, &bin)? {
        println!("Device (shell): daemon missing. Run deploy --mode shell.");
        return Ok(false);
    }
    if !present(adb, &paths.ca_cert_path)? {
        println!(
            "Device (shell): no local CA. Use agent init --mode shell on a fresh installation."
        );
    }
    if !present(adb, &paths.data_dir.join("peers/bridge.sha384"))? {
        println!(
            "Manager signer missing. Run phone-mcp-ctl deploy --mode shell to enable Manager."
        );
    }
    for (role, _) in PEERS {
        if !present(adb, paths.noroot_secret_for(role))? {
            println!("Unpaired: {role}. Use shell-pair --peer {role} if this app is installed.");
        }
    }
    // A previous run leaves health.json on disk. Android can forbid readlink(exe)
    // even for shell's own processes, so match argv[0] on device.
    let running = adb.shell_capture(&[&format!(
        r#"for p in $(pidof phone-mcpd); do
            [ "$(tr '\000' '\n' 2>/dev/null </proc/$p/cmdline | head -n 1)" = {} ] && echo running
        done; true"#,
        quoted(&bin)
    )])?;
    if running.trim().is_empty() {
        println!(
            "Device (shell): no running daemon found at the selected path. Start via Shizuku or ADB."
        );
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_both_flavors_and_missing_packages_before_deploy() {
        let pkg = DEFAULT_CAPTURE_PACKAGE;
        let info = format!("Packages:\n  Package [{pkg}] (abcd):\n    userId=10002\n");
        assert_eq!(
            installed_flavor(pkg, &info).unwrap(),
            Some(RuntimeMode::Root)
        );
        let shell = format!("{info}   requested permissions:\n     android.permission.INTERNET\n");
        assert_eq!(
            installed_flavor(pkg, &shell).unwrap(),
            Some(RuntimeMode::Shell)
        );
        assert_eq!(
            installed_flavor(pkg, &format!("Unable to find package: {pkg}\n")).unwrap(),
            None
        );
        assert!(installed_flavor(pkg, "Service unavailable").is_err());
        assert!(installed_flavor(DEFAULT_BRIDGE_PACKAGE, &shell).is_err());
    }
}
