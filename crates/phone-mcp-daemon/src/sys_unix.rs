#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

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

/// Default root-mode read-only mirror directory for headless `shell_helper.dex` fallback.
/// Used ONLY when `io.local.vdhost` is not installed, so UID 2000 (`u:r:shell:s0`) can load the
/// root-owned `0444` DEX without needing traversal access into `/data/adb` (`0700 root:root`).
pub const HEADLESS_ROOT_DEX_MIRROR_DIR: &str = "/data/local/tmp/phone_mcpd_ro";
const HEADLESS_DEX_NAME: &str = "shell_helper.dex";

/// Fail-closed validation for headless fallback `shell_helper.dex`:
/// - MUST be a non-empty regular file (never a symlink)
/// - MUST NOT be group- or world-writable (`(mode & 0o022) == 0`)
/// - When `expected_uid` is `Some(uid)`, owner UID MUST equal `uid` (e.g. `Some(0)` in root mode).
pub fn validate_readonly_dex_file(path: &Path, expected_uid: Option<u32>) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("stat shell_helper.dex fallback {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "SECURITY_REJECTED: shell_helper.dex fallback {} is not a regular file",
            path.display()
        );
    }
    if meta.len() == 0 {
        bail!(
            "SECURITY_REJECTED: shell_helper.dex fallback {} is empty",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o022) != 0 {
            bail!(
                "SECURITY_REJECTED: shell_helper.dex fallback {} has unsafe permissions 0o{:03o} (must not be group/world-writable)",
                path.display(),
                mode
            );
        }
        if let Some(uid) = expected_uid
            && meta.uid() != uid
        {
            bail!(
                "SECURITY_REJECTED: shell_helper.dex fallback {} owned by uid {} (expected uid {uid})",
                path.display(),
                meta.uid()
            );
        }
    }
    Ok(())
}

/// Atomically mirror a validated `shell_helper.dex` into a read-only staging directory
/// (e.g. `/data/local/tmp/phone_mcpd_ro/shell_helper.dex`, dir `0755 root:root`, file `0444 root:root`,
/// `u:object_r:shell_data_file:s0` on Linux/Android) with fail-closed symlink & ownership checks.
pub fn stage_readonly_dex_mirror(
    src_dex: &Path,
    mirror_dir: &Path,
    expected_uid: Option<u32>,
) -> Result<PathBuf> {
    validate_readonly_dex_file(src_dex, expected_uid)?;

    // Ensure mirror_dir is a real directory (NEVER follow a pre-planted symlink in /data/local/tmp!)
    match std::fs::symlink_metadata(mirror_dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                bail!(
                    "SECURITY_REJECTED: mirror dir {} exists but is not a real directory",
                    mirror_dir.display()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if let Some(uid) = expected_uid
                    && meta.uid() != uid
                {
                    bail!(
                        "SECURITY_REJECTED: mirror dir {} owned by uid {} (expected uid {uid})",
                        mirror_dir.display(),
                        meta.uid()
                    );
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(mirror_dir)
                .with_context(|| format!("create mirror dir {}", mirror_dir.display()))?;
            let meta = std::fs::symlink_metadata(mirror_dir)?;
            if !meta.file_type().is_dir() {
                bail!(
                    "SECURITY_REJECTED: mirror dir {} is not a directory after creation",
                    mirror_dir.display()
                );
            }
        }
        Err(e) => {
            return Err(e).with_context(|| format!("stat mirror dir {}", mirror_dir.display()));
        }
    }

    #[cfg(unix)]
    {
        std::fs::set_permissions(mirror_dir, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod 0755 {}", mirror_dir.display()))?;
    }
    #[cfg(target_os = "linux")]
    {
        let c_dir = CString::new(mirror_dir.as_os_str().as_bytes())?;
        if expected_uid == Some(0) {
            let rc = unsafe { libc::lchown(c_dir.as_ptr(), 0, 0) };
            if rc != 0 {
                bail!(
                    "lchown({}, 0, 0) failed: {}",
                    mirror_dir.display(),
                    std::io::Error::last_os_error()
                );
            }
        }
        set_selinux_shell_data_file_path(&c_dir);
    }

    let dest_path = mirror_dir.join(HEADLESS_DEX_NAME);
    if let Ok(dest_meta) = std::fs::symlink_metadata(&dest_path)
        && !dest_meta.file_type().is_file()
    {
        bail!(
            "SECURITY_REJECTED: mirror target {} exists and is not a regular file",
            dest_path.display()
        );
    }

    let bytes = std::fs::read(src_dex)
        .with_context(|| format!("read validated source dex {}", src_dex.display()))?;
    if bytes.is_empty() {
        bail!(
            "SECURITY_REJECTED: source dex {} is empty",
            src_dex.display()
        );
    }

    let tmp_name = format!(
        ".{HEADLESS_DEX_NAME}.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path = mirror_dir.join(tmp_name);

    #[cfg(unix)]
    {
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let mut f = opts
            .open(&tmp_path)
            .with_context(|| format!("create staging dex {}", tmp_path.display()))?;
        if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e).with_context(|| format!("write staging dex {}", tmp_path.display()));
        }

        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let fd = f.as_raw_fd();
            if expected_uid == Some(0) {
                let rc = unsafe { libc::fchown(fd, 0, 0) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    drop(f);
                    let _ = std::fs::remove_file(&tmp_path);
                    bail!("fchown({}, 0, 0) failed: {err}", tmp_path.display());
                }
            }
            let rc_chmod = unsafe { libc::fchmod(fd, 0o444) };
            if rc_chmod != 0 {
                let err = std::io::Error::last_os_error();
                drop(f);
                let _ = std::fs::remove_file(&tmp_path);
                bail!("fchmod({}, 0444) failed: {err}", tmp_path.display());
            }
            set_selinux_shell_data_file_fd(fd);
        }

        #[cfg(not(target_os = "linux"))]
        {
            if let Err(e) = f.set_permissions(std::fs::Permissions::from_mode(0o444)) {
                drop(f);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e).with_context(|| format!("chmod 0444 {}", tmp_path.display()));
            }
        }
    }

    if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "atomic rename {} -> {}",
                tmp_path.display(),
                dest_path.display()
            )
        });
    }

    validate_readonly_dex_file(&dest_path, expected_uid)?;
    Ok(dest_path)
}

/// Best-effort cleanup of stale headless DEX mirror when `io.local.vdhost` APK is installed,
/// ensuring zero `/data/local/tmp` DEX files exist whenever `io.local.vdhost` is present.
pub fn cleanup_readonly_dex_mirror(mirror_dir: &Path) {
    let dest = mirror_dir.join(HEADLESS_DEX_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(&dest);
    }
}

#[cfg(target_os = "linux")]
fn set_selinux_shell_data_file_path(c_path: &CString) {
    let Ok(c_attr) = CString::new("security.selinux") else {
        return;
    };
    let Ok(c_val) = CString::new("u:object_r:shell_data_file:s0") else {
        return;
    };
    let bytes = c_val.as_bytes_with_nul();
    let rc = unsafe {
        libc::lsetxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
            0,
        )
    };
    if rc != 0 {
        tracing::debug!(
            err = %std::io::Error::last_os_error(),
            "lsetxattr(security.selinux=shell_data_file) skipped/failed"
        );
    }
}

#[cfg(target_os = "linux")]
fn set_selinux_shell_data_file_fd(fd: std::os::fd::RawFd) {
    let Ok(c_attr) = CString::new("security.selinux") else {
        return;
    };
    let Ok(c_val) = CString::new("u:object_r:shell_data_file:s0") else {
        return;
    };
    let bytes = c_val.as_bytes_with_nul();
    let rc = unsafe {
        libc::fsetxattr(
            fd,
            c_attr.as_ptr(),
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
            0,
        )
    };
    if rc != 0 {
        tracing::debug!(
            err = %std::io::Error::last_os_error(),
            "fsetxattr(security.selinux=shell_data_file) skipped/failed"
        );
    }
}

/// Ensure a directory exists with strict `0700` permissions.
pub fn ensure_dir_0700(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("create dir {}", path.display()))?;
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
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    // Pin the parent directory across the write and reject links or a UID change.
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(app_files_dir)?;
    let meta = dir.metadata()?;
    if meta.uid() != bridge_uid || secret_path != app_files_dir.join("ipc.secret") {
        bail!("unexpected IPC secret directory or owner");
    }
    let dir_path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let tmp = dir_path.join(format!(".ipc.secret.tmp.{}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(secret_hex.as_bytes())?;
    f.sync_all()?;
    if unsafe { libc::fchown(f.as_raw_fd(), bridge_uid, bridge_uid) } != 0 {
        let err = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&tmp);
        bail!("failed to assign IPC secret owner: {err}");
    }

    // Copy security.selinux MLS xattr (e.g. u:object_r:app_data_file:s0:c220,c256,c512,c768)
    let c_attr = CString::new("security.selinux")?;
    let mut xattr_buf = vec![0u8; 256];
    let n = unsafe {
        libc::fgetxattr(
            dir.as_raw_fd(),
            c_attr.as_ptr(),
            xattr_buf.as_mut_ptr() as *mut libc::c_void,
            xattr_buf.len(),
        )
    };
    if n > 0 {
        let rc_set = unsafe {
            libc::fsetxattr(
                f.as_raw_fd(),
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

    std::fs::rename(&tmp, dir_path.join("ipc.secret"))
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
        assert_eq!(
            parse_package_uid(sample, "io.local.phonebridge"),
            Some(10220)
        );
        assert_eq!(parse_package_uid(sample, "com.nonexistent"), None);
    }

    #[test]
    fn validates_exact_or_subprocess_cmdline() {
        assert!(matches_expected_cmdline(
            "io.local.phonebridge",
            "io.local.phonebridge"
        ));
        assert!(matches_expected_cmdline(
            "io.local.phonebridge:remote",
            "io.local.phonebridge"
        ));
        assert!(!matches_expected_cmdline(
            "io.local.phonebridge.evil",
            "io.local.phonebridge"
        ));
        assert!(!matches_expected_cmdline("", "io.local.phonebridge"));
    }

    #[cfg(unix)]
    #[test]
    fn stages_readonly_dex_mirror_and_rejects_symlinks_and_wrong_owner() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("shell_helper.dex");
        std::fs::write(&src, b"dex\n039\0payload").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444)).unwrap();

        let cur_uid = std::fs::symlink_metadata(&src).unwrap().uid();

        // Wrong owner UID rejected fail-closed
        let bogus_uid = cur_uid.wrapping_add(1);
        let err_uid = validate_readonly_dex_file(&src, Some(bogus_uid))
            .unwrap_err()
            .to_string();
        assert!(err_uid.contains("SECURITY_REJECTED"), "got: {err_uid}");

        // Staging into a symlink mirror dir MUST fail closed
        let real_target = dir.path().join("real_target");
        std::fs::create_dir(&real_target).unwrap();
        let sym_dir = dir.path().join("sym_mirror");
        std::os::unix::fs::symlink(&real_target, &sym_dir).unwrap();
        let err_sym = stage_readonly_dex_mirror(&src, &sym_dir, Some(cur_uid))
            .unwrap_err()
            .to_string();
        assert!(err_sym.contains("SECURITY_REJECTED"), "got: {err_sym}");

        // Staging into a clean directory creates dir 0755 + file 0444 with exact bytes
        let mirror_dir = dir.path().join("phone_mcpd_ro");
        let staged = stage_readonly_dex_mirror(&src, &mirror_dir, Some(cur_uid)).unwrap();
        assert_eq!(staged, mirror_dir.join("shell_helper.dex"));
        assert_eq!(std::fs::read(&staged).unwrap(), b"dex\n039\0payload");
        assert_eq!(
            std::fs::symlink_metadata(&mirror_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::symlink_metadata(&staged)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );

        // Cleanup removes the mirrored DEX cleanly
        cleanup_readonly_dex_mirror(&mirror_dir);
        assert!(!staged.exists());
    }
}
