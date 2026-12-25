#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};

/// Harden process against ptrace and core dumps on Linux/Android.
pub fn disable_core_dumps() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if rc != 0 {
            bail!(
                "prctl(PR_SET_DUMPABLE, 0) failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(())
}

/// Ensure a directory exists with strict `0700` permissions.
pub fn ensure_dir_0700(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("create dir {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}

/// Parse `/data/system/packages.list` for a package's numeric UID.
pub fn resolve_package_uid_from_file(packages_list: &Path, pkg: &str) -> Result<u32> {
    let text = std::fs::read_to_string(packages_list)
        .with_context(|| format!("read {}", packages_list.display()))?;
    parse_package_uid(&text, pkg)
        .ok_or_else(|| anyhow!("package '{pkg}' not found in {}", packages_list.display()))
}

pub fn parse_package_uid(content: &str, pkg: &str) -> Option<u32> {
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let name = parts.next()?;
        if name == pkg {
            let uid_str = parts.next()?;
            return uid_str.parse::<u32>().ok();
        }
    }
    None
}

/// Provision `ipc.secret` inside `phone-bridge`'s private `files/` directory:
/// atomic write `0600`, `chown(uid, uid)`, and copy `security.selinux` MLS xattr
/// from `app_files_dir` so `untrusted_app` can read it under Enforcing SELinux.
#[cfg(target_os = "linux")]
pub fn provision_bridge_secret_root(
    app_files_dir: &Path,
    secret_path: &Path,
    secret_hex: &str,
    bridge_uid: u32,
) -> Result<()> {
    let tmp = app_files_dir.join(format!(".ipc.secret.tmp.{}", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("open {}", tmp.display()))?;
        f.write_all(secret_hex.as_bytes())?;
        f.sync_all()?;
    }

    let c_tmp = CString::new(tmp.as_os_str().as_bytes())?;
    let rc_chown = unsafe { libc::chown(c_tmp.as_ptr(), bridge_uid, bridge_uid) };
    if rc_chown != 0 {
        let _ = std::fs::remove_file(&tmp);
        bail!(
            "chown({}, {bridge_uid}) failed: {}",
            tmp.display(),
            std::io::Error::last_os_error()
        );
    }

    // Copy security.selinux MLS xattr (e.g. u:object_r:app_data_file:s0:c220,c256,c512,c768)
    let c_dir = CString::new(app_files_dir.as_os_str().as_bytes())?;
    let c_attr = CString::new("security.selinux")?;
    let mut xattr_buf = vec![0u8; 256];
    let n = unsafe {
        libc::getxattr(
            c_dir.as_ptr(),
            c_attr.as_ptr(),
            xattr_buf.as_mut_ptr() as *mut libc::c_void,
            xattr_buf.len(),
        )
    };
    if n > 0 {
        let rc_set = unsafe {
            libc::setxattr(
                c_tmp.as_ptr(),
                c_attr.as_ptr(),
                xattr_buf.as_ptr() as *const libc::c_void,
                n as usize,
                0,
            )
        };
        if rc_set != 0 {
            let _ = std::fs::remove_file(&tmp);
            bail!(
                "setxattr(security.selinux) on {} failed: {}",
                tmp.display(),
                std::io::Error::last_os_error()
            );
        }
    } else {
        tracing::warn!(
            dir = %app_files_dir.display(),
            err = %std::io::Error::last_os_error(),
            "getxattr(security.selinux) returned <= 0; proceeding without xattr copy"
        );
    }

    std::fs::rename(&tmp, secret_path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), secret_path.display()))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn provision_bridge_secret_root(
    _app_files_dir: &Path,
    secret_path: &Path,
    secret_hex: &str,
    _bridge_uid: u32,
) -> Result<()> {
    phone_mcp_core::pqc::write_secret_file(secret_path, secret_hex.as_bytes())
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PeerProcessInfo {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
    pub selinux_ctx: Option<String>,
    pub cmdline: Option<String>,
}

pub fn matches_expected_cmdline(cmd: &str, expected_pkg: &str) -> bool {
    cmd == expected_pkg
        || cmd
            .strip_prefix(expected_pkg)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Verify Unix domain socket peer identity via `SO_PEERCRED` + `/proc/<pid>/{attr/current,cmdline}`.
/// Fails closed if `pid <= 0`, `/proc` entries are unreadable, SELinux context is not `u:r:untrusted_app*`,
/// or `cmdline` does not match `expected_pkg` (or `expected_pkg:<process>`).
#[cfg(target_os = "linux")]
pub fn verify_uds_peer(
    stream: &tokio::net::UnixStream,
    expected_uid: u32,
    expected_pkg: &str,
) -> Result<PeerProcessInfo> {
    use std::os::fd::AsRawFd;

    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        bail!(
            "getsockopt(SO_PEERCRED) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    if cred.pid <= 0 {
        bail!("UDS peer returned invalid pid {}", cred.pid);
    }
    if cred.uid != expected_uid {
        bail!(
            "UDS peer UID mismatch: got {}, expected {expected_uid}",
            cred.uid
        );
    }

    let selinux_path = format!("/proc/{}/attr/current", cred.pid);
    let selinux_raw = std::fs::read_to_string(&selinux_path)
        .with_context(|| format!("fail-closed: cannot read peer SELinux context {selinux_path}"))?;
    let selinux_ctx = selinux_raw.trim_end_matches('\0').trim().to_string();
    if !selinux_ctx.starts_with("u:r:untrusted_app") {
        bail!("UDS peer SELinux context rejected: {selinux_ctx}");
    }

    let cmdline_path = format!("/proc/{}/cmdline", cred.pid);
    let cmdline_bytes = std::fs::read(&cmdline_path)
        .with_context(|| format!("fail-closed: cannot read peer cmdline {cmdline_path}"))?;
    let first = cmdline_bytes.split(|&c| c == 0).next().unwrap_or(&[]);
    let cmdline = String::from_utf8_lossy(first).into_owned();
    if !matches_expected_cmdline(&cmdline, expected_pkg) {
        bail!("UDS peer cmdline '{cmdline}' does not match expected package '{expected_pkg}'");
    }

    Ok(PeerProcessInfo {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
        selinux_ctx: Some(selinux_ctx),
        cmdline: Some(cmdline),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn verify_uds_peer(
    _stream: &tokio::net::UnixStream,
    expected_uid: u32,
    expected_pkg: &str,
) -> Result<PeerProcessInfo> {
    Ok(PeerProcessInfo {
        pid: std::process::id() as i32,
        uid: expected_uid,
        gid: expected_uid,
        selinux_ctx: Some("u:r:untrusted_app:s0".into()),
        cmdline: Some(expected_pkg.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_packages_list_uid() {
        let sample = "\
com.android.shell 2000 0 /data/user/0/com.android.shell default:privapp:targetSdkVersion=37 none 0 37\n\
io.local.phonebridge 10220 0 /data/user/0/io.local.phonebridge default:targetSdkVersion=37 none 0 37\n";
        assert_eq!(parse_package_uid(sample, "io.local.phonebridge"), Some(10220));
        assert_eq!(parse_package_uid(sample, "com.nonexistent"), None);
    }

    #[test]
    fn validates_exact_or_subprocess_cmdline() {
        assert!(matches_expected_cmdline("io.local.phonebridge", "io.local.phonebridge"));
        assert!(matches_expected_cmdline("io.local.phonebridge:remote", "io.local.phonebridge"));
        assert!(!matches_expected_cmdline("io.local.phonebridge.evil", "io.local.phonebridge"));
        assert!(!matches_expected_cmdline("", "io.local.phonebridge"));
    }
}
