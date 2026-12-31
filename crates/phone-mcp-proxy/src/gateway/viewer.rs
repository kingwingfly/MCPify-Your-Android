//! Private, per-child pipes. The viewer can report a fixed state, never tell
//! the Gateway which address to connect to or submit a control request.
use super::Route;
use phone_mcp_core::desktop::link::{GatewayTarget, LinkPhase, ViewerReport};
use std::{sync::Weak, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::watch,
};

pub(crate) type Targets = watch::Receiver<Option<GatewayTarget>>;
pub(crate) type Reports = watch::Receiver<Option<ViewerReport>>;

pub(crate) async fn send_targets(mut targets: Targets, mut pipe: impl AsyncWrite + Unpin) {
    loop {
        let Some(target) = *targets.borrow_and_update() else {
            break;
        };
        let Ok(mut line) = serde_json::to_vec(&target) else {
            break;
        };
        line.push(b'\n');
        if pipe.write_all(&line).await.is_err() || targets.changed().await.is_err() {
            break;
        }
    }
}

async fn read_reports(
    input: impl AsyncRead + Unpin,
    reports: &watch::Sender<Option<ViewerReport>>,
) {
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut reader)
            .take(256)
            .read_until(b'\n', &mut line)
            .await
            .is_err()
            || !line.ends_with(b"\n")
        {
            break;
        }
        let Ok(report) = serde_json::from_slice::<ViewerReport>(&line) else {
            break;
        };
        if reports.send(Some(report)).is_err() {
            break;
        }
    }
}

// The GUI can be the only remaining consumer. Refresh a lost target via
// independent pinned Readonly only while this child is disconnected.
async fn recover(route: Weak<Route>, mut reports: Reports) {
    loop {
        let disconnected = |report: &Option<ViewerReport>| {
            report.is_some_and(|v| {
                matches!(v.link.phase, LinkPhase::Offline | LinkPhase::Reconnecting)
            })
        };
        if reports.wait_for(disconnected).await.is_err() {
            return;
        }
        let attempts = async {
            let mut delay = 1;
            loop {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                let Some(route) = route.upgrade() else { return };
                route.recover_viewer().await;
                delay = (delay * 2).min(12);
            }
        };
        tokio::select! {
            biased;
            _ = reports.wait_for(|r| !disconnected(r)) => {}
            _ = attempts => return,
        }
    }
}

pub(crate) async fn exchange(
    route: Weak<Route>,
    targets: Targets,
    output: impl AsyncWrite + Unpin,
    input: impl AsyncRead + Unpin,
    reports: watch::Sender<Option<ViewerReport>>,
) {
    tokio::select! {
        _ = send_targets(targets, output) => {},
        _ = read_reports(input, &reports) => {},
        _ = recover(route, reports.subscribe()) => {},
    }
    reports.send_replace(None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn report_pipe_is_bounded_and_accepts_only_complete_typed_updates() {
        let (tx, rx) = watch::channel(None);
        let report = ViewerReport::default();
        let mut line = serde_json::to_vec(&report).unwrap();
        for bad in [
            line.clone(),
            vec![b'x'; 512],
            b"{\"control\":false,\"address\":\"private\"}\n".to_vec(),
        ] {
            read_reports(&bad[..], &tx).await;
            assert!(rx.borrow().is_none());
        }
        line.push(b'\n');
        read_reports(&line[..], &tx).await;
        assert_eq!(*rx.borrow(), Some(report));
    }
}
