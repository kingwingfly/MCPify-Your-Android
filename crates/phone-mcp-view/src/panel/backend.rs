use anyhow::{Context, Result, ensure};
use crossbeam_channel::{Receiver, Sender, bounded};
use phone_mcp_core::desktop::{self, MAX_REPLY, Request, Snapshot};
use std::{
    os::unix::net::UnixStream as StdStream,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

pub struct Link {
    pub send: Sender<Request>,
    pub receive: Receiver<(bool, Option<Snapshot>)>,
}

pub fn config_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .context("home directory not configured")?;
    Ok(base.join("phone-mcp/gateway.toml"))
}

pub(super) async fn exchange<T: serde::de::DeserializeOwned>(
    path: &Path,
    command: Request,
) -> Result<T> {
    let uid = unsafe { libc::geteuid() };
    ensure!(uid != 0, "use the desktop account");
    let address = desktop::address(uid, path)?;
    let stream = StdStream::connect_addr(&address)?;
    stream.set_nonblocking(true)?;
    let mut stream = UnixStream::from_std(stream)?;
    ensure!(stream.peer_cred()?.uid() == uid, "unexpected local account");
    let mut line = serde_json::to_vec(&command)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    let mut buf = vec![];
    BufReader::new(stream.take((MAX_REPLY + 1) as u64))
        .read_until(b'\n', &mut buf)
        .await?;
    ensure!(buf.last() == Some(&b'\n'), "incomplete response");
    Ok(serde_json::from_slice(&buf)?)
}

pub fn start(config: PathBuf) -> Result<Link> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (send, commands) = bounded(1);
    let (updates, receive) = bounded(2);
    std::thread::Builder::new()
        .name("prism-panel".into())
        .spawn(move || {
            let mut command = Request::Snapshot;
            loop {
                let invoked = command != Request::Snapshot;
                let snapshot = runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(12), exchange(&config, command))
                        .await
                        .ok()
                        .and_then(Result::ok)
                });
                if updates.send((invoked, snapshot)).is_err() {
                    break;
                }
                command = match commands.recv_timeout(Duration::from_millis(1600)) {
                    Ok(action) => action,
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => Request::Snapshot,
                    Err(_) => break,
                };
            }
        })?;
    Ok(Link { send, receive })
}
