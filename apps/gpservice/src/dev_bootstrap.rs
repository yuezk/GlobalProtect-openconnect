use std::{
  os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
  path::{Path, PathBuf},
  sync::Arc,
};

use anyhow::{Context, bail};
use log::{info, warn};
use nix::unistd::{Uid, chown};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::session_server::SessionServerContext;
#[cfg(test)]
use gpapi::service::transport::ipc::unix;

pub struct DevBootstrap {
  path: PathBuf,
  allowed_uid: u32,
  ctx: Arc<SessionServerContext>,
}

impl DevBootstrap {
  pub fn new(path: PathBuf, allowed_uid: u32, ctx: Arc<SessionServerContext>) -> Self {
    Self { path, allowed_uid, ctx }
  }

  pub async fn start(self) -> anyhow::Result<()> {
    let path = self.path;
    if path.exists() {
      std::fs::remove_file(&path)?
    }
    let listener = UnixListener::bind(&path)
      .with_context(|| format!("Failed to bind debug bootstrap socket at {}", path.display()))?;
    let _guard = ListenerGuard { path: path.clone() };
    chown(&path, Some(Uid::from_raw(self.allowed_uid)), None)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    info!("Debug IPC bootstrap listening at {}", path.display());

    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    loop {
      let (stream, _) = listener.accept().await?;
      let peer_uid = match peer_uid(&stream) {
        Ok(uid) => uid,
        Err(err) => {
          warn!("Could not verify debug IPC client UID: {err}");
          continue;
        }
      };
      if peer_uid != self.allowed_uid {
        warn!("Rejected debug IPC client with unexpected UID");
        continue;
      }
      let ctx = Arc::clone(&self.ctx);
      let stop = stop.clone();
      tokio::spawn(async move {
        if let Err(err) = serve(stream, ctx, self.allowed_uid, stop).await {
          warn!("Debug IPC client ended: {err}");
        }
      });
    }
  }
}

struct ListenerGuard {
  path: PathBuf,
}
impl Drop for ListenerGuard {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.path);
  }
}

async fn serve(
  control: UnixStream,
  ctx: Arc<SessionServerContext>,
  uid: u32,
  stop: CancellationToken,
) -> anyhow::Result<()> {
  let info = ctx.registry().issue(ctx.product_version(), Some(uid))?;
  let result = tokio::select! {
    _ = stop.cancelled() => Ok(()),
    result = crate::desktop_client::attachments(control, ctx.clone(), info.clone()) => result,
  };
  ctx.registry().revoke(info.session_id);
  result
}

pub(crate) fn create_default_parent(path: &Path, allowed_uid: u32) -> anyhow::Result<()> {
  let default = default_socket_path(allowed_uid);
  if path != default {
    return Ok(());
  }
  let parent = path
    .parent()
    .context("Debug bootstrap socket has no parent directory")?;
  std::fs::create_dir_all(parent)?;
  std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o711))?;
  Ok(())
}

fn default_socket_path(allowed_uid: u32) -> PathBuf {
  PathBuf::from(format!("/var/run/gpservice-dev-{allowed_uid}/dev-bootstrap.sock"))
}

pub(crate) fn prepare_socket_path(path: &Path, allowed_uid: u32) -> anyhow::Result<PathBuf> {
  let parent = path
    .parent()
    .context("Debug bootstrap socket has no parent directory")?;
  let parent = std::fs::canonicalize(parent)
    .with_context(|| format!("Debug bootstrap directory does not exist: {}", parent.display()))?;
  let metadata = std::fs::symlink_metadata(&parent)?;
  if metadata.file_type().is_symlink() || !metadata.is_dir() {
    bail!("Debug bootstrap parent must be a real directory");
  }
  if metadata.uid() != 0 || metadata.permissions().mode() & 0o777 != 0o711 {
    bail!("Debug bootstrap parent must be owned by root with mode 0711");
  }

  let file_name = path.file_name().context("Debug bootstrap socket has no file name")?;
  let path = parent.join(file_name);

  match std::fs::symlink_metadata(&path) {
    Ok(metadata) => {
      if metadata.file_type().is_symlink()
        || !metadata.file_type().is_socket()
        || metadata.uid() != allowed_uid
        || metadata.permissions().mode() & 0o777 != 0o600
      {
        bail!("Refusing unsafe existing debug bootstrap path");
      }
    }
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
    Err(err) => return Err(err.into()),
  }
  Ok(path)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> anyhow::Result<u32> {
  use nix::sys::socket::{getsockopt, sockopt};

  let credentials = getsockopt(stream, sockopt::PeerCredentials)?;
  Ok(credentials.uid())
}

#[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd"))]
fn peer_uid(stream: &UnixStream) -> anyhow::Result<u32> {
  let (uid, _) = nix::unistd::getpeereid(stream)?;
  Ok(uid.as_raw())
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::{PermissionsExt, symlink};

  use crate::{request_dispatcher::RequestDispatcher, session_registry::SessionRegistry};
  use gpapi::service::{
    request::{ServiceRequest, UpdateLogLevelRequest},
    transport::{ClientMessage, ServerMessage, ServiceResult},
    vpn_state::VpnState,
  };
  use std::sync::atomic::AtomicBool;
  use uuid::Uuid;

  use super::*;

  #[test]
  fn rejects_developer_owned_parent() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = temp.path().join("bootstrap.sock");

    assert!(prepare_socket_path(&socket, Uid::current().as_raw()).is_err());
  }

  #[test]
  fn rejects_symlink_socket_path() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let target = temp.path().join("target");
    std::fs::write(&target, "not a socket").unwrap();
    let socket = temp.path().join("bootstrap.sock");
    symlink(target, &socket).unwrap();

    assert!(prepare_socket_path(&socket, Uid::current().as_raw()).is_err());
  }

  #[test]
  fn custom_parent_is_not_created_by_the_service() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("missing");
    let socket = parent.join("bootstrap.sock");

    create_default_parent(&socket, Uid::current().as_raw()).unwrap();

    assert!(!parent.exists());
  }

  #[test]
  fn default_socket_path_is_stable() {
    assert_eq!(
      default_socket_path(1234),
      PathBuf::from("/var/run/gpservice-dev-1234/dev-bootstrap.sock")
    );
  }

  #[tokio::test]
  async fn native_lease_preserves_session_on_reattach_and_revokes_on_eof() {
    let registry = Arc::new(SessionRegistry::for_tests(Uuid::new_v4()));
    let dispatcher = Arc::new(RequestDispatcher::new(
      crate::vpn_task::LifecycleHandle::for_tests(),
      Arc::new(AtomicBool::new(false)),
      Arc::new(gpapi::utils::redact::Redaction::new()),
      true,
      false,
    ));
    let (_, state) = tokio::sync::watch::channel(VpnState::Disconnected);
    let ctx = Arc::new(SessionServerContext::new(
      env!("CARGO_PKG_VERSION"),
      registry.clone(),
      dispatcher,
      &state,
    ));
    let (server, mut client) = UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(server, ctx.clone(), 1234, CancellationToken::new()));
    let info = unix::read_info(&mut client).await.unwrap();

    use gpapi::service::transport::{HIP_PROTOCOL_VERSION, HandshakeRejection, ServerPrelude, ipc::Hello};
    let mut mismatch = unix::connect(&mut client).await.unwrap();
    assert!(matches!(
      mismatch.attach("invalid").await.unwrap(),
      Err(HandshakeRejection::VersionMismatch { .. })
    ));
    let mut mismatch = unix::connect(&mut client).await.unwrap();
    mismatch
      .send(&Hello {
        product_version: info.product_version.clone(),
        hip_protocol_version: HIP_PROTOCOL_VERSION + 1,
      })
      .await
      .unwrap();
    assert!(matches!(
      mismatch.receive::<ServerPrelude>().await.unwrap(),
      ServerPrelude::Rejected(HandshakeRejection::HipProtocolMismatch { .. })
    ));
    let mut first = unix::connect(&mut client).await.unwrap();
    first.attach(&info.product_version).await.unwrap().unwrap();
    let ServerMessage::Attached { connection_id, .. } = first.receive().await.unwrap() else {
      panic!()
    };
    let id = Uuid::new_v4();
    first
      .send(&ClientMessage::Request {
        id,
        request: ServiceRequest::UpdateLogLevel(UpdateLogLevelRequest("info".into())),
      })
      .await
      .unwrap();
    assert!(
      matches!(first.receive::<ServerMessage>().await.unwrap(), ServerMessage::Reply { id: reply, result: ServiceResult::Accepted } if reply == id)
    );
    ctx
      .send_event(gpapi::service::event::ProtocolEvent::TunnelState(None))
      .await;
    let ServerMessage::Event { revision, .. } = first.receive().await.unwrap() else {
      panic!()
    };
    drop(first);
    let mut second = unix::connect(&mut client).await.unwrap();
    second.attach(&info.product_version).await.unwrap().unwrap();
    let ServerMessage::Attached {
      connection_id: next,
      current_revision,
      ..
    } = second.receive().await.unwrap()
    else {
      panic!()
    };
    assert_ne!(connection_id, next);
    assert_eq!(revision, current_revision);
    drop(client);
    task.await.unwrap().unwrap();
    assert!(!registry.has_session(info.session_id));
  }

  #[tokio::test]
  async fn peer_uid_matches_current_process() {
    let (stream, _peer) = UnixStream::pair().unwrap();
    assert_eq!(peer_uid(&stream).unwrap(), Uid::current().as_raw());
  }
}
