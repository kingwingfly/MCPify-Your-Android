//! Owner-local ADB inventory. Only a chosen target reaches the pairing CLI.
//! No device identifiers are put in labels, control messages or MCP exports.
use phone_mcp_core::desktop::AdbLink;
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, sync::oneshot, time::timeout};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ready,
    Unauthorized,
    Offline,
    NoAccess,
    Unavailable,
}

pub struct Device {
    serial: String,
    pub link: AdbLink,
    pub model: String,
    pub state: State,
    pub transport_id: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Missing,
    Timeout,
    Failed,
}

pub type Inventory = Result<Vec<Device>, Problem>;

fn parse(list: &str) -> Inventory {
    let mut rows = list.lines();
    if rows.next().map(str::trim) != Some("List of devices attached") {
        return Err(Problem::Failed);
    }
    let mut devices: Vec<Device> = Vec::new();
    for row in rows.filter(|l| !l.trim().is_empty()) {
        let mut fields = row.split_ascii_whitespace();
        let serial = fields.next().ok_or(Problem::Failed)?;
        if devices.len() >= 64 {
            return Err(Problem::Failed);
        }
        let state = match fields.next() {
            Some("unauthorized" | "authorizing") => State::Unauthorized,
            Some("offline") => State::Offline,
            Some("no") if fields.next() == Some("permissions") => State::NoAccess,
            Some("device")
                if serial.len() <= 255
                    && serial != "unknown"
                    && !serial.starts_with('-')
                    && serial
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".:_-%[]".contains(&b)) =>
            {
                State::Ready
            }
            _ => State::Unavailable,
        };
        let mut model = None;
        let mut transport_id = None;
        let mut usb = false;
        for f in fields {
            if let Some(value) = f.strip_prefix("model:")
                && !value.is_empty()
                && value != serial
                && value.len() <= 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            {
                model = Some(value.replace('_', " "));
            } else if let Some(id) = f.strip_prefix("transport_id:") {
                transport_id = id.parse::<u32>().ok();
            }
            usb |= f.starts_with("usb:");
        }
        // ADB -s cannot disambiguate two devices with the same serial.
        let mut device = Device {
            serial: serial.to_owned(),
            link: AdbLink::classify(serial, usb),
            model: model.unwrap_or_else(|| "Android".to_owned()),
            state,
            transport_id,
        };
        if let Some(other) = devices
            .iter_mut()
            .find(|d| d.serial == serial && d.state != State::NoAccess)
            && state != State::NoAccess
        {
            other.state = State::Unavailable;
            device.state = State::Unavailable;
        }
        devices.push(device);
    }
    Ok(devices)
}

async fn read_list() -> Inventory {
    const LIMIT: u64 = 64 * 1024;
    let mut child = Command::new("adb")
        .args(["devices", "-l"])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Problem::Missing
            } else {
                Problem::Failed
            }
        })?;
    let mut list = String::new();
    let n = child
        .stdout
        .take()
        .ok_or(Problem::Failed)?
        .take(LIMIT + 1)
        .read_to_string(&mut list)
        .await
        .map_err(|_| Problem::Failed)?;
    if n as u64 > LIMIT || !child.wait().await.is_ok_and(|s| s.success()) {
        return Err(Problem::Failed);
    }
    parse(&list)
}

pub async fn scan(mut tx: oneshot::Sender<Inventory>) {
    tokio::select! {
        _ = tx.closed() => {}
        result = timeout(Duration::from_secs(6), read_list()) => {
            let _ = tx.send(result.unwrap_or(Err(Problem::Timeout)));
        }
    }
}

#[derive(Default)]
pub struct Picker {
    pub devices: Vec<Device>,
    pub problem: Option<Problem>,
    pub selected: Option<usize>,
    pub loading: Option<oneshot::Receiver<Inventory>>,
    // A rescan must not automatically switch an earlier selection to a different phone.
    had_selection: bool,
}

impl Picker {
    pub fn target(&self) -> Option<&str> {
        if self.loading.is_some() || self.problem.is_some() {
            return None;
        }
        self.devices
            .get(self.selected?)
            .filter(|d| d.state == State::Ready)
            .map(|d| d.serial.as_str())
    }

    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.loading.as_mut() else {
            return false;
        };
        let result = match rx.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(_) => Err(Problem::Failed),
            Ok(result) => result,
        };
        self.loading = None;
        self.replace(result);
        true
    }

    fn replace(&mut self, result: Inventory) {
        let previous = self.selected.and_then(|i| self.devices.get(i));
        self.had_selection |= previous.is_some();
        self.problem = result.as_ref().err().copied();
        let devices = result.unwrap_or_default();
        let mut ready = devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.state == State::Ready);
        self.selected = if let Some(old) = previous {
            ready
                .find(|(_, d)| d.serial == old.serial && d.transport_id == old.transport_id)
                .map(|(i, _)| i)
        } else if !self.had_selection
            && let Some((i, _)) = ready.next()
            && ready.next().is_none()
        {
            Some(i)
        } else {
            None
        };
        self.devices = devices;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn list(data: &str) -> Inventory {
        parse(&format!("List of devices attached\n{data}"))
    }

    #[test]
    fn selection_requires_authorization_and_never_follows_another_target() {
        let mut picker = Picker::default();
        picker.replace(list(
            "alpha device usb:2 model:Pixel_Test transport_id:2\nbeta unauthorized\n",
        ));
        assert_eq!(picker.target(), Some("alpha"));
        assert_eq!(picker.devices[0].model, "Pixel Test");
        assert!(picker.devices[0].link == AdbLink::Usb);
        picker.replace(list("beta device\nalpha device transport_id:2"));
        assert_eq!(picker.target(), Some("alpha"));
        picker.replace(list("alpha offline\nbeta device"));
        assert!(picker.target().is_none());
        picker.replace(list("beta device"));
        assert!(picker.target().is_none());
    }

    #[test]
    fn ambiguous_or_unusable_devices_are_never_auto_selected() {
        let mut picker = Picker::default();
        picker.replace(list("alpha device\n192.0.2.4:44555 device model:Pixel_8"));
        assert!(picker.target().is_none());
        assert!(picker.devices[1].link == AdbLink::Wireless);
        picker.replace(list(
            "a device\na device\n-x device\nabc unauthorized\n???? no permissions",
        ));
        assert!(picker.devices.iter().all(|d| d.state != State::Ready));
        assert!(picker.target().is_none());
        assert!(parse("unexpected").is_err());
        picker.replace(list(
            "emulator-5554 device model:emulator-5554 transport_id:8",
        ));
        assert!(picker.devices[0].link == AdbLink::Emulator);
        assert_eq!(picker.devices[0].model, "Android");
        let (_tx, rx) = oneshot::channel();
        picker.loading = Some(rx);
        assert!(picker.target().is_none());
    }
}
