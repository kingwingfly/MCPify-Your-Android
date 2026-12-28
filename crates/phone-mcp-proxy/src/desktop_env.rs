use anyhow::{Result, bail};
use std::process::{Command, Stdio};

pub fn user_service() -> bool {
    std::env::var_os("PRISM_USER_SERVICE").as_deref() == Some(std::ffi::OsStr::new("1"))
}

const DISPLAY_KEYS: [&str; 3] = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];

/// The user service can predate a graphical login and outlive a logout.
/// Read only the three display variables from the owner's user manager.
/// No client environment or display address crosses the Gateway socket.
pub fn desktop_env() -> Result<Vec<(&'static str, std::ffi::OsString)>> {
    use std::os::unix::ffi::OsStringExt;
    let values: Vec<_> = if user_service() {
        let data = Command::new("/usr/bin/timeout")
            .args([
                "4s",
                "/usr/bin/systemd-run",
                "--user",
                "--quiet",
                "--pipe",
                "--wait",
                "--collect",
                "--property=RuntimeMaxSec=3s",
                "--expand-environment=no",
                "/usr/bin/sh",
                "-c",
                r#"printf "%s\0" "$DISPLAY" "$WAYLAND_DISPLAY" "$XAUTHORITY""#,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        anyhow::ensure!(data.status.success(), "DESKTOP_UNAVAILABLE");
        data.stdout
            .split_inclusive(|b| *b == 0)
            .filter_map(|v| v.strip_suffix(&[0]))
            .map(|v| std::ffi::OsString::from_vec(v.to_vec()))
            .collect()
    } else {
        DISPLAY_KEYS
            .iter()
            .map(|k| std::env::var_os(k).unwrap_or_default())
            .collect()
    };
    if values.len() != 3 || (values[0].is_empty() && values[1].is_empty()) {
        bail!("DESKTOP_UNAVAILABLE: sign in to a graphical session to open a viewer")
    }
    Ok(DISPLAY_KEYS.into_iter().zip(values).collect())
}

pub fn apply_desktop_env(cmd: &mut Command) -> Result<()> {
    for (key, value) in desktop_env()? {
        if value.is_empty() {
            cmd.env_remove(key);
        } else {
            cmd.env(key, value);
        }
    }
    Ok(())
}
