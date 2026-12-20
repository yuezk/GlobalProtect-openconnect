use std::{
  os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
  path::{Path, PathBuf},
  sync::Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use anyhow::{Context, bail};
use log::{info, warn};
use nix::unistd::Uid;
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::{desktop_client, session_server::SessionServerContext};

pub(crate) const BROKER_SOCKET: &str = "/var/run/com.yuezk.gpgui/session.sock";

pub(crate) struct BrokerServer {
  ctx: Arc<SessionServerContext>,
}

impl BrokerServer {
  pub(crate) fn new(ctx: Arc<SessionServerContext>) -> Self {
    Self { ctx }
  }

  pub(crate) async fn start(
    self,
    cancel: CancellationToken,
    ready: tokio::sync::oneshot::Sender<()>,
  ) -> anyhow::Result<()> {
    if !Uid::effective().is_root() {
      bail!("macOS brokered mode requires root privileges");
    }

    let path = prepare_socket(Path::new(BROKER_SOCKET), 0)?;
    let listener = UnixListener::bind(&path)
      .with_context(|| format!("Failed to bind broker session socket at {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    info!("Broker session socket listening at {}", path.display());
    let _ = ready.send(());

    loop {
      let (stream, _) = tokio::select! {
        _ = cancel.cancelled() => break,
        accepted = listener.accept() => accepted?,
      };
      if peer_uid(&stream)? != 0 {
        warn!("Rejected non-root broker session client");
        continue;
      }
      let ctx = self.ctx.clone();
      let stop = cancel.clone();
      tokio::spawn(async move {
        if let Err(err) = serve(stream, ctx, stop).await {
          warn!("Broker session ended: {err}");
        }
      });
    }
    drop(listener);
    remove_socket(&path, 0)?;
    Ok(())
  }
}

async fn serve(mut stream: UnixStream, ctx: Arc<SessionServerContext>, stop: CancellationToken) -> anyhow::Result<()> {
  let uid = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read_u32()).await??;
  if uid == 0 {
    stream.write_u8(1).await?;
    return Ok(());
  }
  let control = gpapi::service::transport::ipc::unix::grant(&stream).await?;
  let info = ctx.registry().issue(ctx.product_version(), Some(uid))?;
  let id = info.session_id;
  let result = tokio::select! {
    result = desktop_client::attachments(control,ctx.clone(),info) => result,
    _ = stream.read_u8() => Ok(()),
    _ = stop.cancelled() => Ok(()),
  };
  ctx.registry().revoke(id);
  result
}
fn prepare_socket(path: &Path, owner_uid: u32) -> anyhow::Result<PathBuf> {
  let parent = path.parent().context("Broker session socket has no parent directory")?;
  if !parent.exists() {
    std::fs::create_dir_all(parent)?;
  }

  let metadata = std::fs::symlink_metadata(parent)?;
  if metadata.file_type().is_symlink() || !metadata.is_dir() || metadata.uid() != owner_uid {
    bail!("Broker session directory must be a real root-owned directory");
  }
  if metadata.permissions().mode() & 0o077 != 0 {
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
  }

  remove_socket(path, owner_uid)?;
  Ok(path.to_path_buf())
}

fn remove_socket(path: &Path, owner_uid: u32) -> anyhow::Result<()> {
  match std::fs::symlink_metadata(path) {
    Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == owner_uid => {
      std::fs::remove_file(path)?;
    }
    Ok(_) => bail!("Refusing to replace an unsafe broker session path"),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
    Err(err) => return Err(err.into()),
  }
  Ok(())
}

fn peer_uid(stream: &UnixStream) -> anyhow::Result<u32> {
  let (uid, _) = nix::unistd::getpeereid(stream)?;
  Ok(uid.as_raw())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn prepares_private_owner_directory_and_removes_owned_socket_only() {
    let temp = tempfile::tempdir().unwrap();
    let owner = Uid::current().as_raw();
    let parent = temp.path().join("runtime");
    let socket = parent.join("session.sock");

    assert_eq!(prepare_socket(&socket, owner).unwrap(), socket);
    assert_eq!(std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777, 0o700);

    std::fs::write(&socket, "not a socket").unwrap();
    assert!(prepare_socket(&socket, owner).is_err());
  }

  #[tokio::test]
  async fn peer_uid_matches_current_process() {
    let (stream, _peer) = UnixStream::pair().unwrap();
    assert_eq!(peer_uid(&stream).unwrap(), Uid::current().as_raw());
  }
}
