//! Linux desktop authentication via the active session's polkit agent.
use crate::biometric::ElicitationDecision;
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn start_time(stat: &str) -> Result<u64> {
    // comm can contain spaces and ')' so count fields after the final ')'.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .context("missing process start time")?
        .parse()
        .context("invalid process start time")
}

fn run(mut cmd: Command, input: Option<&str>, deadline: Instant) -> Result<ElicitationDecision> {
    use ElicitationDecision::*;
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()?;
    if let Some(text) = input {
        let result = child
            .stdin
            .take()
            .context("missing preview pipe")?
            .write_all(text.as_bytes());
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Unavailable);
        }
    }
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(match status.code() {
                Some(0) => Accept,
                Some(1) => Decline,
                Some(3) => Cancel,
                _ => Unavailable,
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Timeout);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn check(action: &str, deadline: Instant) -> Result<ElicitationDecision> {
    let start = start_time(&std::fs::read_to_string("/proc/self/stat")?)?;
    let subject = format!("{},{},{}", std::process::id(), start, unsafe {
        libc::getuid()
    });
    let mut cmd = Command::new("/usr/bin/pkcheck");
    cmd.args([
        "--action-id",
        action,
        "--process",
        &subject,
        "--allow-user-interaction",
    ]);
    run(cmd, None, deadline)
}

pub fn unlock(_: &str) -> Result<()> {
    let decision = check(
        "io.local.phonemcp.unlock",
        Instant::now() + Duration::from_secs(60),
    )?;
    if decision == ElicitationDecision::Timeout {
        bail!("BIOMETRIC_SESSION_TIMEOUT: Linux authorization timed out after 60s");
    }
    if decision != ElicitationDecision::Accept {
        bail!(
            "Linux authorization {decision:?}. Check polkit, io.local.phonemcp.policy and your desktop authentication agent"
        );
    }
    Ok(())
}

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
        bail!(
            "DESKTOP_UNAVAILABLE: select Phone confirmation for this agent in Prism Manager and reconnect"
        )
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

pub fn gateway_unlock(label: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let reason = format!(
        "Phone MCP · {label}\n\nAllow this client to control its phone session? The session locks after 10 minutes of inactivity."
    );
    if preview(&reason, deadline)? != ElicitationDecision::Accept {
        bail!("Gateway authorization declined or unavailable");
    }
    unlock(&reason)
}

fn preview(reason: &str, deadline: Instant) -> Result<ElicitationDecision> {
    // Keep the preview out of the process argument list.
    if reason.trim().is_empty() || reason.len() > 4096 || reason.contains('\0') {
        return Ok(ElicitationDecision::Unavailable);
    }
    let mut preview = Command::new("/usr/bin/zenity");
    apply_desktop_env(&mut preview)?;
    preview.args([
        "--text-info",
        "--title=Phone MCP",
        "--width=560",
        "--height=360",
        "--checkbox=Authorize this operation",
        "--ok-label=Authenticate",
    ]);
    run(preview, Some(reason), deadline)
}

pub fn confirm(reason: &str) -> Result<ElicitationDecision> {
    let deadline = Instant::now() + Duration::from_secs(55);
    let decision = preview(reason, deadline)?;
    if decision != ElicitationDecision::Accept {
        return Ok(decision);
    }
    check("io.local.phonemcp.confirm", deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_handles_embedded_parentheses() {
        let fields = (3..=28)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(start_time(&format!("42 (a ) b) {fields}")).unwrap(), 22);
        assert!(start_time("missing").is_err());
        assert!(start_time(&std::fs::read_to_string("/proc/self/stat").unwrap()).unwrap() > 0);
    }

    #[test]
    fn failed_or_timed_out_helper_cannot_authorize() {
        let result = run(
            Command::new("/usr/bin/false"),
            None,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(result, ElicitationDecision::Decline);
        let mut sleep = Command::new("/usr/bin/sleep");
        sleep.arg("1");
        assert_eq!(
            run(sleep, None, Instant::now()).unwrap(),
            ElicitationDecision::Timeout
        );
        assert!(run(Command::new("/missing/agent"), None, Instant::now()).is_err());
    }
}
