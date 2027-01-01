//! On-demand suggestions for the unlocked owner's permission editor. Never
//! cache the device inventory or use it to authorize launches.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use phone_mcp_core::{permissions::valid_package, safety::is_self_package};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
    time::{Instant, sleep_until, timeout},
};

// The helper renders 72px PNGs. Even a full batch fits in one owner IPC frame.
const MAX_ICONS: usize = 16;
const MAX_BASE64: usize = 32_768;

fn icon_request(payload: &Value) -> Result<BTreeSet<&str>> {
    let Some(icons) = payload.get("icons") else {
        return Ok(BTreeSet::new());
    };
    let names = icons.as_array().context("expected package list")?;
    ensure!((1..=MAX_ICONS).contains(&names.len()));
    let mut requested = BTreeSet::new();
    for name in names {
        let pkg = name.as_str().context("expected package name")?;
        ensure!(valid_package(pkg) && !is_self_package(pkg) && requested.insert(pkg));
    }
    Ok(requested)
}

fn parse_icons(raw: &[u8], requested: &BTreeSet<&str>) -> Result<BTreeMap<String, String>> {
    ensure!(raw.len() <= MAX_ICONS * (MAX_BASE64 + 270));
    let mut icons: BTreeMap<String, String> = serde_json::from_slice(raw)?;
    ensure!(icons.len() <= requested.len());
    icons.retain(|pkg, data| {
        requested.contains(pkg.as_str())
            && data.len() <= MAX_BASE64
            && STANDARD.decode(data.as_bytes()).is_ok_and(|png| {
                png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x48\0\0\0\x48")
            })
    });
    Ok(icons)
}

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

// Each cold app_process startup used to block even the first page of icons.
// Keep only its private pipes warm during scrolling. No inventory or PNG cache.
const IDLE: Duration = Duration::from_secs(4);

#[derive(Clone, Default)]
pub(crate) struct Launcher(Arc<Mutex<Option<Helper>>>);

struct Helper {
    child: Child,
    output: BufReader<ChildStdout>,
    until: Instant,
}

impl Helper {
    fn start(dex: &Path) -> Result<Self> {
        let mut child = Command::new("/system/bin/app_process64")
            .env("CLASSPATH", dex)
            .args(["/system/bin", "io.local.phonemcp.LauncherCatalog", "--pipe"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let output = BufReader::new(child.stdout.take().context("missing launcher pipe")?);
        Ok(Self {
            child,
            output,
            until: Instant::now(),
        })
    }

    async fn request(&mut self, requested: &BTreeSet<&str>) -> Result<Value> {
        let mut line = requested.iter().copied().collect::<Vec<_>>().join(" ");
        line.push('\n');
        self.child
            .stdin
            .as_mut()
            .context("missing launcher input")?
            .write_all(line.as_bytes())
            .await?;
        let mut raw = Vec::new();
        (&mut self.output)
            .take(phone_mcp_core::ipc::MAX_FRAME_LEN as u64)
            .read_until(b'\n', &mut raw)
            .await?;
        ensure!(raw.pop() == Some(b'\n'), "incomplete launcher reply");
        if requested.is_empty() {
            Ok(json!({"apps":parse(&raw)?, "icon_batch":MAX_ICONS}))
        } else {
            Ok(json!({"icons":parse_icons(&raw, requested)?}))
        }
    }
}

impl Launcher {
    pub(crate) async fn list(
        &self,
        dex: &Path,
        mode: phone_mcp_core::types::RuntimeMode,
        payload: &Value,
    ) -> Result<Value> {
        let requested = icon_request(payload)?;
        crate::sys_unix::validate_readonly_dex_file(dex, Some(crate::peer_cert::owner_uid(mode)))?;
        let mut slot = self.0.lock().await;
        // Take ownership until a complete reply arrives. Cancellation, timeout
        // or an invalid frame must tear down the pipe, never desynchronize it.
        if let Some(helper) = slot.as_mut()
            && helper.child.try_wait()?.is_some()
        {
            *slot = None;
        }
        let mut helper = match slot.take() {
            Some(h) => h,
            None => Helper::start(dex)?,
        };
        let result = timeout(Duration::from_secs(4), helper.request(&requested)).await??;
        let until = Instant::now() + IDLE;
        helper.until = until;
        *slot = Some(helper);
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            sleep_until(until).await;
            if let Some(slot) = weak.upgrade() {
                let mut slot = slot.lock().await;
                if slot.as_ref().is_some_and(|h| h.until <= Instant::now()) {
                    *slot = None;
                }
            }
        });
        Ok(result)
    }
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

    #[test]
    fn thumbnails_are_bounded_and_match_the_requested_launcher_packages() {
        assert!(icon_request(&json!({})).unwrap().is_empty());
        for bad in [
            json!(null),
            json!([]),
            json!(["io.local.phonebridge"]),
            json!(["com.ccb.example"]),
            json!(["test.one\ntest.two"]),
            json!(["test.one", "test.one"]),
            json!(
                (0..=MAX_ICONS)
                    .map(|i| format!("test.app{i}"))
                    .collect::<Vec<_>>()
            ),
        ] {
            assert!(icon_request(&json!({"icons":bad})).is_err());
        }
        let payload =
            json!({"icons":["org.example.clock", "org.example.timer", "org.example.chat"]});
        let wanted = icon_request(&payload).unwrap();
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(72, 72)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let icon = STANDARD.encode(bytes.into_inner());
        let reply = json!({
            "org.example.clock": icon, "org.example.other":icon, "org.example.timer":"not png"
        });
        let icons = parse_icons(reply.to_string().as_bytes(), &wanted).unwrap();
        assert_eq!(icons, BTreeMap::from([("org.example.clock".into(), icon)]));
        assert!(parse_icons(&vec![b' '; phone_mcp_core::ipc::MAX_FRAME_LEN], &wanted).is_err());
    }
}
