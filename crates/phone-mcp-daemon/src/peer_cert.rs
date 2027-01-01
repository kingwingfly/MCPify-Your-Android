//! Local provisioning. Ask Android about the package currently installed for
//! user 0 via the trusted standalone DEX, never via a class from the candidate APK.
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    config::{DaemonConfig, ModePaths},
    pqc::{parse_sha384_hex, sha384_hex, write_secret_file},
    types::{PeerRole, RuntimeMode},
};
use tokio::process::Command;

use crate::sys_unix;

#[derive(Debug)]
pub struct Identity {
    pub uid: u32,
    pub apk: String,
    signer: String,
}

fn parse_identity(pkg: &str, line: &str) -> Result<Identity> {
    let fields: Vec<_> = line.split_whitespace().collect();
    ensure!(
        fields.len() == 4 && fields[0] == pkg,
        "invalid Android package identity"
    );
    let uid = fields[1].parse()?;
    ensure!(
        (10000..=19999).contains(&uid),
        "expected an app UID for user 0"
    );
    parse_sha384_hex(fields[2])?;
    let apk = fields[3];
    ensure!(
        apk.starts_with("/data/app/")
            && apk.ends_with("/base.apk")
            && !apk.contains("..")
            && apk
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/.-_~=".contains(&b)),
        "unexpected peer APK location"
    );
    Ok(Identity {
        uid,
        apk: apk.into(),
        signer: fields[2].into(),
    })
}

pub(crate) fn owner_uid(mode: RuntimeMode) -> u32 {
    match mode {
        RuntimeMode::Root => 0,
        RuntimeMode::Shell => 2000,
    }
}

async fn inspect(dex: &Path, pkg: &str, mode: RuntimeMode) -> Result<Identity> {
    sys_unix::validate_readonly_dex_file(dex, Some(owner_uid(mode)))?;
    ensure!(!pkg.is_empty() && pkg.split('.').all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')), "invalid peer package");
    let mut cmd = Command::new("/system/bin/app_process64");
    cmd.env("CLASSPATH", dex)
        .args(["/system/bin", "io.local.phonemcp.PeerIdentity", pkg])
        .kill_on_drop(true);
    if mode == RuntimeMode::Shell {
        cmd.arg("--shell-manager");
    }
    let output = tokio::time::timeout(Duration::from_secs(6), cmd.output()).await??;
    ensure!(
        output.status.success(),
        "Android could not verify {pkg} with the standalone DEX"
    );
    let id = parse_identity(pkg, std::str::from_utf8(&output.stdout)?)?;
    // Shell cannot read packages.list. Its Manager also has to prove
    // possession of a process-local credential obtained through Binder.
    if mode == RuntimeMode::Root {
        let uid =
            sys_unix::resolve_package_uid_from_file(Path::new("/data/system/packages.list"), pkg)?;
        ensure!(id.uid == uid, "package changed during signer check");
    }
    Ok(id)
}

fn pin_path(dex: &Path, role: PeerRole) -> Result<PathBuf> {
    let data = dex
        .parent()
        .and_then(Path::parent)
        .context("missing data directory")?;
    Ok(data.join("peers").join(format!("{role}.sha384")))
}

fn check_pin(pin: &str, package: &str, signer: &str) -> Result<()> {
    ensure!(
        pin.trim() == format!("{package} {signer}"),
        "untrusted Android signer for {package}"
    );
    Ok(())
}

pub async fn verified(dex: &Path, role: PeerRole, pkg: &str) -> Result<Identity> {
    let file = pin_path(dex, role)?;
    ensure!(file.is_file(), "missing root peer pin for {role}");
    let id = inspect(dex, pkg, RuntimeMode::Root).await?;
    check_pin(&fs::read_to_string(file)?, pkg, &id.signer)?;
    Ok(id)
}

/// Absence of a Manager is supported on a headless shell deployment.
/// An existing but invalid pin must never grant access or change identity.
pub(crate) async fn shell_manager(dex: &Path) -> Result<Option<u32>> {
    let pkg = phone_mcp_core::config::DEFAULT_BRIDGE_PACKAGE;
    let file = pin_path(dex, PeerRole::Bridge)?;
    if !file.try_exists()? {
        return Ok(None);
    }
    ensure!(unsafe { libc::geteuid() } == 2000, "shell UID required");
    let id = inspect(dex, pkg, RuntimeMode::Shell).await?;
    check_pin(&fs::read_to_string(file)?, pkg, &id.signer)?;
    Ok(Some(id.uid))
}

fn approve(file: &Path, pkg: &str, signer: &str, replace: Option<&str>) -> Result<()> {
    parse_sha384_hex(signer)?;
    match fs::read_to_string(file) {
        Ok(pin) if check_pin(&pin, pkg, signer).is_ok() => return Ok(()),
        Ok(pin) => {
            let prior = replace.context(
                "signer changed, owner must supply --replace with the previous certificate SHA-384",
            )?;
            parse_sha384_hex(prior)?;
            check_pin(&pin, pkg, prior)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(replace.is_none(), "no previous signer to replace");
        }
        Err(e) => return Err(e.into()),
    }
    write_secret_file(file, format!("{pkg} {signer}\n").as_bytes())
}

pub async fn run(
    mode: RuntimeMode,
    paths: &ModePaths,
    role: PeerRole,
    apk_sha384: Option<String>,
    replace: Option<String>,
) -> Result<()> {
    ensure!(
        mode == RuntimeMode::Root || role == PeerRole::Bridge,
        "only Manager uses a signer pin in shell mode"
    );
    #[cfg(unix)]
    ensure!(
        unsafe { libc::geteuid() } == owner_uid(mode),
        "unexpected provisioning UID"
    );
    let cfg = DaemonConfig::load_or_default(&paths.config_path)?;
    let pkg = cfg.peer_package(role);
    let dex = &paths.shell_helper_dex_path;
    let file = pin_path(dex, role)?;
    ensure!(
        mode == RuntimeMode::Root || pkg == phone_mcp_core::config::DEFAULT_BRIDGE_PACKAGE,
        "unexpected Manager package"
    );
    let id = inspect(dex, pkg, mode).await?;
    if let Some(expected) = apk_sha384 {
        parse_sha384_hex(&expected)?;
        ensure!(
            sha384_hex(&fs::read(&id.apk)?) == expected,
            "installed APK differs from the approved file"
        );
        let dir = file.parent().context("missing peer pin directory")?;
        phone_mcp_core::pqc::create_private_dir_all(dir)?;
        let lock = fs::File::open(dir)?;
        lock.lock()?;
        approve(&file, pkg, &id.signer, replace.as_deref())?;
    }
    println!("Installed {pkg} signer SHA-384 {}", id.signer);
    match fs::read_to_string(&file) {
        Ok(pin) => {
            println!("Approved {}", pin.trim());
            check_pin(&pin, pkg, &id.signer)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("No approved certificate"),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pin_requires_exact_role_package_and_explicit_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let dex = dir.path().join("bin/shell_helper.dex");
        let path = pin_path(&dex, PeerRole::Bridge).unwrap();
        assert_ne!(path.parent().unwrap(), dir.path().join("pki"));
        assert_ne!(path, pin_path(&dex, PeerRole::Capture).unwrap());
        let old = "ab".repeat(48);
        let new = "cd".repeat(48);
        approve(&path, "test.app", &old, None).unwrap();
        approve(&path, "test.app", &old, None).unwrap();
        assert!(approve(&path, "test.app", &new, None).is_err());
        assert!(approve(&path, "wrong.pkg", &new, Some(&old)).is_err());
        assert!(approve(&path, "test.app", &new, Some(&new)).is_err());
        check_pin(&fs::read_to_string(&path).unwrap(), "test.app", &old).unwrap();
        approve(&path, "test.app", &new, Some(&old)).unwrap();
        assert!(check_pin(&fs::read_to_string(&path).unwrap(), "test.app", &old).is_err());
        assert!(
            parse_identity(
                "test.app",
                &format!("test.app 0 {new} /data/app/test/base.apk")
            )
            .is_err()
        );
        assert!(
            parse_identity(
                "test.app",
                &format!("wrong.app 10200 {new} /data/app/test/base.apk")
            )
            .is_err()
        );
        assert!(
            parse_identity(
                "test.app",
                &format!("test.app 10200 {new} /data/app/test/base.apk")
            )
            .is_ok()
        );
    }
}
