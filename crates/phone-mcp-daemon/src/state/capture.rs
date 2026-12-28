//! Typed link to the notification adapter. Never sends inbox contents, rules or VD state.
use super::*;
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct CaptureLink {
    pub(super) connected: bool,
    pub(super) listener: bool,
    pub(super) battery_exempt: bool,
    pub(super) queued: Option<i32>,
    pub(super) tx: Option<UnboundedSender<IpcMessage>>,
    pending: Option<(String, oneshot::Sender<bool>)>,
}

impl DaemonState {
    pub(crate) fn notification_availability(&self) -> &'static str {
        if self.kill_switch().capture_paused {
            return "paused";
        }
        let link = self.capture.lock();
        if link.connected && link.listener {
            "listening"
        } else {
            "unavailable"
        }
    }

    pub fn capture_changed(&self) {
        if let Some(tx) = self.bridge_push_tx.read().as_ref() {
            let _ = tx.send(IpcMessage::CaptureChanged {});
        }
    }

    pub fn capture_status(&self, listener: bool, battery: bool, queued: i32) {
        let mut link = self.capture.lock();
        if !link.connected
            || (link.listener == listener
                && link.battery_exempt == battery
                && link.queued == Some(queued))
        {
            return;
        }
        link.listener = listener;
        link.battery_exempt = battery;
        link.queued = Some(queued);
        drop(link);
        self.capture_changed();
    }

    pub fn capture_meta(&self) -> (bool, Option<i32>) {
        let link = self.capture.lock();
        (link.battery_exempt, link.queued)
    }

    pub async fn clear_queued_shares(&self) -> Result<()> {
        let req_id = hex_encode(random_bytes::<16>()?.as_ref());
        let (reply, rx) = oneshot::channel();
        {
            let mut link = self.capture.lock();
            if link.pending.as_ref().is_some_and(|(_, tx)| !tx.is_closed()) {
                bail!("CAPTURE_BUSY");
            }
            link.tx
                .as_ref()
                .context("CAPTURE_DISCONNECTED")?
                .send(IpcMessage::ClearShareQueue {
                    req_id: req_id.clone(),
                })
                .map_err(|_| anyhow!("CAPTURE_DISCONNECTED"))?;
            link.pending = Some((req_id, reply));
        }
        if !tokio::time::timeout(Duration::from_secs(3), rx).await?? {
            bail!("CAPTURE_QUEUE_CLEAR_FAILED");
        }
        Ok(())
    }

    pub fn queue_clear_result(&self, req_id: &str, ok: bool) {
        let mut link = self.capture.lock();
        if link.pending.as_ref().is_some_and(|(id, _)| id == req_id)
            && let Some((_, tx)) = link.pending.take()
        {
            let _ = tx.send(ok);
        }
    }
}
